use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

use miocube_types::{
    NetworkId, NodeId,
    host_ipc::{
        LocalApiAdminResult, LocalApiErrorCode, LocalApiEvent, LocalApiResponse, LocalApiStage,
        MemberPingDto,
    },
};
use serde::Serialize;
use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Exit {
    Ok = 0,
    Failed = 1,
    Usage = 2,
    Unavailable = 3,
    PermissionDenied = 4,
    AmbiguousPeer = 5,
}

impl From<LocalApiErrorCode> for Exit {
    fn from(code: LocalApiErrorCode) -> Self {
        match code {
            LocalApiErrorCode::PermissionDenied => Self::PermissionDenied,
            LocalApiErrorCode::Unconfigured | LocalApiErrorCode::NotRunning => Self::Unavailable,
            LocalApiErrorCode::AmbiguousPeer => Self::AmbiguousPeer,
            LocalApiErrorCode::InvalidArgument | LocalApiErrorCode::ConfirmationRequired => {
                Self::Usage
            }
            _ => Self::Failed,
        }
    }
}

pub(crate) type Result<T> = std::result::Result<T, CliError>;

#[derive(Debug)]
pub(crate) struct CliError {
    pub exit: Exit,
    code: Option<LocalApiErrorCode>,
    message: String,
}

impl CliError {
    pub fn new(exit: Exit, message: impl Into<String>) -> Self {
        Self {
            exit,
            code: None,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(Exit::Failed, message)
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, message)
    }

    pub fn remote(code: LocalApiErrorCode, message: String) -> Self {
        Self {
            exit: code.into(),
            code: Some(code),
            message,
        }
    }

    pub fn io(error: io::Error, context: impl std::fmt::Display) -> Self {
        let exit = if error.kind() == io::ErrorKind::PermissionDenied {
            Exit::PermissionDenied
        } else {
            Exit::Failed
        };
        Self::new(exit, format!("{context}: {error}"))
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.message)
    }
}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        Self::io(error, "I/O")
    }
}

pub(crate) struct Output<'a> {
    json: bool,
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

impl<'a> Output<'a> {
    pub fn new(json: bool, stdout: &'a mut dyn Write, stderr: &'a mut dyn Write) -> Self {
        Self {
            json,
            stdout,
            stderr,
        }
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    pub fn error(&mut self, error: &CliError) {
        if self.json {
            let code = error
                .code
                .map_or_else(|| json!(error.exit), |code| json!(code));
            let _ = write_json_line(
                self.stderr,
                &json!({"status": "error", "code": code, "message": error.message}),
            );
        } else {
            let _ = writeln!(self.stderr, "miocube: {}", error.message);
        }
    }

    pub fn success(&mut self, value: &impl Serialize, human: impl std::fmt::Display) -> Result<()> {
        if self.json {
            write_json_line(self.stdout, value)?;
        } else {
            writeln!(self.stdout, "{human}")?;
            self.stdout.flush()?;
        }
        Ok(())
    }

    pub fn response(&mut self, response: &LocalApiResponse, live_ping: bool) -> Result<Exit> {
        if let LocalApiResponse::Error { code, message } = response {
            return Err(CliError::remote(*code, message.clone()));
        }
        if matches!(
            response,
            LocalApiResponse::Backup { .. }
                | LocalApiResponse::RecoveryCard { .. }
                | LocalApiResponse::AdminAction {
                    result: LocalApiAdminResult::ReplacementExport { .. }
                }
        ) {
            return Err(CliError::failed("unexpected credential payload"));
        }
        if self.json {
            // Serialize from the typed response, without copying secrets into a Value.
            write_json_line(self.stdout, response)?;
        } else {
            render_response(self.stdout, response, live_ping)?;
            self.stdout.flush()?;
        }
        Ok(match response {
            LocalApiResponse::Status { snapshot }
                if snapshot.stage == LocalApiStage::Unconfigured =>
            {
                Exit::Unavailable
            }
            LocalApiResponse::PeerPing { replies, .. }
                if !replies.iter().any(|reply| reply.response_time_us.is_some()) =>
            {
                Exit::Failed
            }
            _ => Exit::Ok,
        })
    }

    pub fn event(&mut self, event: &LocalApiEvent) -> Result<()> {
        if self.json {
            write_json_line(self.stderr, event)?;
        } else {
            match event {
                LocalApiEvent::PingReply { peer, reply, .. } => {
                    ping_line(self.stderr, peer, reply)?
                }
                LocalApiEvent::ThroughputSample { peer, sample, .. } => {
                    writeln!(
                        self.stderr,
                        "{peer}  {:?}  {:.2} Mbit/s ({:.2} average)",
                        sample.mode, sample.mbps, sample.avg_mbps
                    )?;
                }
                LocalApiEvent::ThroughputFinished { peer, result, .. } => {
                    writeln!(
                        self.stderr,
                        "{peer}  {:?}  {:.2} Mbit/s over {:.2}s ({:?})",
                        result.mode,
                        result.mbps,
                        result.elapsed_ms as f64 / 1000.0,
                        result.stop_reason
                    )?;
                    if let Some(detail) = &result.detail {
                        writeln!(self.stderr, "  {detail}")?;
                    } else if let Some(failure) = result.failure {
                        writeln!(self.stderr, "  {}", label(failure))?;
                    }
                }
                LocalApiEvent::Progress {
                    completed,
                    total,
                    message,
                    ..
                } => match total {
                    Some(total) => writeln!(self.stderr, "{message}: {completed}/{total}")?,
                    None => writeln!(self.stderr, "{message}: {completed}")?,
                },
                LocalApiEvent::StreamOpened { .. } | LocalApiEvent::StreamClosed { .. } => {}
            }
            self.stderr.flush()?;
        }
        Ok(())
    }

    pub fn notice(&mut self, message: &str) -> Result<()> {
        if self.json {
            write_json_line(self.stderr, &json!({"event": "notice", "message": message}))?;
        } else {
            writeln!(self.stderr, "{message}")?;
            self.stderr.flush()?;
        }
        Ok(())
    }

    pub fn terminal_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if self.json {
            write_json_line(self.stdout, &json!({"event": "output", "bytes": bytes}))?;
        } else {
            self.stdout.write_all(bytes)?;
            self.stdout.flush()?;
        }
        Ok(())
    }
}

pub(crate) enum TerminalWrite {
    Bytes(Vec<u8>),
    Event(LocalApiEvent),
    Closed,
}

pub(crate) struct TerminalOutput(Arc<AtomicBool>);

impl TerminalOutput {
    pub fn start(
        json: bool,
    ) -> io::Result<(
        Self,
        mpsc::Sender<TerminalWrite>,
        oneshot::Receiver<Result<()>>,
    )> {
        let (sender, mut receiver) = mpsc::channel(8);
        let (done, completion) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped = cancelled.clone();
        // A stdio system call can block indefinitely. This worker is outside
        // Tokio's blocking pool and is never joined on cancellation. Dropping
        // the guard discards queued writes; process exit ends an in-flight call.
        std::thread::Builder::new()
            .name("miocube-terminal-output".into())
            .spawn(move || {
                #[cfg(unix)]
                let mut stdout = io::stdout();
                #[cfg(windows)]
                let mut stdout = windows_console_stdout(io::stdout());
                let mut stderr = io::stderr();
                let result = (|| {
                    let mut out = Output::new(json, &mut stdout, &mut stderr);
                    while let Some(message) = receiver.blocking_recv() {
                        if stopped.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        match message {
                            TerminalWrite::Bytes(bytes) => out.terminal_bytes(&bytes)?,
                            TerminalWrite::Event(event) => out.event(&event)?,
                            TerminalWrite::Closed if json => {
                                out.success(&json!({"event": "closed"}), "")?;
                            }
                            TerminalWrite::Closed => {}
                        }
                    }
                    #[cfg(windows)]
                    if !stopped.load(Ordering::Acquire) {
                        stdout.finish()?;
                    }
                    Ok(())
                })();
                let _ = done.send(result);
            })?;
        Ok((Self(cancelled), sender, completion))
    }
}

impl Drop for TerminalOutput {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

// Stderr may be redirected to the same full pipe. Report an SSH error after
// restoring the terminal, without making process exit depend on that pipe.
pub(crate) fn report_terminal_error(json: bool, error: CliError) {
    let (done, written) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("miocube-terminal-error".into())
        .spawn(move || {
            Output::new(json, &mut io::sink(), &mut io::stderr()).error(&error);
            let _ = done.send(());
        })
        .is_ok()
    {
        let _ = written.recv_timeout(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn windows_console_stdout(stdout: io::Stdout) -> ConsoleUtf8<io::Stdout> {
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE};

    let mut mode = 0;
    // SAFETY: the standard handle is borrowed; GetConsoleMode tests whether it
    // represents a real console, not a redirected byte stream.
    let console = unsafe { GetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), &mut mode) != 0 };
    ConsoleUtf8 {
        out: stdout,
        console,
        trailing: Vec::new(),
    }
}

#[cfg(any(windows, test))]
struct ConsoleUtf8<W> {
    out: W,
    console: bool,
    trailing: Vec<u8>,
}

#[cfg(any(windows, test))]
impl<W: Write> ConsoleUtf8<W> {
    fn finish(&mut self) -> io::Result<()> {
        if !self.trailing.is_empty() {
            self.out.write_all("�".as_bytes())?;
            self.trailing.clear();
        }
        self.out.flush()
    }

    fn write_utf8(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(_) => return self.out.write_all(bytes),
                Err(error) => {
                    let (valid, rest) = bytes.split_at(error.valid_up_to());
                    self.out.write_all(valid)?;
                    if let Some(invalid) = error.error_len() {
                        self.out.write_all("�".as_bytes())?;
                        bytes = &rest[invalid..];
                    } else {
                        self.trailing.extend_from_slice(rest);
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
impl<W: Write> Write for ConsoleUtf8<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.console {
            return self.out.write(bytes);
        }
        if self.trailing.is_empty() {
            self.write_utf8(bytes)?;
        } else {
            let mut joined = std::mem::take(&mut self.trailing);
            joined.extend_from_slice(bytes);
            self.write_utf8(&joined)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

#[cfg(test)]
#[test]
fn console_decodes_utf8_across_flushes_and_redirection_preserves_bytes() {
    let original = "A你好🙂Z".as_bytes();
    for split in 0..=original.len() {
        let mut writer = ConsoleUtf8 {
            out: Vec::new(),
            console: true,
            trailing: Vec::new(),
        };
        writer.write_all(&original[..split]).unwrap();
        writer.flush().unwrap();
        writer.write_all(&original[split..]).unwrap();
        writer.write_all(&[0xff, 0xf0]).unwrap();
        writer.finish().unwrap();
        assert_eq!(writer.out, [original, "��".as_bytes()].concat());
    }
    let mut writer = ConsoleUtf8 {
        out: Vec::new(),
        console: false,
        trailing: Vec::new(),
    };
    writer.write_all(&[0xff, 0xf0]).unwrap();
    writer.finish().unwrap();
    assert_eq!(writer.out, [0xff, 0xf0]);
}

fn write_json_line(out: &mut dyn Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)?;
    out.flush()
}

fn label(value: impl Serialize) -> String {
    match serde_json::to_value(value).expect("wire label serializes") {
        serde_json::Value::String(value) => value,
        other => other.to_string(),
    }
}

fn opt(value: Option<impl std::fmt::Display>) -> String {
    value.map_or_else(|| "-".into(), |value| value.to_string())
}

fn network(id: &NetworkId) -> String {
    format!("{}/{}", id.root, id.genesis)
}

fn ping_line(out: &mut dyn Write, peer: &NodeId, reply: &MemberPingDto) -> io::Result<()> {
    let seq = reply.request_id;
    match (&reply.failure, reply.response_time_us) {
        (Some(failure), _) => writeln!(
            out,
            "{peer}  seq={seq}  {:?}: {}",
            failure.stage, failure.reason
        ),
        (_, Some(us)) => writeln!(out, "{peer}  seq={seq}  RTT {:.3} ms", us as f64 / 1000.0),
        _ => writeln!(out, "{peer}  seq={seq}  no reply"),
    }
}

fn table<const N: usize>(
    out: &mut dyn Write,
    headings: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
    empty: &str,
) -> io::Result<()> {
    let rows: Vec<_> = rows.into_iter().collect();
    if rows.is_empty() {
        return writeln!(out, "{empty}");
    }
    let mut widths = headings.map(|heading| heading.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in
        std::iter::once(headings).chain(rows.iter().map(|row| row.each_ref().map(String::as_str)))
    {
        for (index, (cell, width)) in row.into_iter().zip(widths).enumerate() {
            if index + 1 == N {
                writeln!(out, "{cell}")?;
            } else {
                write!(out, "{cell:<width$}  ")?;
            }
        }
    }
    Ok(())
}

fn render_response(
    out: &mut dyn Write,
    response: &LocalApiResponse,
    live_ping: bool,
) -> io::Result<()> {
    match response {
        LocalApiResponse::Ok => writeln!(out, "OK"),
        LocalApiResponse::Pong { seq } => writeln!(out, "Pong {seq}"),
        LocalApiResponse::Status { snapshot } => {
            writeln!(out, "State:     {}", label(snapshot.stage))?;
            writeln!(out, "Node:      {}", opt(snapshot.node_id.as_ref()))?;
            writeln!(
                out,
                "Network:   {}",
                opt(snapshot.network_id.as_ref().map(network))
            )?;
            writeln!(out, "Alias:     {}", opt(snapshot.alias.as_deref()))?;
            writeln!(out, "Host:      {}", label(snapshot.host_mode))?;
            writeln!(out, "Access:    {}", label(snapshot.access_tier))?;
            writeln!(out, "Operator:  {}", opt(snapshot.operator.as_deref()))?;
            writeln!(out, "Services:  {}", snapshot.active_services.join(", "))?;
            if !snapshot.pending_actions.is_empty() {
                let pending = snapshot
                    .pending_actions
                    .iter()
                    .map(label)
                    .collect::<Vec<_>>();
                writeln!(out, "Pending:   {}", pending.join(", "))?;
            }
            Ok(())
        }
        LocalApiResponse::Peers { peers } => table(
            out,
            ["ALIAS", "NODE", "ROLE", "STATE", "SERVICES"],
            peers.iter().map(|peer| {
                [
                    opt(peer.alias.as_deref()),
                    peer.node_id.to_string(),
                    label(peer.role),
                    if peer.online { "online" } else { "offline" }.into(),
                    peer.active_services.join(", "),
                ]
            }),
            "No peers.",
        ),
        LocalApiResponse::PeerPing { peer, replies } => {
            if !live_ping {
                for reply in replies {
                    ping_line(out, peer, reply)?;
                }
            }
            let received = replies
                .iter()
                .filter(|reply| reply.response_time_us.is_some())
                .count();
            writeln!(out, "{received}/{} replies from {peer}", replies.len())
        }
        LocalApiResponse::Netcheck { report } => {
            let flag = |value: Option<bool>| {
                value.map_or("unknown", |value| if value { "yes" } else { "no" })
            };
            writeln!(out, "Summary:         {}", label(report.summary_code))?;
            writeln!(out, "UDP available:   {}", flag(Some(report.udp_available)))?;
            writeln!(out, "Local IPv4:      {}", flag(report.local_ipv4))?;
            writeln!(out, "Local IPv6:      {}", flag(report.local_ipv6))?;
            writeln!(
                out,
                "Observed IPv4:   {}",
                opt(report.ipv4.as_ref().map(|ip| ip.address))
            )?;
            writeln!(
                out,
                "Observed IPv6:   {}",
                opt(report.ipv6.as_ref().map(|ip| ip.address))
            )?;
            writeln!(
                out,
                "Variable NAT:    {}",
                flag(report.mapping_varies_by_dest_ip)
            )?;
            writeln!(out, "Hairpinning:     {}", flag(report.hairpinning))?;
            writeln!(
                out,
                "Port mapping:    UPnP {} / NAT-PMP {} / PCP {}",
                flag(report.upnp),
                flag(report.nat_pmp),
                flag(report.pcp)
            )?;
            writeln!(
                out,
                "Captive portal:  {}",
                flag(report.captive_portal_suspected)
            )?;
            writeln!(
                out,
                "Preferred relay: {}",
                opt(report.preferred_relay.as_deref())
            )?;
            table(
                out,
                ["RELAY", "REACHABLE", "RTT (ms)"],
                report.relays.iter().map(|relay| {
                    [
                        relay.name.clone(),
                        flag(Some(relay.reachable)).into(),
                        opt(relay.rtt_ms),
                    ]
                }),
                "No relay measurements.",
            )
        }
        LocalApiResponse::Links { links } => {
            writeln!(
                out,
                "Network: {}  |  Member relay: {}",
                network(&links.network),
                if links.member_data_relay_available {
                    "available"
                } else if links.member_data_relay_enabled {
                    "unavailable"
                } else {
                    "disabled"
                }
            )?;
            let mut rows = Vec::new();
            for peer in &links.peers {
                let name = peer
                    .display_name
                    .clone()
                    .unwrap_or_else(|| peer.peer.to_string());
                match &peer.session {
                    Some(session) if !session.paths.is_empty() => {
                        for path in &session.paths {
                            rows.push([
                                name.clone(),
                                format!("{} {}", label(path.kind), path.id),
                                if path.selected { "yes" } else { "no" }.into(),
                                path.rtt_us.map_or_else(
                                    || "-".into(),
                                    |us| format!("{:.3}", us as f64 / 1000.0),
                                ),
                                opt(path.lost_packets),
                                opt(path.relay_via.as_ref()),
                            ]);
                        }
                    }
                    _ => rows.push([
                        name,
                        "no active path".into(),
                        "-".into(),
                        "-".into(),
                        "-".into(),
                        "-".into(),
                    ]),
                }
            }
            table(
                out,
                ["PEER", "PATH", "ACTIVE", "RTT (ms)", "LOST", "RELAY VIA"],
                rows,
                "No peer links.",
            )
        }
        LocalApiResponse::PairingStarted { pairing_text } => writeln!(out, "{}", &**pairing_text),
        LocalApiResponse::Invitation { invitation_text } => writeln!(out, "{}", &**invitation_text),
        LocalApiResponse::GuestInvitation {
            invitation_text,
            guest_id,
            expires_at_unix_ms,
        } => {
            writeln!(
                out,
                "Guest {guest_id} expires at Unix time {expires_at_unix_ms} ms"
            )?;
            writeln!(out, "{}", &**invitation_text)
        }
        LocalApiResponse::Requests { requests } => table(
            out,
            ["REQUEST", "ALIAS", "APPLICANT"],
            requests.iter().map(|request| {
                [
                    request.id.clone(),
                    opt(request.name.as_deref()),
                    request.applicant.clone(),
                ]
            }),
            "No pending join requests.",
        ),
        LocalApiResponse::Acl { services } => table(
            out,
            ["SERVICE", "STATE", "PEER RULES"],
            services.iter().map(|service| {
                [
                    service.service.clone(),
                    if service.enabled { "on" } else { "off" }.into(),
                    service
                        .peer_rules
                        .iter()
                        .map(|(peer, allow)| {
                            format!("{peer}:{}", if *allow { "allow" } else { "deny" })
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                ]
            }),
            "No service rules.",
        ),
        LocalApiResponse::Serve { entries } => table(
            out,
            ["TARGET", "LABEL", "ALLOWED PEERS"],
            entries.iter().map(|entry| {
                [
                    entry.target.clone(),
                    opt(entry.label.as_deref()),
                    entry
                        .allowed_peers
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                ]
            }),
            "No Serve targets configured.",
        ),
        LocalApiResponse::Forwards { entries } => table(
            out,
            ["ID", "PROTO", "LOCAL", "PEER", "REMOTE"],
            entries.iter().map(|entry| {
                [
                    entry.id.clone(),
                    entry.protocol.clone(),
                    entry.bind_addr.clone(),
                    entry.peer.to_string(),
                    entry.target.clone(),
                ]
            }),
            "No background forwards.",
        ),
        LocalApiResponse::ForwardAdded { entry } => writeln!(
            out,
            "{}: {} {} -> {} {}",
            entry.id, entry.protocol, entry.bind_addr, entry.peer, entry.target
        ),
        LocalApiResponse::Files { tasks } => table(
            out,
            ["TASK", "DIRECTION", "PEER", "NAME", "BYTES", "STATE"],
            tasks.iter().map(|task| {
                [
                    task.id.clone(),
                    task.direction.clone(),
                    task.peer.clone(),
                    task.name.clone(),
                    format!("{}/{}", task.bytes, task.size),
                    label(task.state),
                ]
            }),
            "No file tasks.",
        ),
        LocalApiResponse::RecoveryCardVerified { network_id } => {
            writeln!(out, "Verified recovery card for {}", network(network_id))
        }
        LocalApiResponse::AdminAction { result } => match result {
            LocalApiAdminResult::CustodyStatus {
                holder,
                holds_genesis,
            } => {
                writeln!(
                    out,
                    "Custodian: {}\nThis node holds genesis: {holds_genesis}",
                    opt(holder.as_ref())
                )
            }
            LocalApiAdminResult::RotationStatus {
                stage,
                pending_peers,
            } => {
                writeln!(
                    out,
                    "Rotation: {}\nPeers pending: {}",
                    opt(stage.as_deref()),
                    pending_peers.len()
                )
            }
            LocalApiAdminResult::MigrationStatus { stage, destination } => {
                writeln!(
                    out,
                    "Migration: {}\nDestination: {}",
                    opt(stage.as_deref()),
                    opt(destination.as_ref().map(network))
                )
            }
            LocalApiAdminResult::ReplacementExport { .. } => {
                Err(io::Error::other("unexpected replacement payload"))
            }
        },
        LocalApiResponse::RedactedLog { text } => out.write_all(text.as_bytes()),
        LocalApiResponse::StreamOpened { stream_id, .. } => {
            writeln!(out, "Opened stream {stream_id}")
        }
        LocalApiResponse::Backup { .. }
        | LocalApiResponse::RecoveryCard { .. }
        | LocalApiResponse::Error { .. } => Err(io::Error::other("unexpected LocalAPI response")),
    }
}
