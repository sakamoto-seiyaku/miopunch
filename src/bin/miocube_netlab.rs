//! Minimal standalone network / NAT traversal diagnostic CLI (`miocube-netlab`).
//!
//! Uses the exact same `miocube-native` library and transport/punching stack as
//! the packaged Windows/Linux/Android builds, running inside an isolated data
//! directory with full unredacted diagnostics (`LinkLog`, `tracing`,
//! `enable_relay_diagnostics`, `MIOCUBE_TRACE_PEER_IPV6`).
//!
//! Supports:
//! - Full default relay list propagation (plus `--relay` / `--tcp-stun` overrides)
//! - Standalone targeted probes (`probe --suite all|ifaces|relay|udp-qad|udp-stun|tcp-stun`)
//! - Full & targeted team runs (`run --mode full|v4|v6|udp-v4|udp-v6|tcp-v4|tcp-v6`)
#![recursion_limit = "256"]

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use iroh::{
    EndpointId, RelayMap, RelayMode, RelayUrl, TransportAddr, Watcher as _,
    endpoint::{ObservationFamily, RelayResourcePolicy, RelayResourceUse, UdpObservation, presets},
};
use miocube_native::{
    client_host::HostLease,
    connection_coordinator::connection_diagnostic::LinkLog,
    native_client::{
        ClientError, ClientInvitation, DeviceAlias, MemberAcquisition, MemberLinks, MemberPing,
        NativeClient,
    },
    native_network::NativeNetwork,
    netcheck::{
        NatObservation, NetcheckConfig, NetcheckProbe, NetcheckReport, NetworkProbe,
        ObservedEndpoint, ProbeFuture, RelayProbeOutcome, run_netcheck,
    },
    path_selection::PathPreference,
    resources::{DirectIpFamily, LanDiscovery, Resource, ResourceConfig, ResourceUse},
};
use serde_json::json;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};
use tracing_subscriber::{
    EnvFilter,
    fmt::{self, MakeWriter},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

const DEFAULT_FILTER: &str =
    "miocube_native=debug,miocube_core=debug,iroh=debug,iroh_relay=debug,netwatch=debug,portmapper=debug,noq=info";

#[derive(Clone)]
struct TeeWriter {
    file: Arc<Mutex<fs::File>>,
    to_stderr: bool,
}

struct TeeGuard {
    file: Arc<Mutex<fs::File>>,
    to_stderr: bool,
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for TeeWriter {
    type Writer = TeeGuard;

    fn make_writer(&'a self) -> Self::Writer {
        TeeGuard {
            file: self.file.clone(),
            to_stderr: self.to_stderr,
            buf: Vec::with_capacity(256),
        }
    }
}

impl Write for TeeGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(&self.buf);
            let _ = file.flush();
        }
        if self.to_stderr {
            let mut err = io::stderr().lock();
            let _ = err.write_all(&self.buf);
            let _ = err.flush();
        }
        self.buf.clear();
        Ok(())
    }
}

impl Drop for TeeGuard {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

struct DirectNatProbe {
    nat: NatObservation,
}

impl NetcheckProbe for DirectNatProbe {
    fn observe_nat(&self) -> ProbeFuture<'_, NatObservation> {
        let nat = self.nat.clone();
        Box::pin(async move { nat })
    }

    fn probe_relay<'a>(&'a self, url: &'a str) -> ProbeFuture<'a, RelayProbeOutcome> {
        Box::pin(async move { NetworkProbe.probe_relay(url).await })
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunMode {
    /// Identical to production MioCube defaults (UDP + TCP, IPv4 + IPv6).
    Full,
    /// Pure IPv4 direct (UDP + TCP over IPv4 only; relays remain dual-stack).
    V4,
    /// Pure IPv6 direct (UDP + TCP over IPv6 only; relays remain dual-stack).
    V6,
    /// UDP direct over IPv4 only (TCP disabled, IPv6 direct disabled).
    UdpV4,
    /// UDP direct over IPv6 only (TCP disabled, IPv4 direct disabled).
    UdpV6,
    /// TCP direct over IPv4 only (UDP disabled, IPv6 direct disabled).
    TcpV4,
    /// TCP direct over IPv6 only (UDP disabled, IPv4 direct disabled).
    TcpV6,
}

impl RunMode {
    fn parse(raw: &str) -> Result<Self, ClientError> {
        match raw.to_ascii_lowercase().as_str() {
            "full" | "default" => Ok(Self::Full),
            "v4" | "ipv4" => Ok(Self::V4),
            "v6" | "ipv6" => Ok(Self::V6),
            "udp-v4" | "udp4" | "v4-udp" => Ok(Self::UdpV4),
            "udp-v6" | "udp6" | "v6-udp" => Ok(Self::UdpV6),
            "tcp-v4" | "tcp4" | "v4-tcp" => Ok(Self::TcpV4),
            "tcp-v6" | "tcp6" | "v6-tcp" => Ok(Self::TcpV6),
            other => Err(format!(
                "unknown --mode '{other}' (expected: full, v4, v6, udp-v4, udp-v6, tcp-v4, tcp-v6)"
            )
            .into()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::V4 => "v4",
            Self::V6 => "v6",
            Self::UdpV4 => "udp-v4",
            Self::UdpV6 => "udp-v6",
            Self::TcpV4 => "tcp-v4",
            Self::TcpV6 => "tcp-v6",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeSuite {
    All,
    Ifaces,
    Relay,
    UdpQad,
    UdpStun,
    TcpStun,
}

impl ProbeSuite {
    fn parse(raw: &str) -> Result<Self, ClientError> {
        match raw.to_ascii_lowercase().as_str() {
            "all" | "full" => Ok(Self::All),
            "ifaces" | "iface" | "interfaces" => Ok(Self::Ifaces),
            "relay" | "relays" => Ok(Self::Relay),
            "udp-qad" | "qad" => Ok(Self::UdpQad),
            "udp-stun" | "stun" => Ok(Self::UdpStun),
            "tcp-stun" | "tcp" => Ok(Self::TcpStun),
            other => Err(format!(
                "unknown --suite '{other}' (expected: all, ifaces, relay, udp-qad, udp-stun, tcp-stun)"
            )
            .into()),
        }
    }
}

struct RunOptions {
    mode: RunMode,
    concurrency: usize,
    duration_secs: Option<u64>,
    interval_secs: u64,
    ping_interval_secs: u64,
    netcheck_interval_secs: u64,
    ping_peer: Option<String>,
    no_ping: bool,
    no_lan: bool,
    no_member_relay: bool,
    public_only: bool,
    prefer: Option<PathPreference>,
    relays: Vec<String>,
    tcp_stuns: Vec<String>,
    https_observes: Vec<String>,
    policy_relays: Vec<String>,
    json: bool,
    filter: Option<String>,
    stderr_trace: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            mode: RunMode::Full,
            concurrency: 1,
            duration_secs: None,
            interval_secs: 3,
            ping_interval_secs: 5,
            netcheck_interval_secs: 30,
            ping_peer: None,
            no_ping: false,
            no_lan: false,
            no_member_relay: false,
            public_only: false,
            prefer: None,
            relays: Vec::new(),
            tcp_stuns: Vec::new(),
            https_observes: Vec::new(),
            policy_relays: Vec::new(),
            json: false,
            filter: None,
            stderr_trace: false,
        }
    }
}

struct ParsedArgs {
    cmd: String,
    dir: Option<PathBuf>,
    name: Option<String>,
    invite: Option<String>,
    invite_out: Option<PathBuf>,
    expires: u64,
    max_uses: Option<u64>,
    serve: bool,
    suite: ProbeSuite,
    probe_timeout_secs: u64,
    run: RunOptions,
}

fn usage() -> &'static str {
    "Usage: miocube-netlab <command> [options]

Commands:
  probe     Standalone focused/full network probe (no team dir required)
  netcheck  Run host netcheck using the FULL default relay list (or --relay overrides)
  init      Create an isolated network in --dir and issue a reusable precode invite
  join      Join an isolated network in --dir using --invite <TEXT_OR_FILE>
  invite    Issue a fresh precode invite from an existing --dir
  run       Open --dir, run full or targeted transport mode, snapshot links & ping peers
  version   Print build/platform info

Probe options:
  --suite <NAME>            all (default) | ifaces | relay | udp-qad | udp-stun | tcp-stun
  --timeout <SECS>          Per-stage probe timeout in seconds (default: 6)

Run / transport mode options:
  --mode <MODE>             full (default, real MioCube) | v4 | v6 | udp-v4 | udp-v6 | tcp-v4 | tcp-v6
  --passive                 Do not initiate periodic pings (alias of --no-ping)
  --concurrency <N>         Parallel ping count per peer (default: 1)
  --relay <URL>             Explicit relay URL (repeatable; overrides default relay list)
  --tcp-stun <URL>          Additional stun+tcp:// observer URL (repeatable)
  --no-lan                  Disable LAN discovery for this run
  --no-member-relay         Disable ordinary-member data relay for this run
  --public-only             Restrict direct UDP/TCP paths to Public global-unicast IPs only
  --prefer <POLICY>         quality | direct | relay

Common options:
  --dir <PATH>              Isolated node data directory (required for init/join/invite/run)
  --name <ALIAS>            Device display alias (init / join)
  --invite <TEXT_OR_FILE>   Invite link miocube://... or path to file containing it (join)
  --invite-out <FILE>       Write issued invite text to file (init / invite)
  --expires <SECS>          Precode lifetime in seconds (default: 604800)
  --max-uses <N>            Precode max uses (default: 16)
  --serve                   Keep running in `run` mode right after init / join
  --duration <SECS>         Auto-stop after N seconds in run mode
  --interval <SECS>         Snapshot print interval in seconds (default: 3)
  --ping-interval <SECS>    Active member ping interval in seconds (default: 5)
  --netcheck-interval <S>   Netcheck repeat interval in seconds (default: 30, 0=once)
  --ping-peer <ID_OR_NAME>  Only ping matching peer (prefix of EndpointId or display name)
  --no-ping                 Disable periodic active ping
  --filter <RUST_LOG>       Override tracing EnvFilter
  --stderr-trace            Mirror full tracing output to stderr in addition to trace log file
  --json                    Emit JSON lines for snapshots/pings/netcheck"
}

fn parse_preference(raw: &str) -> Result<PathPreference, ClientError> {
    match raw.to_ascii_lowercase().as_str() {
        "quality" => Ok(PathPreference::Quality),
        "direct" | "prefer-direct" => Ok(PathPreference::PreferDirect),
        "relay" | "prefer-relay" => Ok(PathPreference::PreferRelay),
        other => Err(format!("unknown --prefer '{other}' (expected: quality, direct, relay)").into()),
    }
}

fn parse_args() -> Result<ParsedArgs, ClientError> {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        return Err(usage().into());
    };
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        println!("{}", usage());
        std::process::exit(0);
    }
    let mut parsed = ParsedArgs {
        cmd,
        dir: None,
        name: None,
        invite: None,
        invite_out: None,
        expires: 7 * 24 * 3600,
        max_uses: Some(16),
        serve: false,
        suite: ProbeSuite::All,
        probe_timeout_secs: 10,
        run: RunOptions::default(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            "--dir" => {
                parsed.dir = Some(PathBuf::from(
                    args.next().ok_or("--dir requires a value")?,
                ));
            }
            "--name" => {
                parsed.name = Some(args.next().ok_or("--name requires a value")?);
            }
            "--invite" => {
                parsed.invite = Some(args.next().ok_or("--invite requires a value")?);
            }
            "--invite-out" | "--out" => {
                parsed.invite_out = Some(PathBuf::from(
                    args.next().ok_or("--invite-out requires a value")?,
                ));
            }
            "--expires" => {
                parsed.expires = args
                    .next()
                    .ok_or("--expires requires a value")?
                    .parse()?;
            }
            "--max-uses" => {
                parsed.max_uses = Some(
                    args.next()
                        .ok_or("--max-uses requires a value")?
                        .parse()?,
                );
            }
            "--serve" => parsed.serve = true,
            "--suite" => {
                let raw = args.next().ok_or("--suite requires a value")?;
                parsed.suite = ProbeSuite::parse(&raw)?;
            }
            "--timeout" => {
                parsed.probe_timeout_secs = args
                    .next()
                    .ok_or("--timeout requires a value")?
                    .parse()?;
            }
            "--mode" => {
                let raw = args.next().ok_or("--mode requires a value")?;
                parsed.run.mode = RunMode::parse(&raw)?;
            }
            "--passive" => parsed.run.no_ping = true,
            "--concurrency" => {
                let n: usize = args
                    .next()
                    .ok_or("--concurrency requires a value")?
                    .parse()?;
                parsed.run.concurrency = n.max(1);
            }
            "--relay" => {
                parsed
                    .run
                    .relays
                    .push(args.next().ok_or("--relay requires a value")?);
            }
            "--tcp-stun" => {
                parsed
                    .run
                    .tcp_stuns
                    .push(args.next().ok_or("--tcp-stun requires a value")?);
            }
            "--https-observe" => {
                parsed
                    .run
                    .https_observes
                    .push(args.next().ok_or("--https-observe requires a value")?);
            }
            "--policy-relay" => {
                parsed
                    .run
                    .policy_relays
                    .push(args.next().ok_or("--policy-relay requires a value")?);
            }
            "--no-lan" => parsed.run.no_lan = true,
            "--no-member-relay" => parsed.run.no_member_relay = true,
            "--public-only" => parsed.run.public_only = true,
            "--prefer" => {
                let raw = args.next().ok_or("--prefer requires a value")?;
                parsed.run.prefer = Some(parse_preference(&raw)?);
            }
            "--duration" => {
                parsed.run.duration_secs = Some(
                    args.next()
                        .ok_or("--duration requires a value")?
                        .parse()?,
                );
            }
            "--interval" => {
                parsed.run.interval_secs = args
                    .next()
                    .ok_or("--interval requires a value")?
                    .parse()?;
            }
            "--ping-interval" => {
                parsed.run.ping_interval_secs = args
                    .next()
                    .ok_or("--ping-interval requires a value")?
                    .parse()?;
            }
            "--netcheck-interval" => {
                parsed.run.netcheck_interval_secs = args
                    .next()
                    .ok_or("--netcheck-interval requires a value")?
                    .parse()?;
            }
            "--ping-peer" => {
                parsed.run.ping_peer = Some(args.next().ok_or("--ping-peer requires a value")?);
            }
            "--no-ping" => parsed.run.no_ping = true,
            "--filter" => {
                parsed.run.filter = Some(args.next().ok_or("--filter requires a value")?);
            }
            "--stderr-trace" => parsed.run.stderr_trace = true,
            "--json" => parsed.run.json = true,
            other => return Err(format!("unknown argument: {other}\n\n{}", usage()).into()),
        }
    }
    Ok(parsed)
}

fn build_resource_config(base: ResourceConfig, opts: &RunOptions) -> Result<ResourceConfig, ClientError> {
    let mut cfg = base;
    if !opts.relays.is_empty() || !opts.tcp_stuns.is_empty() {
        let mut resources: Vec<Resource> = cfg
            .replacement
            .clone()
            .unwrap_or_else(|| cfg.defaults.resources.clone());
        if !opts.relays.is_empty() {
            resources.retain(|r| {
                !(r.uses.contains(&ResourceUse::DataRelay)
                    && (r.url.starts_with("https://") || r.url.starts_with("http://")))
            });
            for url in &opts.relays {
                let parsed: RelayUrl = url
                    .parse()
                    .map_err(|e| format!("invalid --relay URL '{url}': {e}"))?;
                resources.push(Resource {
                    url: parsed.to_string(),
                    uses: BTreeSet::from([ResourceUse::Observation, ResourceUse::DataRelay]),
                    limitation: "netlab CLI explicit relay".into(),
                });
            }
        }
        if !opts.tcp_stuns.is_empty() {
            for url in &opts.tcp_stuns {
                let parsed: RelayUrl = url
                    .parse()
                    .map_err(|e| format!("invalid --tcp-stun URL '{url}': {e}"))?;
                resources.push(Resource {
                    url: parsed.to_string(),
                    uses: BTreeSet::from([ResourceUse::Observation]),
                    limitation: "netlab CLI explicit tcp stun observer".into(),
                });
            }
        }
        cfg.replacement = Some(resources);
    }

    match opts.mode {
        RunMode::Full => {
            cfg.udp_direct_disabled = false;
            cfg.tcp_direct_disabled = false;
            cfg.direct_ip_family = DirectIpFamily::Dual;
        }
        RunMode::V4 => {
            cfg.udp_direct_disabled = false;
            cfg.tcp_direct_disabled = false;
            cfg.direct_ip_family = DirectIpFamily::Ipv4Only;
        }
        RunMode::V6 => {
            cfg.udp_direct_disabled = false;
            cfg.tcp_direct_disabled = false;
            cfg.direct_ip_family = DirectIpFamily::Ipv6Only;
        }
        RunMode::UdpV4 => {
            cfg.udp_direct_disabled = false;
            cfg.tcp_direct_disabled = true;
            cfg.direct_ip_family = DirectIpFamily::Ipv4Only;
        }
        RunMode::UdpV6 => {
            cfg.udp_direct_disabled = false;
            cfg.tcp_direct_disabled = true;
            cfg.direct_ip_family = DirectIpFamily::Ipv6Only;
        }
        RunMode::TcpV4 => {
            cfg.udp_direct_disabled = true;
            cfg.tcp_direct_disabled = false;
            cfg.direct_ip_family = DirectIpFamily::Ipv4Only;
        }
        RunMode::TcpV6 => {
            cfg.udp_direct_disabled = true;
            cfg.tcp_direct_disabled = false;
            cfg.direct_ip_family = DirectIpFamily::Ipv6Only;
        }
    }
    if opts.no_lan {
        cfg.lan_discovery = LanDiscovery::Disabled;
    }
    if opts.no_member_relay {
        cfg.member_data_relay_disabled = true;
    }
    if opts.public_only {
        cfg.direct_public_only = true;
    }
    if let Some(pref) = opts.prefer {
        cfg.path_selection.preference = pref;
    }
    Ok(cfg)
}

fn has_config_override(opts: &RunOptions) -> bool {
    !opts.relays.is_empty()
        || !opts.tcp_stuns.is_empty()
        || opts.mode != RunMode::Full
        || opts.no_lan
        || opts.no_member_relay
        || opts.public_only
        || opts.prefer.is_some()
}

fn configured_relay_urls(cfg: &ResourceConfig) -> Vec<String> {
    cfg.relay_map(ResourceUse::DataRelay)
        .map(|map| map.urls::<Vec<_>>().into_iter().map(|u| u.to_string()).collect())
        .unwrap_or_default()
}

struct DiagnosticGuards {
    _link_log: LinkLog,
    link_log_path: PathBuf,
    trace_log_path: PathBuf,
}

fn logs_dir_for(data_dir: &Path) -> PathBuf {
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = data_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("node");
    parent.join(format!("{stem}-netlab-logs"))
}

fn enable_all_diagnostics(
    dir: &Path,
    filter_override: Option<&str>,
    stderr_trace: bool,
) -> Result<DiagnosticGuards, ClientError> {
    iroh_relay::client::enable_relay_diagnostics();

    let logs_dir = logs_dir_for(dir);
    fs::create_dir_all(&logs_dir)?;
    let ts = unix_secs();
    let pid = std::process::id();
    let link_log_path = logs_dir.join(format!("link-{ts}-{pid}.log"));
    let trace_log_path = logs_dir.join(format!("trace-{ts}-{pid}.log"));

    let trace_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&trace_log_path)?;
    let writer = TeeWriter {
        file: Arc::new(Mutex::new(trace_file)),
        to_stderr: stderr_trace,
    };

    let filter = match filter_override {
        Some(spec) => EnvFilter::try_new(spec)?,
        None => EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER)),
    };

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_target(true)
                .with_thread_ids(true)
                .with_level(true),
        )
        .try_init();

    let link_log = LinkLog::start(&link_log_path)?;
    Ok(DiagnosticGuards {
        _link_log: link_log,
        link_log_path,
        trace_log_path,
    })
}

fn enable_stderr_diagnostics(filter_override: Option<&str>, stderr_trace: bool) {
    iroh_relay::client::enable_relay_diagnostics();
    if !stderr_trace && filter_override.is_none() {
        return;
    }
    let filter = match filter_override {
        Some(spec) => EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER)),
        None => EnvFilter::new(DEFAULT_FILTER),
    };
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_writer(io::stderr)
                .with_ansi(false)
                .with_target(true)
                .with_level(true),
        )
        .try_init();
}

fn parse_alias(name: Option<&str>) -> Result<Option<DeviceAlias>, ClientError> {
    match name {
        Some(raw) => Ok(Some(DeviceAlias::new(raw)?)),
        None => Ok(None),
    }
}

async fn build_probe_endpoint(cfg: &ResourceConfig) -> Result<(iroh::Endpoint, RelayMap), ClientError> {
    let relay_map = cfg.relay_map(ResourceUse::DataRelay)?;
    let policy_cfg = cfg.clone();
    let stun_cfg = cfg.clone();
    let policy = RelayResourcePolicy::new(move |url, usage| {
        let mapped = match usage {
            RelayResourceUse::DataRelay => ResourceUse::DataRelay,
            RelayResourceUse::Observation => ResourceUse::Observation,
            RelayResourceUse::Signaling => ResourceUse::Signaling,
            RelayResourceUse::Lookup => ResourceUse::Lookup,
        };
        policy_cfg.allows(url.as_str(), mapped)
    })
    .with_udp_stun_observers(move || stun_cfg.udp_stun_resources());
    let ep = iroh::Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(relay_map.clone()))
        .relay_resource_policy(policy)
        .bind()
        .await
        .map_err(|e| format!("failed to bind probe endpoint: {e}"))?;
    Ok((ep, relay_map))
}

async fn wait_udp_observation(ep: &iroh::Endpoint, timeout: Duration) -> UdpObservation {
    let mut watcher = ep.udp_observation();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let current = watcher.get();
        match &current {
            UdpObservation::Fresh { .. } | UdpObservation::Disabled => return current,
            UdpObservation::Failed(_) | UdpObservation::Pending => {}
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return watcher.get();
        }
        match tokio::time::timeout(rem, watcher.updated()).await {
            Ok(Ok(_)) => {}
            _ => return watcher.get(),
        }
    }
}

fn nat_from_udp_observation(obs: &UdpObservation) -> NatObservation {
    match obs {
        UdpObservation::Fresh {
            addresses,
            mapping_varies_by_dest,
            ..
        } => {
            let mk = |address| ObservedEndpoint {
                address,
                mapping_varies_by_dest_ip: None,
            };
            NatObservation {
                ipv4: addresses.iter().copied().find(SocketAddr::is_ipv4).map(mk),
                ipv6: addresses.iter().copied().find(SocketAddr::is_ipv6).map(mk),
                mapping_varies_by_dest_ip: *mapping_varies_by_dest,
                ..NatObservation::default()
            }
        }
        _ => NatObservation::default(),
    }
}

async fn run_standalone_netcheck(cfg: &ResourceConfig, timeout: Duration) -> Result<NetcheckReport, ClientError> {
    let relay_urls = configured_relay_urls(cfg);
    let (ep, _) = build_probe_endpoint(cfg).await?;
    let obs = wait_udp_observation(&ep, timeout).await;
    let nat = nat_from_udp_observation(&obs);
    let _ = tokio::time::timeout(Duration::from_secs(3), ep.close()).await;
    Ok(run_netcheck(NetcheckConfig {
        relay_urls,
        probe: Arc::new(DirectNatProbe { nat }),
        ..Default::default()
    })
    .await)
}

async fn run_client_netcheck(
    _client: &NativeClient,
    cfg: &ResourceConfig,
    json_mode: bool,
) {
    match tokio::time::timeout(
        Duration::from_secs(15),
        run_standalone_netcheck(cfg, Duration::from_secs(10)),
    )
    .await
    {
        Ok(Ok(report)) => emit_netcheck(&report, json_mode),
        Ok(Err(err)) => {
            eprintln!("[NETCHECK] probe endpoint failed ({err}); falling back to relay-only netcheck");
            let report = run_netcheck(NetcheckConfig {
                relay_urls: configured_relay_urls(cfg),
                ..Default::default()
            })
            .await;
            emit_netcheck(&report, json_mode);
        }
        Err(_) => {
            eprintln!("[NETCHECK] timed out after 15s; skipping");
        }
    }
}

fn load_invitation(spec: &str) -> Result<ClientInvitation, ClientError> {
    let trimmed = spec.trim();
    if trimmed.starts_with("miocube://") || trimmed.starts_with('{') {
        return Ok(ClientInvitation::decode(trimmed.as_bytes())?);
    }
    let bytes = fs::read(trimmed)?;
    Ok(ClientInvitation::decode(&bytes)?)
}

fn format_custom_addrs(client: &NativeClient) -> Vec<String> {
    client
        .address()
        .addrs
        .iter()
        .filter_map(|addr| match addr {
            TransportAddr::Custom(custom) => Some(format!("{custom:?}")),
            _ => None,
        })
        .collect()
}

fn emit_address_block(client: &NativeClient, json_mode: bool) {
    let addr = client.address();
    let ips: Vec<String> = addr.ip_addrs().map(|a| a.to_string()).collect();
    let relays: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
    let tcp: Vec<String> = client
        .tcp_listen_addrs()
        .into_iter()
        .map(|a| a.to_string())
        .collect();
    let custom = format_custom_addrs(client);
    if json_mode {
        println!(
            "{}",
            json!({
                "event": "address",
                "ts_ms": unix_ms(),
                "endpoint_id": addr.id.to_string(),
                "relays": relays,
                "ip_addrs": ips,
                "tcp_listen_addrs": tcp,
                "custom_addrs": custom,
            })
        );
    } else {
        println!("[ADDR ts={}] id={}", unix_secs(), addr.id);
        println!("  relays   : {:?}", relays);
        println!("  udp_addrs: {:?}", ips);
        println!("  tcp_addrs: {:?}", tcp);
        if !custom.is_empty() {
            println!("  custom   : {:?}", custom);
        }
    }
}

fn emit_netcheck(report: &NetcheckReport, json_mode: bool) {
    if json_mode {
        println!(
            "{}",
            json!({
                "event": "netcheck",
                "ts_ms": unix_ms(),
                "report": report,
            })
        );
        return;
    }
    println!(
        "[NETCHECK ts={}] code={:?} udp_ok={} local_v4={:?} local_v6={:?} varies={:?} hairpin={:?} upnp={:?} natpmp={:?} pcp={:?}",
        unix_secs(),
        report.summary_code,
        report.udp_available,
        report.local_ipv4,
        report.local_ipv6,
        report.mapping_varies_by_dest_ip,
        report.hairpinning,
        report.port_mapping.upnp,
        report.port_mapping.nat_pmp,
        report.port_mapping.pcp,
    );
    println!(
        "  observed_v4={:?} observed_v6={:?} preferred_relay={:?} (relays={})",
        report.ipv4.as_ref().map(|e| e.address.to_string()),
        report.ipv6.as_ref().map(|e| e.address.to_string()),
        report.preferred_relay,
        report.relays.len(),
    );
    for relay in &report.relays {
        let probe = match relay.probe {
            RelayProbeOutcome::NotProbed => "not_probed".to_string(),
            RelayProbeOutcome::TimedOut => "timeout".to_string(),
            RelayProbeOutcome::Unreachable => "unreachable".to_string(),
            RelayProbeOutcome::Reachable { rtt_ms } => format!("{rtt_ms}ms"),
        };
        println!(
            "  relay {}: {} ({}){}",
            relay.name,
            probe,
            relay.url,
            if relay.preferred { " [PREFERRED]" } else { "" }
        );
    }
}

// ---------- Standalone focused probes (`probe`) ----------

fn stun_binding_request() -> ([u8; 20], [u8; 12]) {
    let mut tx = [0u8; 12];
    for (i, b) in tx.iter_mut().enumerate() {
        *b = ((unix_ms() as u64).wrapping_mul(6364136223846793005).wrapping_add(i as u64) >> 24) as u8;
    }
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&[0x00, 0x01]); // Binding Request
    req[2..4].copy_from_slice(&[0x00, 0x00]); // Length = 0
    req[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]); // Magic cookie
    req[8..20].copy_from_slice(&tx);
    (req, tx)
}

fn parse_stun_binding_response(header: &[u8; 20], attrs: &[u8], tx: &[u8; 12]) -> io::Result<SocketAddr> {
    if header[0..2] != [0x01, 0x01]
        || header[4..8] != [0x21, 0x12, 0xa4, 0x42]
        || header[8..20] != tx[..]
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid STUN header"));
    }
    let mut offset = 0usize;
    let mut mapped = None;
    while offset + 4 <= attrs.len() {
        let kind = u16::from_be_bytes([attrs[offset], attrs[offset + 1]]);
        let len = u16::from_be_bytes([attrs[offset + 2], attrs[offset + 3]]) as usize;
        let end = offset + 4 + len;
        if end > attrs.len() {
            break;
        }
        let val = &attrs[offset + 4..end];
        if kind == 0x0020 && len >= 8 {
            let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
            match (val[1], len) {
                (1, 8) => {
                    let ip = Ipv4Addr::from(
                        u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ 0x2112a442,
                    );
                    return Ok(SocketAddr::new(IpAddr::V4(ip), port));
                }
                (2, 20) => {
                    let mut mask = [0u8; 16];
                    mask[0..4].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
                    mask[4..16].copy_from_slice(tx);
                    let mut octets = [0u8; 16];
                    for i in 0..16 {
                        octets[i] = val[4 + i] ^ mask[i];
                    }
                    return Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port));
                }
                _ => {}
            }
        } else if kind == 0x0001 && len >= 8 && mapped.is_none() {
            let port = u16::from_be_bytes([val[2], val[3]]);
            if val[1] == 1 && len == 8 {
                let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
                mapped = Some(SocketAddr::new(IpAddr::V4(ip), port));
            }
        }
        offset += 4 + ((len + 3) & !3);
    }
    mapped.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing MAPPED-ADDRESS"))
}

async fn single_tcp_stun_probe(
    target: SocketAddr,
    bind_local: Option<SocketAddr>,
    timeout: Duration,
) -> io::Result<(SocketAddr, SocketAddr, Duration)> {
    let start = Instant::now();
    let domain = if target.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    sock.set_nonblocking(true)?;
    if let Some(local) = bind_local {
        sock.bind(&local.into())?;
    }
    let std_stream = tokio::net::TcpSocket::from_std_stream(sock.into());
    let mut stream = tokio::time::timeout(timeout, std_stream.connect(target))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tcp connect timeout"))??;
    let local_addr = stream.local_addr()?;
    let (req, tx) = stun_binding_request();
    tokio::time::timeout(timeout, stream.write_all(&req))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stun write timeout"))??;
    let mut header = [0u8; 20];
    tokio::time::timeout(timeout, stream.read_exact(&mut header))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stun header read timeout"))??;
    let body_len = u16::from_be_bytes([header[2], header[3]]) as usize;
    if body_len > 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "stun body too large"));
    }
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        tokio::time::timeout(timeout, stream.read_exact(&mut body))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stun body read timeout"))??;
    }
    let mapped = parse_stun_binding_response(&header, &body, &tx)?;
    let rtt = start.elapsed();
    drop(stream);
    Ok((local_addr, mapped, rtt))
}

async fn run_probe_ifaces(ep: &iroh::Endpoint) {
    println!("=== [PROBE:IFACES] ===");
    println!("  bound_sockets: {:?}", ep.bound_sockets());
    let addr = ep.addr();
    let mut v4_count = 0usize;
    let mut v6_count = 0usize;
    let mut private_lan = 0usize;
    let mut public = 0usize;
    let mut overlay = 0usize;
    let mut other = 0usize;
    let mut ips: Vec<SocketAddr> = addr.ip_addrs().copied().collect();
    ips.sort();
    for sa in &ips {
        if sa.is_ipv4() {
            v4_count += 1;
        } else {
            v6_count += 1;
        }
        let scope = ep.classify_ip_scope(sa.ip());
        match scope {
            Some(iroh::AddressScope::PrivateLan) => private_lan += 1,
            Some(iroh::AddressScope::Public) => public += 1,
            Some(iroh::AddressScope::Overlay) => overlay += 1,
            None => other += 1,
        }
        println!("  {:42} scope={:?}", sa, scope);
    }
    println!(
        "  summary: total={} v4={} v6={} private_lan={} public={} overlay={} other={}",
        ips.len(),
        v4_count,
        v6_count,
        private_lan,
        public,
        overlay,
        other
    );
}

async fn run_probe_relay(cfg: &ResourceConfig, timeout: Duration) {
    println!("=== [PROBE:RELAY] ===");
    let relays = configured_relay_urls(cfg);
    println!("  configured_relays ({}): {:?}", relays.len(), relays);
    for url_str in &relays {
        let Ok(url) = url_str.parse::<RelayUrl>() else {
            println!("  [ERR] invalid url: {url_str}");
            continue;
        };
        let host = url.host_str().unwrap_or("");
        let port = url.port().unwrap_or(if url.scheme() == "http" { 80 } else { 443 });
        println!("  relay {url_str} ({host}:{port}):");
        let resolved: Vec<SocketAddr> = match tokio::time::timeout(
            timeout,
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Ok(Ok(iter)) => iter.collect(),
            Ok(Err(e)) => {
                println!("    DNS ERROR: {e} (raw_os={:?})", e.raw_os_error());
                continue;
            }
            Err(_) => {
                println!("    DNS TIMEOUT ({}s)", timeout.as_secs());
                continue;
            }
        };
        let mut v4: Vec<SocketAddr> = resolved.iter().copied().filter(SocketAddr::is_ipv4).collect();
        let mut v6: Vec<SocketAddr> = resolved.iter().copied().filter(SocketAddr::is_ipv6).collect();
        v4.sort();
        v4.dedup();
        v6.sort();
        v6.dedup();
        for (fam, list) in [("IPv4", &v4), ("IPv6", &v6)] {
            if list.is_empty() {
                println!("    {fam}: <no DNS records>");
                continue;
            }
            for target in list {
                let t0 = Instant::now();
                match tokio::time::timeout(timeout, TcpStream::connect(target)).await {
                    Ok(Ok(_stream)) => {
                        println!(
                            "    {fam} {:42} TCP_OK {:.1}ms",
                            target,
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    Ok(Err(e)) => {
                        println!(
                            "    {fam} {:42} TCP_ERR kind={:?} raw_os={:?} err={}",
                            target,
                            e.kind(),
                            e.raw_os_error(),
                            e
                        );
                    }
                    Err(_) => {
                        println!(
                            "    {fam} {:42} TCP_TIMEOUT ({}s)",
                            target,
                            timeout.as_secs()
                        );
                    }
                }
            }
        }
    }
}

async fn run_probe_udp_qad(ep: &iroh::Endpoint, cfg: &ResourceConfig, timeout: Duration, json_mode: bool) {
    println!("=== [PROBE:UDP-QAD] ===");
    let obs = wait_udp_observation(ep, timeout).await;
    println!("  raw_udp_observation: {obs:?}");
    let nat = nat_from_udp_observation(&obs);
    let report = run_netcheck(NetcheckConfig {
        relay_urls: configured_relay_urls(cfg),
        probe: Arc::new(DirectNatProbe { nat }),
        ..Default::default()
    })
    .await;
    emit_netcheck(&report, json_mode);
}

async fn run_probe_udp_stun(ep: &iroh::Endpoint, relay_map: &RelayMap, cfg: &ResourceConfig, timeout: Duration) {
    println!("=== [PROBE:UDP-STUN] ===");
    let stun_urls = cfg.udp_stun_resources();
    println!(
        "  qad_relays={} udp_stun_servers={:?}",
        relay_map.len(),
        stun_urls.iter().map(|u| u.to_string()).collect::<Vec<_>>()
    );
    for (label, family) in [
        ("IPv4", ObservationFamily::Ipv4),
        ("IPv6", ObservationFamily::Ipv6),
    ] {
        let t0 = Instant::now();
        match tokio::time::timeout(
            timeout,
            ep.observe_udp_mapping_round_for_family(relay_map, &stun_urls, family),
        )
        .await
        {
            Ok(Ok(seq)) => {
                let mut distinct_mapped = BTreeSet::new();
                println!(
                    "  {label}: OK ({:.1}ms) samples={} local_ips={:?}",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    seq.samples.len(),
                    seq.local_ips
                );
                for s in &seq.samples {
                    distinct_mapped.insert(s.mapped);
                    println!(
                        "    sample observer={} dest={} -> mapped={}",
                        s.observer, s.destination, s.mapped
                    );
                }
                let varies = if seq.samples.len() >= 2 {
                    Some(distinct_mapped.len() > 1)
                } else {
                    None
                };
                println!("    mapping_varies_by_dest={varies:?}");
            }
            Ok(Err(e)) => {
                println!(
                    "  {label}: ERR ({:.1}ms) kind={:?} raw_os={:?} err={}",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    e.kind(),
                    e.raw_os_error(),
                    e
                );
            }
            Err(_) => {
                println!("  {label}: TIMEOUT ({}s)", timeout.as_secs());
            }
        }
    }
}

async fn run_probe_tcp_stun(cfg: &ResourceConfig, timeout: Duration) {
    println!("=== [PROBE:TCP-STUN] ===");
    let observers = cfg.tcp_stun_resources();
    println!(
        "  tcp_stun_observers ({}): {:?}",
        observers.len(),
        observers.iter().map(|u| u.to_string()).collect::<Vec<_>>()
    );
    for url in &observers {
        let host = url.host_str().unwrap_or("");
        let port = url.port().unwrap_or(3478);
        let resolved: Vec<SocketAddr> = match tokio::time::timeout(
            timeout,
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Ok(Ok(iter)) => iter.collect(),
            Ok(Err(e)) => {
                println!("  {url}: DNS ERROR {e}");
                continue;
            }
            Err(_) => {
                println!("  {url}: DNS TIMEOUT");
                continue;
            }
        };
        let first_v4 = resolved.iter().copied().find(SocketAddr::is_ipv4);
        let first_v6 = resolved.iter().copied().find(SocketAddr::is_ipv6);
        for (fam, target_opt) in [("IPv4", first_v4), ("IPv6", first_v6)] {
            let Some(target) = target_opt else {
                println!("  {url} {fam}: <no DNS records>");
                continue;
            };
            match single_tcp_stun_probe(target, None, timeout).await {
                Ok((local1, mapped1, rtt1)) => {
                    println!(
                        "  {url} {fam} target={target} #1 OK local={local1} -> mapped={mapped1} rtt={:.1}ms",
                        rtt1.as_secs_f64() * 1000.0
                    );
                    // Probe #2: intentionally reuse same local port to detect TIME_WAIT / WSAEADDRINUSE.
                    let bind_same = SocketAddr::new(
                        if target.is_ipv4() {
                            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
                        } else {
                            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
                        },
                        local1.port(),
                    );
                    match single_tcp_stun_probe(target, Some(bind_same), timeout).await {
                        Ok((local2, mapped2, rtt2)) => {
                            println!(
                                "  {url} {fam} target={target} #2(reuse_port={}) OK local={local2} -> mapped={mapped2} rtt={:.1}ms",
                                local1.port(),
                                rtt2.as_secs_f64() * 1000.0
                            );
                        }
                        Err(e) => {
                            println!(
                                "  {url} {fam} target={target} #2(reuse_port={}) ERR kind={:?} raw_os={:?} err={}",
                                local1.port(),
                                e.kind(),
                                e.raw_os_error(),
                                e
                            );
                        }
                    }
                    // Probe #3: fresh ephemeral port to observe NAT port delta.
                    match single_tcp_stun_probe(target, None, timeout).await {
                        Ok((local3, mapped3, rtt3)) => {
                            let delta = (mapped3.port() as i32) - (mapped1.port() as i32);
                            println!(
                                "  {url} {fam} target={target} #3(fresh_port) OK local={local3} -> mapped={mapped3} delta={delta:+} rtt={:.1}ms",
                                rtt3.as_secs_f64() * 1000.0
                            );
                        }
                        Err(e) => {
                            println!(
                                "  {url} {fam} target={target} #3(fresh_port) ERR kind={:?} raw_os={:?} err={}",
                                e.kind(),
                                e.raw_os_error(),
                                e
                            );
                        }
                    }
                }
                Err(e) => {
                    println!(
                        "  {url} {fam} target={target} #1 ERR kind={:?} raw_os={:?} err={}",
                        e.kind(),
                        e.raw_os_error(),
                        e
                    );
                }
            }
        }
    }
}

async fn run_probe_cmd(parsed: &ParsedArgs) -> Result<(), ClientError> {
    enable_stderr_diagnostics(parsed.run.filter.as_deref(), parsed.run.stderr_trace);
    let cfg = build_resource_config(ResourceConfig::default(), &parsed.run)?;
    let timeout = Duration::from_secs(parsed.probe_timeout_secs.max(1));
    println!(
        "[PROBE ts={}] os={} arch={} suite={:?} timeout={}s relays={}",
        unix_secs(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        parsed.suite,
        timeout.as_secs(),
        configured_relay_urls(&cfg).len()
    );

    let needs_endpoint = matches!(
        parsed.suite,
        ProbeSuite::All | ProbeSuite::Ifaces | ProbeSuite::UdpQad | ProbeSuite::UdpStun
    );
    let ep_pair = if needs_endpoint {
        Some(build_probe_endpoint(&cfg).await?)
    } else {
        None
    };

    match parsed.suite {
        ProbeSuite::Ifaces => {
            let (ep, _) = ep_pair.as_ref().unwrap();
            run_probe_ifaces(ep).await;
        }
        ProbeSuite::Relay => {
            run_probe_relay(&cfg, timeout).await;
        }
        ProbeSuite::UdpQad => {
            let (ep, _) = ep_pair.as_ref().unwrap();
            run_probe_udp_qad(ep, &cfg, timeout, parsed.run.json).await;
        }
        ProbeSuite::UdpStun => {
            let (ep, relay_map) = ep_pair.as_ref().unwrap();
            run_probe_udp_stun(ep, relay_map, &cfg, timeout).await;
        }
        ProbeSuite::TcpStun => {
            run_probe_tcp_stun(&cfg, timeout).await;
        }
        ProbeSuite::All => {
            let (ep, relay_map) = ep_pair.as_ref().unwrap();
            run_probe_ifaces(ep).await;
            run_probe_relay(&cfg, timeout).await;
            run_probe_udp_qad(ep, &cfg, timeout, parsed.run.json).await;
            run_probe_udp_stun(ep, relay_map, &cfg, timeout).await;
            run_probe_tcp_stun(&cfg, timeout).await;
        }
    }

    if let Some((ep, _)) = ep_pair {
        let _ = tokio::time::timeout(Duration::from_secs(3), ep.close()).await;
    }
    Ok(())
}

// ---------- Team run / snapshots / pings ----------

fn emit_links(client: &NativeClient, links: &MemberLinks, json_mode: bool) {
    let addr = client.address();
    let ips: Vec<String> = addr.ip_addrs().map(|a| a.to_string()).collect();
    let relays: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
    let tcp: Vec<String> = client
        .tcp_listen_addrs()
        .into_iter()
        .map(|a| a.to_string())
        .collect();

    if json_mode {
        let peers_json: Vec<_> = links
            .peers
            .iter()
            .map(|p| {
                json!({
                    "peer": p.peer.to_string(),
                    "display_name": p.display_name,
                    "session_id": p.session.as_ref().and_then(|s| s.id.clone()),
                    "paths": p.session.as_ref().map(|s| &s.paths),
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "event": "snapshot",
                "ts_ms": unix_ms(),
                "self": {
                    "id": addr.id.to_string(),
                    "relays": relays,
                    "udp_addrs": ips,
                    "tcp_addrs": tcp,
                },
                "member_data_relay_enabled": links.member_data_relay_enabled,
                "member_data_relay_available": links.member_data_relay_available,
                "peers": peers_json,
            })
        );
        return;
    }

    println!(
        "[SNAPSHOT ts={}] self={} relays={} udp={} tcp={} peers={}",
        unix_secs(),
        short_id(addr.id),
        relays.len(),
        ips.len(),
        tcp.len(),
        links.peers.len()
    );
    println!("  self.udp={:?} self.tcp={:?}", ips, tcp);
    for peer in &links.peers {
        let label = peer.display_name.as_deref().unwrap_or("-");
        match &peer.session {
            None => {
                println!(
                    "  peer {} ({}): <no active session>",
                    short_id(peer.peer),
                    label
                );
            }
            Some(session) => {
                println!(
                    "  peer {} ({}) session={} paths={}:",
                    short_id(peer.peer),
                    label,
                    session.id.as_deref().unwrap_or("-"),
                    session.paths.len()
                );
                for p in &session.paths {
                    let rtt = p
                        .quality
                        .rtt_us
                        .map(|us| format!("{:.2}ms", us as f64 / 1000.0))
                        .unwrap_or_else(|| "-".to_string());
                    let loss = p
                        .quality
                        .lost_packets
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "-".to_string());
                    let scope = p
                        .address_scope
                        .map(|s| s.as_str())
                        .unwrap_or("-");
                    let via = p
                        .relay_via
                        .map(short_id)
                        .unwrap_or_else(|| "-".to_string());
                    println!(
                        "    {} path={} kind={:?} scope={} rtt={} loss={} via={}",
                        if p.selected { "*" } else { " " },
                        p.id,
                        p.kind,
                        scope,
                        rtt,
                        loss,
                        via,
                    );
                }
            }
        }
    }
}

fn emit_ping(peer: EndpointId, name: Option<&str>, ping: &MemberPing, json_mode: bool) {
    let acq = match ping.acquisition {
        Some(MemberAcquisition::Reused) => "reused",
        Some(MemberAcquisition::Joined { .. }) => "joined",
        Some(MemberAcquisition::Started { .. }) => "started",
        None => "none",
    };
    if json_mode {
        println!(
            "{}",
            json!({
                "event": "ping",
                "ts_ms": unix_ms(),
                "peer": peer.to_string(),
                "display_name": name,
                "request_id": ping.request_id,
                "session_id": ping.session_id,
                "acquisition": acq,
                "total_ms": ping.total_time.as_secs_f64() * 1000.0,
                "response_ms": ping.response_time.map(|d| d.as_secs_f64() * 1000.0),
                "failure": ping.failure.as_ref().map(|f| json!({
                    "stage": f.stage,
                    "reason": f.reason,
                })),
            })
        );
        return;
    }
    let label = name.unwrap_or("-");
    match &ping.failure {
        None => {
            let resp = ping
                .response_time
                .map(|d| format!("{:.2}ms", d.as_secs_f64() * 1000.0))
                .unwrap_or_else(|| "-".to_string());
            println!(
                "[PING ts={}] peer={} ({}) OK acq={} session={} resp={} total={:.2}ms",
                unix_secs(),
                short_id(peer),
                label,
                acq,
                ping.session_id.as_deref().unwrap_or("-"),
                resp,
                ping.total_time.as_secs_f64() * 1000.0,
            );
        }
        Some(fail) => {
            println!(
                "[PING ts={}] peer={} ({}) FAIL stage={:?} acq={} total={:.2}ms reason={}",
                unix_secs(),
                short_id(peer),
                label,
                fail.stage,
                acq,
                ping.total_time.as_secs_f64() * 1000.0,
                fail.reason,
            );
        }
    }
}

fn short_id(id: EndpointId) -> String {
    let s = id.to_string();
    s.chars().take(10).collect()
}

fn peer_matches(filter: &str, peer: EndpointId, name: Option<&str>) -> bool {
    let id = peer.to_string();
    filter
        .split(',')
        .map(str::trim)
        .filter(|tok| !tok.is_empty())
        .any(|tok| {
            id.starts_with(tok)
                || name.is_some_and(|n| n.eq_ignore_ascii_case(tok) || n.contains(tok))
        })
}

async fn wait_member_ready(client: &NativeClient, timeout: Duration) -> Result<(), ClientError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let st = client.status().await;
        if st.member_ready() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for member_ready (admission={:?}, recovery_saved={})",
                st.admission, st.recovery_saved
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn run_pings_for_peer(
    client: &NativeClient,
    peer: EndpointId,
    name: Option<&str>,
    budget: Duration,
    concurrency: usize,
    json_mode: bool,
) {
    if concurrency <= 1 {
        match tokio::time::timeout(budget, client.ping_member(peer)).await {
            Ok(ping) => emit_ping(peer, name, &ping, json_mode),
            Err(_) => {
                println!(
                    "[PING ts={}] peer={} ({}) TIMEOUT ({:.1}s)",
                    unix_secs(),
                    short_id(peer),
                    name.unwrap_or("-"),
                    budget.as_secs_f64(),
                );
            }
        }
        return;
    }
    let mut pending: Vec<_> = (0..concurrency)
        .map(|idx| {
            Box::pin(async move {
                let res = tokio::time::timeout(budget, client.ping_member(peer)).await;
                (idx, res)
            })
        })
        .collect();
    let mut results = Vec::with_capacity(concurrency);
    std::future::poll_fn(|cx| {
        let mut i = 0;
        while i < pending.len() {
            match pending[i].as_mut().poll(cx) {
                std::task::Poll::Ready(item) => {
                    results.push(item);
                    pending.swap_remove(i);
                }
                std::task::Poll::Pending => i += 1,
            }
        }
        if pending.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results.sort_by_key(|(idx, _)| *idx);
    for (idx, res) in results {
        match res {
            Ok(ping) => emit_ping(peer, name, &ping, json_mode),
            Err(_) => {
                println!(
                    "[PING ts={}] peer={} ({}) #{idx} TIMEOUT ({:.1}s)",
                    unix_secs(),
                    short_id(peer),
                    name.unwrap_or("-"),
                    budget.as_secs_f64(),
                );
            }
        }
    }
}

async fn run_loop(
    client: NativeClient,
    _lease: HostLease,
    opts: &RunOptions,
    effective_cfg: &ResourceConfig,
    guards: &DiagnosticGuards,
) -> Result<(), ClientError> {
    println!(
        "[NETLAB] running pid={} mode={} udp_direct={} tcp_direct={} ip_family={:?} public_only={} relays={} link_log={} trace_log={}",
        std::process::id(),
        opts.mode.as_str(),
        !effective_cfg.udp_direct_disabled,
        !effective_cfg.tcp_direct_disabled,
        effective_cfg.direct_ip_family,
        effective_cfg.direct_public_only,
        configured_relay_urls(effective_cfg).len(),
        guards.link_log_path.display(),
        guards.trace_log_path.display(),
    );
    emit_address_block(&client, opts.json);
    run_client_netcheck(&client, effective_cfg, opts.json).await;

    let start = tokio::time::Instant::now();
    let deadline = opts
        .duration_secs
        .map(|s| start + Duration::from_secs(s));

    let mut snap_tick = tokio::time::interval(Duration::from_secs(opts.interval_secs.max(1)));
    snap_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut ping_tick = tokio::time::interval(Duration::from_secs(opts.ping_interval_secs.max(1)));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut nc_tick = if opts.netcheck_interval_secs > 0 {
        let mut t = tokio::time::interval(Duration::from_secs(opts.netcheck_interval_secs));
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        t.tick().await;
        Some(t)
    } else {
        None
    };

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<String>(32);
    if opts.duration_secs.is_none() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if cmd_tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let ping_concurrency = opts.concurrency.max(1);

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                println!("[NETLAB] Ctrl-C received, closing cleanly...");
                break;
            }
            _ = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                println!("[NETLAB] duration reached ({}s), closing cleanly...", opts.duration_secs.unwrap_or(0));
                break;
            }
            _ = snap_tick.tick() => {
                let links = client.member_links().await;
                emit_links(&client, &links, opts.json);
            }
            _ = ping_tick.tick(), if !opts.no_ping => {
                let links = client.member_links().await;
                for peer in &links.peers {
                    if let Some(filter) = opts.ping_peer.as_deref() {
                        if !peer_matches(filter, peer.peer, peer.display_name.as_deref()) {
                            continue;
                        }
                    }
                    let mut budget = Duration::from_secs(12);
                    if let Some(d) = deadline {
                        let rem = d.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        budget = budget.min(rem);
                    }
                    run_pings_for_peer(
                        &client,
                        peer.peer,
                        peer.display_name.as_deref(),
                        budget,
                        ping_concurrency,
                        opts.json,
                    )
                    .await;
                }
            }
            _ = async {
                match nc_tick.as_mut() {
                    Some(t) => { t.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                run_client_netcheck(&client, effective_cfg, opts.json).await;
            }
            Some(line) = cmd_rx.recv() => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                match parts.next().unwrap_or("") {
                    "quit" | "exit" | "stop" => {
                        println!("[NETLAB] quit command received, closing cleanly...");
                        break;
                    }
                    "addr" => emit_address_block(&client, opts.json),
                    "links" | "status" => {
                        let links = client.member_links().await;
                        emit_links(&client, &links, opts.json);
                    }
                    "netcheck" => {
                        run_client_netcheck(&client, effective_cfg, opts.json).await;
                    }
                    "invite" => {
                        match client.issue_precode(unix_secs() + 7 * 24 * 3600, Some(16)).await {
                            Ok(inv) => match inv.text() {
                                Ok(text) => println!("[INVITE] {text}"),
                                Err(e) => println!("[INVITE] encode error: {e}"),
                            },
                            Err(e) => println!("[INVITE] error: {e}"),
                        }
                    }
                    "ping" => {
                        let target = parts.next();
                        let links = client.member_links().await;
                        for peer in &links.peers {
                            if let Some(f) = target {
                                if !peer_matches(f, peer.peer, peer.display_name.as_deref()) {
                                    continue;
                                }
                            }
                            run_pings_for_peer(
                                &client,
                                peer.peer,
                                peer.display_name.as_deref(),
                                Duration::from_secs(12),
                                ping_concurrency,
                                opts.json,
                            )
                            .await;
                        }
                    }
                    other => {
                        println!("[NETLAB] unknown interactive command '{other}' (try: addr, links, netcheck, ping [peer], invite, quit)");
                    }
                }
            }
        }
    }

    let _ = io::stdout().flush();
    match tokio::time::timeout(Duration::from_secs(5), client.close()).await {
        Ok(res) => res?,
        Err(_) => eprintln!("[NETLAB] client.close() timed out after 5s"),
    }
    Ok(())
}

async fn apply_temporary_config(
    canonical_dir: &Path,
    opts: &RunOptions,
) -> Result<(ResourceConfig, Option<ResourceConfig>), ClientError> {
    let node = NativeNetwork::open(canonical_dir).await?;
    let original = node.resource_configuration()?;
    if !has_config_override(opts) {
        return Ok((original, None));
    }
    let overridden = build_resource_config(original.clone(), opts)?;
    node.save_resource_configuration(&overridden)?;
    Ok((overridden, Some(original)))
}

async fn restore_temporary_config(canonical_dir: &Path, original: Option<ResourceConfig>) {
    if let Some(orig) = original {
        if let Ok(node) = NativeNetwork::open(canonical_dir).await {
            let _ = node.save_resource_configuration(&orig);
        }
    }
}

async fn run_main() -> Result<(), ClientError> {
    let parsed = parse_args()?;
    if parsed.cmd == "version" {
        println!(
            "miocube-netlab os={} arch={} pid={}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::process::id()
        );
        return Ok(());
    }

    if parsed.cmd == "probe" {
        return run_probe_cmd(&parsed).await;
    }

    if parsed.cmd == "netcheck" && parsed.dir.is_none() {
        enable_stderr_diagnostics(parsed.run.filter.as_deref(), parsed.run.stderr_trace);
        let cfg = build_resource_config(ResourceConfig::default(), &parsed.run)?;
        let report = run_standalone_netcheck(
            &cfg,
            Duration::from_secs(parsed.probe_timeout_secs.max(1)),
        )
        .await?;
        emit_netcheck(&report, parsed.run.json);
        return Ok(());
    }

    let dir = parsed.dir.ok_or("--dir <PATH> is required")?;
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let lease = HostLease::acquire(&dir)?;
    let canonical_dir = lease.directory().to_path_buf();
    let guards = enable_all_diagnostics(
        &canonical_dir,
        parsed.run.filter.as_deref(),
        parsed.run.stderr_trace,
    )?;

    match parsed.cmd.as_str() {
        "init" => {
            let alias = parse_alias(parsed.name.as_deref())?;
            let cfg = build_resource_config(ResourceConfig::default(), &parsed.run)?;
            let client = if has_config_override(&parsed.run) {
                let c = NativeClient::create_with_resources(
                    &canonical_dir,
                    Ipv4Addr::UNSPECIFIED,
                    cfg.clone(),
                )
                .await?;
                if let Some(raw_name) = parsed.name.as_deref() {
                    let _ = c.set_device_display_name(raw_name).await;
                }
                c
            } else {
                NativeClient::create_named(&canonical_dir, Ipv4Addr::UNSPECIFIED, alias.as_ref())
                    .await?
            };
            client.mark_recovery_exported().await?;
            client.acknowledge_recovery_saved().await?;
            if !parsed.run.https_observes.is_empty() || !parsed.run.policy_relays.is_empty() {
                let snap = serde_json::to_value(client.network_policy_snapshot().await?)?;
                let mut policy_val = json!({
                    "revision": snap["revision"],
                    "updated_at_ms": snap["updated_at_ms"],
                    "custom_nodes": snap["custom_nodes"],
                    "data_relays": snap["data_relays"],
                    "signaling": snap["signaling"],
                    "observation": snap["observation"],
                });
                let obj = policy_val.as_object_mut().expect("policy object");
                for (idx, url) in parsed.run.https_observes.iter().rev().enumerate() {
                    let clean = url.trim().trim_end_matches('/').to_string();
                    obj.get_mut("custom_nodes")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("custom_nodes")
                        .push(json!({
                            "id": format!("obs-{idx}"),
                            "url": clean,
                            "label": format!("obs-{idx}"),
                            "capabilities": ["observation"],
                        }));
                    obj.get_mut("observation")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("observation")
                        .insert(
                            0,
                            json!({
                                "kind": "https_observe",
                                "url": clean,
                                "enabled": true,
                            }),
                        );
                }
                for (idx, url) in parsed.run.policy_relays.iter().rev().enumerate() {
                    let clean = url.trim().trim_end_matches('/').to_string();
                    let relay_url = format!("{clean}/");
                    obj.get_mut("custom_nodes")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("custom_nodes")
                        .push(json!({
                            "id": format!("relay-{idx}"),
                            "url": relay_url,
                            "label": format!("relay-{idx}"),
                            "capabilities": ["data_relay", "signaling", "observation"],
                        }));
                    obj.get_mut("data_relays")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("data_relays")
                        .insert(
                            0,
                            json!({
                                "kind": "external_relay",
                                "url": relay_url,
                                "enabled": true,
                            }),
                        );
                    obj.get_mut("signaling")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("signaling")
                        .insert(
                            0,
                            json!({
                                "kind": "iroh_relay",
                                "url": relay_url,
                                "enabled": true,
                            }),
                        );
                    let obs = obj
                        .get_mut("observation")
                        .and_then(serde_json::Value::as_array_mut)
                        .expect("observation");
                    let insert_at = parsed.run.https_observes.len().min(obs.len());
                    obs.insert(
                        insert_at,
                        json!({
                            "kind": "iroh_qad",
                            "url": relay_url,
                            "enabled": true,
                        }),
                    );
                }
                client
                    .save_network_policy(serde_json::from_value(policy_val)?)
                    .await?;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            let invitation = client
                .issue_precode(unix_secs() + parsed.expires, parsed.max_uses)
                .await?;
            let invite_text = invitation.text()?;
            if let Some(out) = &parsed.invite_out {
                fs::write(out, format!("{invite_text}\n"))?;
            }
            println!("[INIT] id={}", client.address().id);
            println!("[INVITE] {invite_text}");
            emit_address_block(&client, parsed.run.json);
            if parsed.serve {
                run_loop(client, lease, &parsed.run, &cfg, &guards).await?;
            } else {
                client.close().await?;
            }
        }
        "join" => {
            let invite_spec = parsed
                .invite
                .as_deref()
                .ok_or("join requires --invite <TEXT_OR_FILE>")?;
            let invitation = load_invitation(invite_spec)?;
            let alias = parse_alias(parsed.name.as_deref())?;
            let cfg = build_resource_config(ResourceConfig::default(), &parsed.run)?;
            let client = if has_config_override(&parsed.run) {
                let c = NativeClient::join_with_resources(
                    &canonical_dir,
                    &invitation,
                    Ipv4Addr::UNSPECIFIED,
                    cfg.clone(),
                )
                .await?;
                if let Some(raw_name) = parsed.name.as_deref() {
                    let _ = c.set_device_display_name(raw_name).await;
                }
                c
            } else {
                NativeClient::join_named(
                    &canonical_dir,
                    &invitation,
                    Ipv4Addr::UNSPECIFIED,
                    alias.as_ref(),
                )
                .await?
            };
            println!(
                "[JOIN] id={} requesting admission via precode...",
                client.address().id
            );
            let stage = client.request_admission(&invitation).await?;
            println!("[JOIN] request_admission returned stage={stage:?}");
            wait_member_ready(&client, Duration::from_secs(45)).await?;
            println!("[JOIN] READY id={}", client.address().id);
            emit_address_block(&client, parsed.run.json);
            if parsed.serve {
                run_loop(client, lease, &parsed.run, &cfg, &guards).await?;
            } else {
                client.close().await?;
            }
        }
        "invite" => {
            let client = NativeClient::open(&canonical_dir, Ipv4Addr::UNSPECIFIED).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let invitation = client
                .issue_precode(unix_secs() + parsed.expires, parsed.max_uses)
                .await?;
            let invite_text = invitation.text()?;
            if let Some(out) = &parsed.invite_out {
                fs::write(out, format!("{invite_text}\n"))?;
            }
            println!("[INVITE] {invite_text}");
            client.close().await?;
        }
        "run" => {
            let (effective_cfg, saved_original) =
                apply_temporary_config(&canonical_dir, &parsed.run).await?;
            let client = match NativeClient::open(&canonical_dir, Ipv4Addr::UNSPECIFIED).await {
                Ok(c) => c,
                Err(e) => {
                    restore_temporary_config(&canonical_dir, saved_original).await;
                    return Err(e);
                }
            };
            let run_res = run_loop(client, lease, &parsed.run, &effective_cfg, &guards).await;
            restore_temporary_config(&canonical_dir, saved_original).await;
            run_res?;
        }
        "netcheck" => {
            let (effective_cfg, saved_original) =
                apply_temporary_config(&canonical_dir, &parsed.run).await?;
            let client = match NativeClient::open(&canonical_dir, Ipv4Addr::UNSPECIFIED).await {
                Ok(c) => c,
                Err(e) => {
                    restore_temporary_config(&canonical_dir, saved_original).await;
                    return Err(e);
                }
            };
            tokio::time::sleep(Duration::from_secs(3)).await;
            emit_address_block(&client, parsed.run.json);
            run_client_netcheck(&client, &effective_cfg, parsed.run.json).await;
            let close_res = tokio::time::timeout(Duration::from_secs(5), client.close()).await;
            restore_temporary_config(&canonical_dir, saved_original).await;
            if let Ok(r) = close_res {
                r?;
            }
        }
        other => {
            return Err(format!("unknown command: {other}\n\n{}", usage()).into());
        }
    }

    Ok(())
}

#[cfg(windows)]
fn main() -> Result<(), ClientError> {
    // SAFETY: invoked at process entry before spawning any worker thread or Tokio runtime.
    unsafe {
        std::env::set_var("MIOCUBE_TRACE_PEER_IPV6", "1");
    }
    const NODE_STACK_SIZE: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name("main".into())
        .stack_size(NODE_STACK_SIZE)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(NODE_STACK_SIZE)
                .enable_all()
                .build()?;
            let res = rt.block_on(run_main());
            rt.shutdown_timeout(Duration::from_secs(2));
            res
        })?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(not(windows))]
fn main() -> Result<(), ClientError> {
    // SAFETY: invoked at process entry before spawning any worker thread or Tokio runtime.
    unsafe {
        std::env::set_var("MIOCUBE_TRACE_PEER_IPV6", "1");
    }
    const NODE_STACK_SIZE: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name("main".into())
        .stack_size(NODE_STACK_SIZE)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(NODE_STACK_SIZE)
                .enable_all()
                .build()?;
            let res = rt.block_on(run_main());
            rt.shutdown_timeout(Duration::from_secs(2));
            res
        })?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
