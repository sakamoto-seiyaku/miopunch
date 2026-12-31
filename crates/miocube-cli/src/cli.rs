use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

use clap::{Args, Parser, Subcommand, ValueEnum, value_parser};
use miocube_core::virtual_network::ip_pool::{Ipv4Cidr, Ipv6Cidr};
use miocube_types::{DigestId, VerifyingKeyId, host_ipc::MemberRoleDto};

#[derive(Parser)]
#[command(name = "miocube", version, about = "Manage and use a MioCube node")]
pub struct Cli {
    /// Write machine-readable output (live diagnostics go to stderr).
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(flatten)]
    pub(crate) endpoint: Endpoint,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Args, Default)]
pub(crate) struct Endpoint {
    /// Unix LocalAPI socket.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Windows LocalAPI named pipe.
    #[arg(long, global = true, value_name = "NAME")]
    pub pipe: Option<String>,
    /// Windows service to contact and authenticate, including with a pipe override.
    #[arg(long, global = true, value_name = "NAME")]
    pub service_name: Option<String>,
    /// Node profile directory.
    #[arg(long, global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    #[command(hide = true)]
    #[command(subcommand)]
    InternalInstaller(crate::windows_installer::Action),
    /// Run the Unix node and LocalAPI listener in the foreground.
    #[cfg(unix)]
    Daemon {
        /// UID allowed to operate the daemon.
        #[arg(long)]
        operator_uid: Option<u32>,
    },
    /// Bring the node online.
    Up,
    /// Take the node offline without leaving its network.
    Down,
    /// Create a network.
    Init {
        #[arg(long)]
        alias: Option<String>,
    },
    /// Join with an invitation or pre-authorization code.
    Join {
        credential: String,
        #[arg(long)]
        precode: bool,
        #[arg(long)]
        alias: Option<String>,
    },
    /// Open, inspect or cancel pairing.
    Pair {
        #[arg(long, conflicts_with_all = ["cancel", "current"])]
        alias: Option<String>,
        #[arg(long, conflicts_with = "current")]
        cancel: bool,
        /// Read the current pairing code without opening a listener.
        #[arg(long)]
        current: bool,
    },
    /// Make one change to the node alias, local operator, or virtual networking.
    #[command(override_usage = "miocube set <SETTING-OPTION> [RELATED-OPTIONS]")]
    Set(SetArgs),
    /// Create a one-time invitation, pre-authorization code, or guest pass.
    Invite(InviteArgs),
    /// List pending join requests.
    Requests,
    /// Approve a join request.
    Approve(AdmissionArgs),
    /// Reject a join request.
    Reject(AdmissionArgs),
    /// Leave the current network.
    Leave {
        /// Confirm leaving the network.
        #[arg(long)]
        yes: bool,
    },
    /// Request admission again after rejection or removal using the saved invitation.
    Reapply,
    /// Show the node's current state.
    Status,
    /// List peers and their advertised services.
    Peers,
    /// Measure round-trip time to a peer.
    Ping {
        peer: String,
        #[arg(short = 'c', default_value = "4", value_parser = value_parser!(u32).range(1..=10))]
        count: u32,
    },
    /// Inspect local UDP, NAT and relay reachability.
    Netcheck,
    /// Inspect peer paths, optionally measuring throughput or re-probing direct routes.
    #[command(subcommand_negates_reqs = true)]
    Links(LinksArgs),
    /// Export redacted daemon logs.
    Logs {
        #[arg(long)]
        max_bytes: Option<usize>,
    },
    /// Open a remote terminal or execute a command.
    Ssh {
        peer: String,
        /// Reattach using the workspace name printed on stderr when opening a shell.
        #[arg(long)]
        workspace: Option<String>,
        /// Command and arguments to run remotely after --.
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Manage local service exposure.
    #[command(subcommand)]
    Serve(Serve),
    /// Forward a local address, or manage background forwards.
    #[command(subcommand_negates_reqs = true)]
    Forward(ForwardArgs),
    /// Transfer files and manage transfer tasks.
    #[command(subcommand)]
    File(FileCommand),
    /// View or change service and virtual network access.
    #[command(subcommand)]
    Acl(Acl),
    /// Inspect virtual networking and manage subnet routes.
    #[command(subcommand)]
    Route(Route),
    /// Import or export an encrypted node backup.
    #[command(subcommand)]
    Backup(Backup),
    /// Export, verify, or acknowledge a network recovery card.
    #[command(subcommand)]
    RecoveryCard(RecoveryCard),
    /// Manage network roles, custody, rotation, migration and replacement.
    #[command(subcommand)]
    Admin(Admin),
    /// Inspect or update the Genesis-signed network access policy and custom nodes.
    #[command(subcommand)]
    NetworkPolicy(NetworkPolicyCmd),
    /// Inspect or update local-only network preferences.
    #[command(subcommand)]
    NetworkPrefs(NetworkPrefsCmd),
    /// Inspect or update daily collaboration sub-preferences.
    #[command(subcommand)]
    DailySubprefs(DailySubprefsCmd),
}

#[derive(Args)]
pub(crate) struct AdmissionArgs {
    /// Full node ID in the APPLICANT column of `miocube requests`.
    pub applicant: VerifyingKeyId,
    /// Original ID in the REQUEST column of the same row.
    pub request_id: String,
}

fn pool_ula(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Ok(String::new());
    }
    let cidr = value.parse::<Ipv6Cidr>().map_err(|e| e.to_string())?;
    if cidr.prefix_len() != 48 || cidr.addr().octets()[0] != 0xfd {
        return Err("expected an fd00::/8 ULA with prefix length 48".into());
    }
    Ok(cidr.to_string())
}

#[derive(Args)]
#[group(required = true, multiple = true)]
pub(crate) struct SetArgs {
    #[arg(long, group = "config_edit")]
    pub alias: Option<String>,
    #[arg(long, group = "config_edit", value_name = "SID_OR_UID")]
    pub operator: Option<String>,
    #[arg(long, group = "config_edit")]
    pub clear_operator: bool,
    /// Switch the local virtual network on or off.
    #[arg(long, value_enum, conflicts_with_all = ["config_edit", "vnet_pool", "claim_vip", "claim_vip6"])]
    pub vnet: Option<Switch>,
    /// Change the shared IPv4 pool. Existing virtual IP connections may disconnect.
    #[arg(long, value_name = "IPV4_CIDR", conflicts_with_all = ["config_edit", "claim_vip", "claim_vip6"])]
    pub vnet_pool: Option<Ipv4Cidr>,
    /// Change the shared IPv6 ULA with --vnet-pool. Defaults to the current ULA.
    // Clap waives a missing required pool when another edit conflicts with it.
    #[arg(
        long,
        value_name = "IPV6_ULA",
        value_parser = pool_ula,
        requires = "vnet_pool",
        conflicts_with_all = [
            "config_edit", "vnet", "claim_vip", "claim_vip6",
            "vnet_claim_ipv4_salt", "vnet_claim_ipv6_salt",
        ]
    )]
    pub vnet_ula: Option<String>,
    /// Claim a replacement IPv4 address (requires host support for IP claims).
    #[arg(long, hide = true, value_name = "IPV4", conflicts_with = "config_edit")]
    pub claim_vip: Option<Ipv4Addr>,
    /// Claim a replacement IPv6 address (requires host support for IP claims).
    #[arg(long, hide = true, value_name = "IPV6", conflicts_with = "config_edit")]
    pub claim_vip6: Option<Ipv6Addr>,
    /// Claim a replacement virtual IPv4 address using this derivation salt.
    #[arg(long, value_name = "SALT", conflicts_with_all = ["config_edit", "vnet", "vnet_pool", "claim_vip", "claim_vip6"])]
    pub vnet_claim_ipv4_salt: Option<u32>,
    /// Claim a replacement virtual IPv6 address. If both salts are supplied, they must match.
    #[arg(long, value_name = "SALT", conflicts_with_all = ["config_edit", "vnet", "vnet_pool", "claim_vip", "claim_vip6"])]
    pub vnet_claim_ipv6_salt: Option<u32>,
    /// Switch all router port-mapping protocols (UPnP, PCP, NAT-PMP) on or off together.
    #[arg(
        long,
        value_enum,
        conflicts_with_all = [
            "config_edit", "vnet", "vnet_pool", "vnet_ula",
            "claim_vip", "claim_vip6", "vnet_claim_ipv4_salt", "vnet_claim_ipv6_salt",
        ]
    )]
    pub port_mapping: Option<Switch>,
    /// Switch UPnP IGD router port mapping on or off.
    #[arg(
        long,
        value_enum,
        conflicts_with_all = [
            "config_edit", "vnet", "vnet_pool", "vnet_ula",
            "claim_vip", "claim_vip6", "vnet_claim_ipv4_salt", "vnet_claim_ipv6_salt",
        ]
    )]
    pub port_mapping_upnp: Option<Switch>,
    /// Switch PCP (RFC 6887) router port mapping on or off.
    #[arg(
        long,
        value_enum,
        conflicts_with_all = [
            "config_edit", "vnet", "vnet_pool", "vnet_ula",
            "claim_vip", "claim_vip6", "vnet_claim_ipv4_salt", "vnet_claim_ipv6_salt",
        ]
    )]
    pub port_mapping_pcp: Option<Switch>,
    /// Switch NAT-PMP (RFC 6886) router port mapping on or off.
    #[arg(
        long,
        value_enum,
        conflicts_with_all = [
            "config_edit", "vnet", "vnet_pool", "vnet_ula",
            "claim_vip", "claim_vip6", "vnet_claim_ipv4_salt", "vnet_claim_ipv6_salt",
        ]
    )]
    pub port_mapping_nat_pmp: Option<Switch>,
}

#[derive(Args)]
pub(crate) struct InviteArgs {
    #[arg(long, group = "invite_kind", conflicts_with = "guest", requires_all = ["uses", "ttl"])]
    pub precode: bool,
    #[arg(long, group = "invite_kind", requires_all = ["service", "ttl"])]
    pub guest: bool,
    #[arg(long, requires = "precode", value_parser = value_parser!(u32).range(1..))]
    pub uses: Option<u32>,
    #[arg(long, requires = "invite_kind", value_name = "SECS", value_parser = value_parser!(u64).range(1..))]
    pub ttl: Option<u64>,
    /// Issue a separate invitation per service. Repeated names are reported as errors.
    /// Notifications are for network members only.
    #[arg(long, requires = "guest", value_name = "SVC")]
    pub service: Vec<String>,
    /// Save a note for each guest on this node only. The link does not include it.
    #[arg(long, requires = "guest")]
    pub alias: Option<String>,
}

#[derive(Subcommand)]
pub(crate) enum Serve {
    /// List configured targets and peer grants. See 'acl show' for protocol switches.
    List,
    Add {
        target: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, value_name = "PEER")]
        allow: Vec<String>,
    },
    Remove {
        target: String,
    },
}

#[derive(Args)]
pub(crate) struct ForwardArgs {
    #[command(subcommand)]
    pub action: Option<ForwardAction>,
    #[arg(required = true)]
    pub peer: Option<String>,
    #[arg(required = true)]
    pub local_bind: Option<String>,
    #[arg(required = true)]
    pub remote_target: Option<String>,
    #[arg(long, value_enum)]
    pub proto: Option<Protocol>,
    #[arg(long)]
    pub bg: bool,
}

#[derive(Subcommand)]
pub(crate) enum ForwardAction {
    /// List background forwards.
    Ls,
    /// Remove a background forward.
    Rm { id: String },
}

#[derive(Clone, Copy, Default, ValueEnum)]
pub(crate) enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum FileCommand {
    /// Send regular files from this computer.
    Send {
        peer: String,
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Save a received file without overwriting an existing file.
    Recv {
        task_id: String,
        #[arg(short = 'o', value_name = "DIR", default_value = ".")]
        directory: PathBuf,
    },
    Ls,
    Approve {
        task_id: String,
    },
    Reject {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
    /// Discard a retained send task. Use cancel to stop an active transfer.
    Abandon {
        task_id: String,
    },
    /// Resume the original upload or check its save receipt.
    Resume {
        task_id: String,
        /// Reselect the same file after the sender restarts.
        #[arg(long, value_name = "PATH")]
        source: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum Acl {
    /// List local service switches and explicit peer rules.
    Show,
    /// Turn a service on or off, e.g. 'acl service notifications on'.
    Service { name: String, state: Switch },
    /// Allow or deny a member, e.g. 'acl peer phone notifications allow'.
    Peer {
        peer: String,
        service: String,
        rule: Rule,
    },
    /// Show a provider's L1 virtual IP and L3 subnet rules.
    Vnet {
        /// Provider alias or signing-key ID. Defaults to this node.
        #[arg(long, value_name = "PEER")]
        provider: Option<String>,
    },
    /// Set or clear one L1 virtual IP rule.
    VnetSet {
        #[command(flatten)]
        target: VirtualAclTarget,
        /// <allow|deny>:<peer>:<any|tcp|udp|icmp>[:<port|start-end>], e.g. allow:alice:tcp:22
        #[arg(long, required = true, value_name = "SPEC")]
        rule: String,
    },
    /// Set or clear one L3 subnet rule.
    SubnetSet {
        #[command(flatten)]
        target: VirtualAclTarget,
        /// <allow|deny>:<peer>:<route_id>:<cidr|any>:<any|tcp|udp|icmp>[:<port|start-end>]
        #[arg(long, required = true, value_name = "SPEC")]
        rule: String,
    },
}

#[derive(Args)]
pub(crate) struct VirtualAclTarget {
    /// Provider alias or signing-key ID. Defaults to this node.
    #[arg(long, value_name = "PEER")]
    pub provider: Option<String>,
    /// Remove the selector named by --rule; its allow/deny effect is ignored.
    #[arg(long)]
    pub clear: bool,
}

#[derive(Subcommand)]
pub(crate) enum Route {
    /// Show the virtual network, pools, peer addresses, and subnet routes.
    Status,
    /// List logical subnet routes.
    #[command(visible_alias = "list")]
    Ls,
    /// Read one page of conflicts using a revision from route ls or route status.
    Conflicts {
        route_id: String,
        #[arg(long)]
        revision: DigestId,
        /// Block reason as shown in the preflight (for example remote_overlap).
        #[arg(long, value_parser = conflict_reason)]
        reason: miocube_types::virtual_network::SubnetRouteBlockReason,
        #[arg(long)]
        via6: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Advertise a local IPv4 subnet.
    Advertise {
        #[arg(value_name = "CIDR")]
        cidr: Ipv4Cidr,
        #[arg(long)]
        label: Option<String>,
        /// Name a new logical route, without requesting a backup association.
        #[arg(long, conflicts_with = "backup_for", value_name = "ROUTE_ID")]
        site_route_id: Option<String>,
        /// Advertise as a backup for this logical route.
        #[arg(long, alias = "route-id", value_name = "ROUTE_ID")]
        backup_for: Option<String>,
    },
    /// Withdraw a local subnet offer.
    Withdraw(OfferSelection),
    /// Approve a provider's subnet offer.
    Approve {
        #[command(flatten)]
        selection: OfferSelection,
        /// Attach the offer to this logical route.
        #[arg(long, value_name = "ROUTE_ID")]
        route_id: Option<String>,
        #[arg(long)]
        priority: Option<u16>,
    },
    /// Revoke an approval by exact offer ID, including a conflicting approval.
    Revoke {
        #[arg(value_name = "OFFER_ID")]
        offer_id: DigestId,
    },
    /// Accept a route on this node, or stop accepting it.
    Accept {
        #[arg(value_name = "ROUTE_ID")]
        route_id: String,
        #[arg(value_enum)]
        state: Option<Switch>,
        /// Stop accepting the route (equivalent to positional 'off').
        #[arg(long, conflicts_with = "state")]
        off: bool,
        /// Accept the IPv6-mapped form of the IPv4 subnet.
        #[arg(long, conflicts_with = "mode")]
        via6: bool,
        #[arg(long, value_enum, hide = true)]
        mode: Option<RouteMode>,
        /// Legacy preference; rejected with migration guidance.
        #[arg(long, hide = true, value_name = "PEER")]
        provider: Option<String>,
    },
    /// Forget a saved acceptance, even while the route is inactive.
    Unaccept {
        #[arg(value_name = "ROUTE_ID")]
        route_id: String,
    },
}

fn conflict_reason(
    name: &str,
) -> Result<miocube_types::virtual_network::SubnetRouteBlockReason, String> {
    serde_json::from_value(serde_json::Value::String(name.into())).map_err(|err| err.to_string())
}

#[derive(Args)]
pub(crate) struct OfferSelection {
    /// Logical route ID, unambiguous digest, or offer:<digest> for exact selection.
    #[arg(value_name = "OFFER_ID_OR_ROUTE_ID")]
    pub offer: String,
    /// Require this provider alias or signing-key ID for any offer selection.
    #[arg(long, value_name = "PEER")]
    pub provider: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum RouteMode {
    Bare,
    Via6,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Rule {
    Allow,
    Deny,
}

#[derive(Subcommand)]
pub(crate) enum Backup {
    Export {
        out_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
    Import {
        in_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum RecoveryCard {
    Export {
        out_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "paper_plaintext")]
        passphrase_file: Option<PathBuf>,
        /// Export an unencrypted card for paper transcription.
        #[arg(long, requires = "confirm_plaintext_paper")]
        paper_plaintext: bool,
        /// Confirm writing the unencrypted recovery credential.
        #[arg(long, requires = "paper_plaintext")]
        confirm_plaintext_paper: bool,
    },
    /// Confirm you saved the recovery card and unlock the node.
    Ack,
    Verify {
        in_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum Admin {
    Role {
        peer: String,
        role: Role,
    },
    Remove {
        peer: String,
    },
    Custody,
    /// Check, start or reconfirm admission-secret rotation.
    Rotate {
        /// Start a new rotation.
        #[arg(long, conflicts_with = "confirm")]
        trigger: bool,
        /// Reconfirm the existing rotation using the ID from rotation status.
        #[arg(long, value_name = "ROTATION_ID", value_parser = rotation_id)]
        confirm: Option<[u8; 16]>,
    },
    Migrate,
    /// Inspect replacement progress without printing the signed receipt.
    ReplaceStatus,
    /// Save the qualified target's signed receipt to a new file.
    ReplaceReceipt {
        out: PathBuf,
    },
    /// Retire the paused source using the target's signed receipt file.
    ReplaceFinalize {
        receipt: PathBuf,
    },
    /// Cancel a paused export only if the target has never activated.
    ReplaceAbort {
        package_id: DigestId,
        #[arg(long, required = true)]
        target_not_activated: bool,
    },
    /// Pause this source and export its encrypted replacement package.
    ReplaceExport {
        out: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
    /// Import on the target. Check replace-status before retiring the source.
    ReplaceImport {
        r#in: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

fn rotation_id(text: &str) -> Result<[u8; 16], &'static str> {
    if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("rotation ID must be exactly 32 hexadecimal digits");
    }
    u128::from_str_radix(text, 16)
        .map(u128::to_be_bytes)
        .map_err(|_| "invalid rotation ID")
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Role {
    #[value(alias = "admin")]
    Administrator,
    Member,
}

impl From<Role> for MemberRoleDto {
    fn from(role: Role) -> Self {
        match role {
            Role::Administrator => Self::Administrator,
            Role::Member => Self::Member,
        }
    }
}

#[derive(Args)]
pub(crate) struct LinksArgs {
    #[command(subcommand)]
    pub action: Option<LinksAction>,
    pub peer: Option<String>,
    /// Measure throughput to the selected peer.
    #[arg(long, requires = "peer", conflicts_with = "reprobe")]
    pub throughput: bool,
    /// Clear NAT punch backoff and re-probe direct paths to the selected peer.
    #[arg(long, requires = "peer", conflicts_with = "throughput")]
    pub reprobe: bool,
}

#[derive(Subcommand)]
pub(crate) enum LinksAction {
    /// Clear NAT punch backoff and re-probe direct paths to a member peer.
    Reprobe { peer: String },
}

#[derive(Subcommand)]
pub(crate) enum NetworkPolicyCmd {
    /// Show the current network access policy snapshot.
    Show,
    /// Apply a Genesis-signed network access policy from a JSON file (or `-` for stdin).
    Set {
        #[arg(value_name = "JSON_FILE")]
        file: PathBuf,
    },
    /// Reset the network access policy to official defaults (Genesis only).
    Reset,
    /// Probe a custom node URL and optional relay auth token without saving.
    ProbeNode {
        url: String,
        #[arg(long, conflicts_with_all = ["token_file", "token_stdin"])]
        token: Option<String>,
        /// Read the relay auth token from a file (avoids exposing secrets in process argv).
        #[arg(long, value_name = "PATH", conflicts_with = "token_stdin")]
        token_file: Option<PathBuf>,
        /// Read the relay auth token from stdin (avoids exposing secrets in process argv).
        #[arg(long)]
        token_stdin: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum EgressMode {
    PhysicalPreferred,
    StrictSystemTunnel,
}

impl From<EgressMode> for miocube_types::network_policy::LocalEgressMode {
    fn from(mode: EgressMode) -> Self {
        match mode {
            EgressMode::PhysicalPreferred => Self::PhysicalPreferred,
            EgressMode::StrictSystemTunnel => Self::StrictSystemTunnel,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum NetworkPrefsCmd {
    /// Show local-only network preferences.
    Show,
    /// Update local-only network preferences (`--listen-port 0` restores OS random port).
    Set {
        #[arg(long)]
        listen_port: Option<u16>,
        #[arg(long, value_enum)]
        pause_member_relay_on_metered: Option<Switch>,
        #[arg(long, value_enum)]
        egress_mode: Option<EgressMode>,
    },
}

#[derive(Subcommand)]
pub(crate) enum DailySubprefsCmd {
    /// Show daily collaboration sub-preferences.
    Show,
    /// Update daily collaboration sub-preferences.
    Set {
        #[arg(long, value_enum)]
        clipboard_images: Option<Switch>,
        #[arg(long, value_enum)]
        notification_sound: Option<Switch>,
        #[arg(long, value_enum)]
        sync_lock_screen: Option<Switch>,
    },
}
