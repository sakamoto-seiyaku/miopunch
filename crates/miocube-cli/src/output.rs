use std::{
    borrow::Cow,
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
        LocalApiAdminResult, LocalApiErrorCode, LocalApiEvent, LocalApiForwardEntryDto,
        LocalApiGuestOutcome, LocalApiResponse, LocalApiRotationConfirmation, LocalApiStage,
        LocalApiUploadOutcome, MemberPingDto, RelayProbeOutcome, ThroughputProvenance,
    },
    virtual_network::{
        OverlayProbeState, SubnetAcceptMode, SubnetApprovalAction, SubnetOfferApproval,
        SubnetRouteBlockReason, SubnetRoutePreflightDto, SubnetRouteViewDto,
        VirtualNetworkAclSnapshotDto, VirtualNetworkSelectorDto, VirtualNetworkStatusDto,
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

#[derive(Serialize)]
pub(crate) struct UploadReport<'a> {
    pub path: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(flatten)]
    pub result: UploadResult,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum UploadResult {
    NotAttempted,
    Failed {
        code: String,
        detail: String,
    },
    #[serde(untagged)]
    Transfer(LocalApiUploadOutcome),
}

impl UploadReport<'_> {
    pub fn open_error(&mut self, error: &CliError) {
        // An explicit rejection means the host did not accept the stream.
        // A transport failure while awaiting the response does not.
        if let Some(code) = error.code {
            self.result = UploadResult::Failed {
                code: label(code),
                detail: error.message.clone(),
            };
        }
    }

    pub fn fail(&mut self, error: CliError) -> Exit {
        match &mut self.result {
            UploadResult::NotAttempted => {
                self.result = UploadResult::Failed {
                    code: label(error.exit),
                    detail: error.message,
                };
            }
            UploadResult::Transfer(LocalApiUploadOutcome::Unconfirmed { detail }) => {
                *detail = format!("{error}. Check file ls before sending again.");
            }
            _ => {}
        }
        error.exit
    }

    pub fn completed(&self) -> bool {
        matches!(
            self.result,
            UploadResult::Transfer(LocalApiUploadOutcome::Completed { .. })
        )
    }
}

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

impl From<miocube_native::local_api::LocalApiError> for CliError {
    fn from(error: miocube_native::local_api::LocalApiError) -> Self {
        Self::remote(error.code(), error.to_string())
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

    pub fn verified_recovery_card(&mut self, network_id: NetworkId) -> Result<()> {
        self.success(
            &json!({"status": "recovery_card_verified", "network_id": network_id}),
            format_args!("Verified recovery card for {}", network(&network_id)),
        )
    }

    pub fn uploads(&mut self, outcomes: &[UploadReport<'_>], exit: Exit) -> Result<i32> {
        use LocalApiUploadOutcome as Outcome;
        use UploadResult::Transfer;

        if self.json {
            write_json_line(
                self.stdout,
                &json!({"status": "file_send", "outcomes": outcomes}),
            )?;
        } else {
            for item in outcomes {
                write!(self.stdout, "{}", terminal_text(&item.path))?;
                if let Some(id) = &item.task_id {
                    write!(self.stdout, " [task {}]", terminal_text(id))?;
                }
                match &item.result {
                    UploadResult::NotAttempted => writeln!(self.stdout, ": not_attempted")?,
                    UploadResult::Failed { code, detail } => {
                        writeln!(self.stdout, ": failed ({code}): {}", terminal_text(detail))?
                    }
                    Transfer(Outcome::Completed { receipt }) => writeln!(
                        self.stdout,
                        ": completed; saved as {} ({} bytes, SHA-256 {})",
                        terminal_text(&receipt.saved_name),
                        receipt.size,
                        receipt.sha256
                    )?,
                    Transfer(Outcome::Paused { detail }) => {
                        writeln!(self.stdout, ": paused: {}", terminal_text(detail))?
                    }
                    Transfer(Outcome::Unconfirmed { detail }) => {
                        writeln!(self.stdout, ": unconfirmed: {}", terminal_text(detail))?
                    }
                    Transfer(Outcome::Cancelled { detail }) => {
                        writeln!(self.stdout, ": cancelled: {}", terminal_text(detail))?
                    }
                    Transfer(Outcome::NotSent { code, detail }) => writeln!(
                        self.stdout,
                        ": not_sent ({}): {}",
                        label(code),
                        terminal_text(detail)
                    )?,
                    Transfer(Outcome::Failed { code, detail }) => writeln!(
                        self.stdout,
                        ": failed ({}): {}",
                        label(code),
                        terminal_text(detail)
                    )?,
                }
            }
            self.stdout.flush()?;
        }
        Ok(exit as i32)
    }

    pub fn response(&mut self, response: &LocalApiResponse, live_ping: bool) -> Result<Exit> {
        if let LocalApiResponse::Error { code, message } = response {
            return Err(CliError::remote(*code, message.clone()));
        }
        if matches!(
            response,
            LocalApiResponse::ArchiveReady { .. } | LocalApiResponse::RecoveryCard { .. }
        ) {
            return Err(CliError::failed("unexpected credential payload"));
        }
        if let LocalApiResponse::AdminAction {
            result: LocalApiAdminResult::ReplacementStatus { replacement },
        } = response
        {
            use miocube_types::host_ipc::LocalApiReplacementStatus as Status;
            // TargetReady contains a credential. Never serialize it to stdout.
            let (stage, package) = match replacement {
                Status::None => ("none", None),
                Status::SourcePaused { package_id } => ("source_paused", Some(package_id)),
                Status::TargetQualifying { package_id } => ("target_qualifying", Some(package_id)),
                Status::TargetReady { package_id, .. } => ("target_ready", Some(package_id)),
                Status::SourceRetired { package_id } => ("source_retired", Some(package_id)),
            };
            self.success(
                &json!({"status":"replacement_status", "stage":stage, "package_id":package}),
                format_args!("Replacement: {stage}\nPackage: {}", opt(package)),
            )?;
            return Ok(Exit::Ok);
        }
        if let LocalApiResponse::SubnetRoutes { routes } = response {
            self.subnet_routes(routes)?;
            return Ok(Exit::Ok);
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
            LocalApiResponse::GuestInvitations { outcomes }
                if outcomes
                    .iter()
                    .any(|item| matches!(item, LocalApiGuestOutcome::Rejected { .. })) =>
            {
                Exit::Failed
            }
            _ => Exit::Ok,
        })
    }

    pub fn subnet_routes(&mut self, routes: &[SubnetRouteViewDto]) -> Result<()> {
        if self.json {
            #[derive(Serialize)]
            struct Routes<'a> {
                status: &'static str,
                routes: &'a [SubnetRouteViewDto],
            }
            write_json_line(
                self.stdout,
                &Routes {
                    status: "subnet_routes",
                    routes,
                },
            )?;
        } else {
            render_subnet_routes(self.stdout, routes)?;
            self.stdout.flush()?;
        }
        Ok(())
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
                    write!(self.stderr, "{peer}  {:?}  ", result.mode)?;
                    if result.provenance != ThroughputProvenance::NoSample {
                        write!(
                            self.stderr,
                            "{:.2} Mbit/s ({} bytes over {:.2}s)  ",
                            result.mbps,
                            result.bytes,
                            result.elapsed_ms as f64 / 1000.0,
                        )?;
                    }
                    writeln!(
                        self.stderr,
                        "source={} stop={}",
                        label(result.provenance),
                        label(result.stop_reason),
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
                LocalApiEvent::StreamOpened { .. }
                | LocalApiEvent::FileUploadStarted { .. }
                | LocalApiEvent::FileUploadOutcome { .. }
                | LocalApiEvent::StreamClosed { .. } => {}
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

    pub fn forward_notice(&mut self, entry: &LocalApiForwardEntryDto) -> Result<()> {
        let message = format!(
            "Forwarding {} {} to {} {}. Press Ctrl+C to stop.",
            entry.protocol, entry.bind_addr, entry.peer, entry.target
        );
        if self.json {
            write_json_line(
                self.stderr,
                &json!({"event": "notice", "message": message, "entry": entry}),
            )?;
            Ok(())
        } else {
            self.notice(&message)
        }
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
    Bytes(crate::transport::StreamData),
    Event(LocalApiEvent),
    Workspace(String),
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
                            TerminalWrite::Bytes(bytes) => out.terminal_bytes(bytes.payload())?,
                            TerminalWrite::Event(event) => out.event(&event)?,
                            TerminalWrite::Workspace(name) if json => write_json_line(
                                out.stderr,
                                &json!({"event": "workspace", "workspace": name}),
                            )?,
                            TerminalWrite::Workspace(name) => {
                                out.notice(&format!(
                                    "Workspace: {name} (reattach with --workspace {name})"
                                ))?;
                            }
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

fn terminal_text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    Cow::Owned(escaped)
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
    table_with_details(out, headings, rows, empty, |_, _| Ok(()))
}

fn table_with_details<const N: usize>(
    out: &mut dyn Write,
    headings: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
    empty: &str,
    details: impl Fn(&mut dyn Write, usize) -> io::Result<()>,
) -> io::Result<()> {
    let rows: Vec<_> = rows
        .into_iter()
        .map(|row| {
            row.map(|cell| match terminal_text(&cell) {
                Cow::Borrowed(_) => cell,
                Cow::Owned(escaped) => escaped,
            })
        })
        .collect();
    if rows.is_empty() {
        return writeln!(out, "{empty}");
    }
    let mut widths = headings.map(|heading| heading.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for (number, row) in std::iter::once(headings)
        .chain(rows.iter().map(|row| row.each_ref().map(String::as_str)))
        .enumerate()
    {
        for (index, (cell, width)) in row.into_iter().zip(widths).enumerate() {
            if index + 1 == N {
                writeln!(out, "{cell}")?;
            } else {
                write!(out, "{cell:<width$}  ")?;
            }
        }
        if number != 0 {
            details(out, number - 1)?;
        }
    }
    Ok(())
}

fn route_state(route: &SubnetRouteViewDto) -> &'static str {
    use SubnetRouteBlockReason as Blocked;

    if route.installed {
        "active"
    } else if !route.offers.is_empty()
        && route
            .offers
            .iter()
            .all(|offer| offer.approval == SubnetOfferApproval::Withdrawn)
    {
        "withdrawn"
    } else {
        match route.blocked_reason {
            Some(Blocked::LocalOverlap) => "blocked(local-overlap)",
            Some(Blocked::RemoteOverlap) => "blocked(remote-overlap)",
            Some(Blocked::SiteIdCollision) => "blocked(site-id-collision)",
            Some(Blocked::Via6PrefixUnavailable) => "blocked(via6-prefix-unavailable)",
            Some(Blocked::PoolOverlap) => "blocked(pool-overlap)",
            Some(Blocked::PhysicalPrecedenceUnavailable) => {
                "blocked(physical-precedence-unavailable)"
            }
            Some(Blocked::UnsupportedPlatform) => "blocked(unsupported-platform)",
            Some(Blocked::ApprovalConflict) => "blocked(approval-conflict)",
            Some(Blocked::NotApproved) => "pending-approval",
            _ if !route.local_accepted => "not-accepted",
            Some(Blocked::Disabled) => "blocked(disabled)",
            None => "inactive",
        }
    }
}

fn long_conflicts(blocker: &miocube_types::virtual_network::SubnetRouteBlockerDto) -> bool {
    blocker.conflicts.len() > 4 || blocker.conflicts.iter().map(String::len).sum::<usize>() > 80
}

fn preflight_summary(candidate: &SubnetRoutePreflightDto) -> String {
    if candidate.is_available() {
        return "available".into();
    }
    candidate
        .blockers()
        .iter()
        .map(|blocker| {
            let reason = label(blocker.reason);
            if let Some(detail) = &blocker.detail {
                format!("{reason} ({} conflicts)", detail.count)
            } else if long_conflicts(blocker) {
                format!("{reason} ({} conflicts)", blocker.conflicts.len())
            } else if blocker.conflicts.is_empty() {
                reason
            } else {
                format!("{reason} ({})", blocker.conflicts.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn route_details(out: &mut dyn Write, route: &SubnetRouteViewDto) -> io::Result<()> {
    if route.accept_mode.is_some() && !route.local_accepted {
        writeln!(
            out,
            "  Saved preference does not currently apply. Cancel: route unaccept {}",
            terminal_text(&route.route_id)
        )?;
    }
    for (flag, view) in [
        ("", &route.bare_ipv4_preflight),
        (" --via6", &route.via6_preflight),
    ] {
        for blocker in view.blockers() {
            let reason = label(blocker.reason);
            if let Some(detail) = &blocker.detail {
                writeln!(
                    out,
                    "  route conflicts {} --reason {reason}{flag} --revision {}",
                    terminal_text(&route.route_id),
                    detail.revision
                )?;
            } else if long_conflicts(blocker) {
                let mode = if flag.is_empty() { "bare" } else { "via6" };
                writeln!(
                    out,
                    "  {mode} {reason}: {}",
                    terminal_text(&blocker.conflicts.join(", "))
                )?;
            }
        }
    }
    Ok(())
}

fn render_subnet_routes(out: &mut dyn Write, routes: &[SubnetRouteViewDto]) -> io::Result<()> {
    table_with_details(
        out,
        [
            "ROUTE ID",
            "CIDR",
            "STATUS",
            "SAVED MODE",
            "MATCHED",
            "BARE PREFLIGHT",
            "4VIA6 PREFLIGHT",
            "4VIA6 PREFIX",
            "PRIMARY PROVIDER",
            "ACTIVE PROVIDER",
            "OFFERS",
            "LABEL",
        ],
        routes.iter().map(|route| {
            let mode = match route.accept_mode {
                Some(SubnetAcceptMode::BareIpv4) => "bare",
                Some(SubnetAcceptMode::Via6) => "via6",
                None => "-",
            };
            [
                route.route_id.clone(),
                route.prefix.clone(),
                route_state(route).into(),
                mode.into(),
                route.local_accepted.to_string(),
                preflight_summary(&route.bare_ipv4_preflight),
                preflight_summary(&route.via6_preflight),
                opt((!route.via6_prefix.is_empty()).then_some(route.via6_prefix.as_str())),
                opt(route.primary_provider),
                opt(route.active_provider),
                route.offers.len().to_string(),
                opt(route.label.as_deref()),
            ]
        }),
        "No subnet routes.",
        |out, index| route_details(out, &routes[index]),
    )
}

fn render_virtual_network_status(
    out: &mut dyn Write,
    status: &VirtualNetworkStatusDto,
) -> io::Result<()> {
    writeln!(out, "Virtual Network:")?;
    writeln!(
        out,
        "  Enabled: {}  Running: {}  Supported: {}",
        status.enabled, status.running, status.supported,
    )?;
    if let Some(reason) = &status.unsupported_reason {
        writeln!(out, "  Reason: {}", terminal_text(reason))?;
    }
    writeln!(
        out,
        "  TUN: {}  MTU: {}",
        opt(status.interface_name.as_deref()),
        status.mtu
    )?;
    writeln!(
        out,
        "  Local VIPs: IPv4 {}  IPv6 {}{}",
        opt(status.local_ipv4.as_deref()),
        opt(status.local_ipv6.as_deref()),
        if status.local_conflict_unresolved {
            " (unresolved conflict)"
        } else {
            ""
        },
    )?;
    writeln!(
        out,
        "  Pools: {}  {} ({})",
        status.pool.ipv4_cidr,
        status.pool.ipv6_ula_cidr,
        if status.pool.is_custom {
            "custom"
        } else {
            "default"
        },
    )?;
    match &status.overlay_probe_state {
        OverlayProbeState::Checked => writeln!(out, "  Overlay probe: checked")?,
        OverlayProbeState::Unavailable { reason } => writeln!(
            out,
            "  Overlay probe: unavailable ({})",
            terminal_text(reason)
        )?,
    }
    for warning in &status.pool_overlay_warnings {
        writeln!(out, "  Pool warning: {}", terminal_text(warning))?;
    }
    writeln!(
        out,
        "  Guarantees physical route precedence: {}",
        if status.guarantees_physical_precedence {
            "yes"
        } else {
            "no"
        },
    )?;
    if !status.local_physical_subnets.is_empty() {
        writeln!(
            out,
            "  Local subnets: {}",
            status.local_physical_subnets.join(", ")
        )?;
    }
    writeln!(
        out,
        "  Flows: {} conntrack, {} SNAT  |  Edit pools: {}  Manage routes: {}",
        status.active_conntrack_flows,
        status.active_snat_flows,
        status.can_edit_pool,
        status.can_manage_routes,
    )?;
    writeln!(out, "\nPeer virtual IPs:")?;
    table(
        out,
        ["ALIAS", "PEER", "IPV4", "IPV6", "STATE", "CONFLICT"],
        status.peers.iter().map(|peer| {
            [
                peer.alias.clone(),
                peer.peer.to_string(),
                opt(peer.ipv4.as_deref()),
                opt(peer.ipv6.as_deref()),
                if peer.online { "online" } else { "offline" }.into(),
                if peer.conflict_unresolved {
                    "unresolved"
                } else {
                    "-"
                }
                .into(),
            ]
        }),
        "No peer virtual IPs.",
    )?;
    writeln!(out, "\nSubnet routes:")?;
    render_subnet_routes(out, &status.routes)?;
    if status.routes.iter().any(|route| !route.offers.is_empty()) {
        writeln!(out, "\nSubnet offers:")?;
        table(
            out,
            [
                "ROUTE ID",
                "OFFER ID",
                "PROVIDER",
                "APPROVAL",
                "RAW APPROVAL",
                "ACTION",
                "PRIORITY",
                "LABEL",
                "BACKUP FOR",
            ],
            status.routes.iter().flat_map(|route| {
                route.offers.iter().map(|offer| {
                    [
                        route.route_id.clone(),
                        offer.offer_id.to_string(),
                        offer.provider.to_string(),
                        label(offer.approval),
                        offer.has_raw_approval.to_string(),
                        match offer.approval_action(status.can_approve_routes) {
                            Some(SubnetApprovalAction::Approve) => "approve",
                            Some(SubnetApprovalAction::Revoke) => "revoke",
                            None => "-",
                        }
                        .into(),
                        offer.priority.to_string(),
                        opt(offer.label.as_deref()),
                        opt(offer.backup_for_route_id.as_deref()),
                    ]
                })
            }),
            "No subnet offers.",
        )?;
    }
    Ok(())
}

fn selector_ports(selector: &VirtualNetworkSelectorDto) -> String {
    match (selector.port_start, selector.port_end) {
        (Some(start), Some(end)) if start != end => format!("{start}-{end}"),
        (Some(port), _) => port.to_string(),
        _ => "any".into(),
    }
}

fn render_virtual_network_acl(
    out: &mut dyn Write,
    snapshot: &VirtualNetworkAclSnapshotDto,
) -> io::Result<()> {
    writeln!(out, "Provider: {}", snapshot.provider)?;
    writeln!(out, "\nL1 Virtual IP ACL:")?;
    table(
        out,
        ["EFFECT", "PEER", "PROTO", "PORTS"],
        snapshot.virtual_ip_rules.iter().map(|rule| {
            [
                label(rule.effect),
                rule.peer.to_string(),
                rule.selector.proto.map_or_else(|| "any".into(), label),
                selector_ports(&rule.selector),
            ]
        }),
        "No virtual IP rules.",
    )?;
    writeln!(out, "\nL3 Subnet ACL:")?;
    table(
        out,
        ["EFFECT", "PEER", "ROUTE ID", "CIDR", "PROTO", "PORTS"],
        snapshot.subnet_rules.iter().map(|rule| {
            [
                label(rule.effect),
                rule.peer.to_string(),
                rule.route_id.clone(),
                rule.sub_prefix.as_deref().unwrap_or("any").into(),
                rule.selector.proto.map_or_else(|| "any".into(), label),
                selector_ports(&rule.selector),
            ]
        }),
        "No subnet rules.",
    )
}

fn render_response(
    out: &mut dyn Write,
    response: &LocalApiResponse,
    live_ping: bool,
) -> io::Result<()> {
    match response {
        LocalApiResponse::Ok => writeln!(out, "OK"),
        LocalApiResponse::MemberLeft { operation } => {
            writeln!(out, "Membership ended locally.\nOperation: {operation}")
        }
        LocalApiResponse::GuestEnded(receipt) => {
            use miocube_types::host_ipc::GuestDepartureTarget;

            writeln!(
                out,
                "Guest session ended locally.\nRecord: {}",
                receipt.record
            )?;
            for peer in &receipt.delivery {
                let target = match peer.target {
                    GuestDepartureTarget::Issuer => "Issuer",
                    GuestDepartureTarget::Provider => "Provider",
                    GuestDepartureTarget::IssuerAndProvider => "Issuer and provider",
                };
                let status = if peer.saved { "saved" } else { "unconfirmed" };
                writeln!(out, "{target} {}: {status}", peer.node)?;
            }
            Ok(())
        }
        LocalApiResponse::Pong { seq } => writeln!(out, "Pong {seq}"),
        LocalApiResponse::Status { snapshot } => {
            writeln!(out, "State:     {}", label(snapshot.stage))?;
            if let Some(phase) = snapshot.guest_phase {
                writeln!(out, "Guest:     {}", label(phase))?;
            }
            writeln!(out, "Node:      {}", opt(snapshot.node_id.as_ref()))?;
            writeln!(
                out,
                "Network:   {}",
                opt(snapshot.network_id.as_ref().map(network))
            )?;
            writeln!(
                out,
                "Name:      {}",
                terminal_text(snapshot.display_name.as_deref().unwrap_or("-"))
            )?;
            writeln!(out, "Host:      {}", label(snapshot.host_mode))?;
            writeln!(out, "Access:    {}", label(snapshot.access_tier))?;
            writeln!(out, "Operator:  {}", opt(snapshot.operator.as_deref()))?;
            writeln!(out, "Services:  {}", snapshot.active_services.join(", "))?;
            let notifications = &snapshot.notifications;
            writeln!(
                out,
                "Notifications: {}  capture: {}  receive: {}  active subscriptions: {}",
                if notifications.enabled { "on" } else { "off" },
                label(notifications.capture),
                label(notifications.receive),
                notifications.active_subscriptions
            )?;
            if let Some(pm) = &snapshot.port_mapping {
                let on_off = |enabled| if enabled { "on" } else { "off" };
                let transport = |t: &miocube_types::host_ipc::PortMappingTransportStatusDto| {
                    match (t.active_protocol, t.external_addr.as_deref()) {
                        (Some(proto), Some(addr)) => format!("{} ({addr})", label(proto)),
                        (Some(proto), None) => label(proto),
                        (None, _) => "none".to_owned(),
                    }
                };
                writeln!(
                    out,
                    "PortMap:   upnp={} pcp={} nat-pmp={}  udp={}  tcp={}",
                    on_off(pm.config.upnp),
                    on_off(pm.config.pcp),
                    on_off(pm.config.nat_pmp),
                    transport(&pm.udp),
                    transport(&pm.tcp),
                )?;
            }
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
                ["RELAY", "PROBE", "RTT (ms)"],
                report.relays.iter().map(|relay| {
                    [
                        relay.name.clone(),
                        match relay.probe {
                            RelayProbeOutcome::NotProbed => "not_probed",
                            RelayProbeOutcome::TimedOut => "timed_out",
                            RelayProbeOutcome::Unreachable => "unreachable",
                            RelayProbeOutcome::Reachable { .. } => "reachable",
                        }
                        .into(),
                        opt(relay.probe.rtt_ms()),
                    ]
                }),
                "No relay measurements.",
            )?;
            if !report.https_observations.is_empty() {
                writeln!(out, "HTTPS observations:")?;
                for obs in &report.https_observations {
                    writeln!(
                        out,
                        "  {} [{}] -> {}",
                        terminal_text(&obs.url),
                        terminal_text(&obs.protocol),
                        obs.address,
                    )?;
                }
            }
            Ok(())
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
        LocalApiResponse::CurrentPairing { pairing_text } => match pairing_text {
            Some(code) => writeln!(out, "{}", &**code),
            None => writeln!(out, "No active pairing."),
        },
        LocalApiResponse::Invitation { invitation_text } => writeln!(out, "{}", &**invitation_text),
        LocalApiResponse::GuestInvitations { outcomes } => {
            for item in outcomes {
                match item {
                    LocalApiGuestOutcome::Issued(invite) => {
                        writeln!(
                            out,
                            "{}: guest {} expires at Unix time {} ms",
                            invite.service, invite.guest_id, invite.expires_at_unix_ms
                        )?;
                        writeln!(out, "{}", invite.invitation_text.as_str())?;
                    }
                    LocalApiGuestOutcome::Rejected {
                        service,
                        code,
                        message,
                    } => writeln!(
                        out,
                        "{}: rejected ({}): {}",
                        terminal_text(service),
                        label(code),
                        terminal_text(message)
                    )?,
                }
            }
            Ok(())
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
        LocalApiResponse::VirtualNetworkStatus { status } => {
            render_virtual_network_status(out, status)
        }
        LocalApiResponse::SubnetRoutes { routes } => render_subnet_routes(out, routes),
        LocalApiResponse::SubnetConflicts { page } => {
            for id in &page.conflicts {
                writeln!(out, "  {}", terminal_text(id))?;
            }
            if let Some(offset) = page.next_offset {
                writeln!(out, "Continue with --offset {offset}")?;
            }
            Ok(())
        }
        LocalApiResponse::VirtualNetworkAcl { snapshot } => {
            render_virtual_network_acl(out, snapshot)
        }
        LocalApiResponse::SubnetRouteAcceptance { route } => {
            writeln!(
                out,
                "{}: local_accepted={} installed={} blocked_reason={}",
                terminal_text(&route.route_id),
                route.local_accepted,
                route.installed,
                opt(route.blocked_reason.map(label))
            )?;
            writeln!(
                out,
                "Preflight: bare IPv4: {}; 4via6: {}",
                terminal_text(&preflight_summary(&route.bare_ipv4_preflight)),
                terminal_text(&preflight_summary(&route.via6_preflight))
            )?;
            route_details(out, route)?;
            if route.accept_mode.is_none() {
                writeln!(out, "Local acceptance cancelled.")?;
            } else if route.local_accepted
                && route.accept_mode == Some(SubnetAcceptMode::BareIpv4)
                && !route.installed
                && !route.bare_ipv4_preflight.is_available()
                && route.via6_preflight.is_available()
            {
                writeln!(out, "Use --via6 to accept the IPv6-mapped route.")?;
            }
            Ok(())
        }
        LocalApiResponse::SubnetOfferCreated { offer_id } => {
            writeln!(out, "Advertised subnet offer {offer_id}")
        }
        LocalApiResponse::SubnetRouteApproved { route_id, site_id } => {
            writeln!(
                out,
                "Approved subnet route {} (site {site_id})",
                terminal_text(route_id)
            )
        }
        LocalApiResponse::Serve { entries } => table(
            out,
            [
                "TARGET",
                "RULE ENABLED",
                "MASTER ENABLED",
                "LABEL",
                "ALLOWED PEERS",
            ],
            entries.iter().map(|entry| {
                [
                    entry.target.clone(),
                    entry.enabled.to_string(),
                    entry.master_enabled.to_string(),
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
            "No active forwards.",
        ),
        LocalApiResponse::ForwardAdded { entry } => writeln!(
            out,
            "{}: {} {} -> {} {}",
            entry.id, entry.protocol, entry.bind_addr, entry.peer, entry.target
        ),
        LocalApiResponse::Files { tasks } => table(
            out,
            [
                "TASK",
                "DIRECTION",
                "PEER",
                "NAME",
                "BYTES",
                "STATE",
                "ERROR",
            ],
            tasks.iter().map(|task| {
                [
                    task.id.clone(),
                    task.direction.clone(),
                    task.peer.clone(),
                    task.name.clone(),
                    format!("{}/{}", task.bytes, task.size),
                    label(task.state),
                    opt(task.error.map(label)),
                ]
            }),
            "No file tasks.",
        ),
        LocalApiResponse::AdminAction { result } => match result {
            LocalApiAdminResult::ReplacementStatus { .. } => {
                Err(io::Error::other("unexpected replacement payload"))
            }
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
            LocalApiAdminResult::RotationStatus { progress } => {
                let Some(progress) = progress else {
                    return writeln!(out, "No rotation.");
                };
                let id = u128::from_be_bytes(progress.id);
                writeln!(
                    out,
                    "Rotation: {}\nID: {id:032x}\nInitiator: {}\nPeers pending: {}",
                    label(progress.phase),
                    progress.initiator,
                    progress.pending_peers.len()
                )?;
                match progress.confirmation {
                    LocalApiRotationConfirmation::NotApplicable => Ok(()),
                    LocalApiRotationConfirmation::Unavailable => {
                        writeln!(out, "Confirmation unavailable on this node.")
                    }
                    LocalApiRotationConfirmation::Required => writeln!(
                        out,
                        "Confirmation required: miocube admin rotate --confirm {id:032x}"
                    ),
                    LocalApiRotationConfirmation::Confirmed => {
                        writeln!(out, "Confirmed on this node.")
                    }
                }
            }
            LocalApiAdminResult::MigrationStatus { progress } => {
                use miocube_types::host_ipc::LocalApiSourceExit as SourceExit;

                let Some(progress) = progress else {
                    return writeln!(out, "No migration.");
                };
                writeln!(
                    out,
                    "Migration: {}\nDestination: {}",
                    label(progress.phase),
                    network(&progress.destination)
                )?;
                write!(out, "Source exit: ")?;
                match progress.source_exit {
                    SourceExit::NotStarted => writeln!(out, "NotStarted"),
                    SourceExit::GenesisConfirmationRequired => {
                        writeln!(out, "GenesisConfirmationRequired")
                    }
                    SourceExit::PendingDelivery { record } => {
                        writeln!(out, "PendingDelivery\nRecord: {record}")
                    }
                    SourceExit::Delivered { record, recipient } => {
                        writeln!(out, "Delivered\nRecord: {record}\nRecipient: {recipient}")
                    }
                    SourceExit::MembershipAlreadyEnded => writeln!(out, "MembershipAlreadyEnded"),
                }
            }
        },
        LocalApiResponse::RedactedLog { text } => out.write_all(text.as_bytes()),
        LocalApiResponse::StreamOpened { stream_id, .. } => {
            writeln!(out, "Opened stream {stream_id}")
        }
        LocalApiResponse::NetworkPolicy { snapshot } => {
            writeln!(
                out,
                "Network policy revision={} editable={} custom_nodes={} data_relays={} signaling={} observation={}",
                snapshot.revision,
                snapshot.editable_by_local,
                snapshot.custom_nodes.len(),
                snapshot.data_relays.len(),
                snapshot.signaling.len(),
                snapshot.observation.len(),
            )?;
            if let Some(err) = snapshot.relay_auth_error.as_deref() {
                writeln!(out, "Relay auth warning: {err}")?;
            }
            Ok(())
        }
        LocalApiResponse::CustomNodeProbe { result } => {
            let caps = if result.detected_capabilities.is_empty() {
                "none".to_owned()
            } else {
                result
                    .detected_capabilities
                    .iter()
                    .map(|cap| match cap {
                        miocube_types::network_policy::CustomNodeCapability::DataRelay => {
                            "data-relay"
                        }
                        miocube_types::network_policy::CustomNodeCapability::Signaling => {
                            "signaling"
                        }
                        miocube_types::network_policy::CustomNodeCapability::Observation => {
                            "observation"
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let auth = match result.relay_auth {
                Some(miocube_types::network_policy::RelayAuthProbeOutcome::Authenticated) => {
                    "authenticated"
                }
                Some(miocube_types::network_policy::RelayAuthProbeOutcome::OpenNoTokenRequired) => {
                    "open"
                }
                Some(miocube_types::network_policy::RelayAuthProbeOutcome::AuthDenied) => {
                    "auth-denied"
                }
                Some(miocube_types::network_policy::RelayAuthProbeOutcome::Unreachable) => {
                    "unreachable"
                }
                Some(miocube_types::network_policy::RelayAuthProbeOutcome::NotIrohRelay) => {
                    "not-iroh-relay"
                }
                None => "n/a",
            };
            writeln!(
                out,
                "Probe {}: rtt_ms={} caps={} auth={}{}",
                terminal_text(&result.canonical_url),
                result
                    .rtt_ms
                    .map_or_else(|| "-".to_owned(), |ms| ms.to_string()),
                caps,
                auth,
                result
                    .detail
                    .as_deref()
                    .map_or_else(String::new, |e| format!(" detail={}", terminal_text(e))),
            )
        }
        LocalApiResponse::NetworkPrefs { prefs } => writeln!(
            out,
            "listen_port={} pause_member_relay_on_metered={} egress_mode={}",
            prefs
                .listen_port
                .map_or_else(|| "auto".to_owned(), |p| p.to_string()),
            prefs.pause_member_relay_on_metered,
            match prefs.egress_mode {
                miocube_types::network_policy::LocalEgressMode::PhysicalPreferred => {
                    "physical_preferred"
                }
                miocube_types::network_policy::LocalEgressMode::StrictSystemTunnel => {
                    "strict_system_tunnel"
                }
            },
        ),
        LocalApiResponse::DailySubprefs { subprefs } => writeln!(
            out,
            "clipboard_allow_images={} notification_sound_enabled={} desktop_input_sync_lock_screen={}",
            subprefs.clipboard_allow_images,
            subprefs.notification_sound_enabled,
            subprefs.desktop_input_sync_lock_screen,
        ),
        LocalApiResponse::TerminalWorkspaceCreated { workspace } => {
            writeln!(out, "Created terminal workspace {}", terminal_text(workspace))
        }
        LocalApiResponse::TerminalEnvironments { environments } => {
            writeln!(
                out,
                "Platform: {}  tmux: {}  version: {}  active_user_session: {}",
                terminal_text(&environments.platform),
                if environments.tmux_available {
                    "available"
                } else {
                    "unavailable"
                },
                opt(environments.version.as_deref()),
                environments.active_user_session,
            )?;
            if !environments.distributions.is_empty() {
                writeln!(
                    out,
                    "Distributions: {}",
                    environments
                        .distributions
                        .iter()
                        .map(|d| terminal_text(d))
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
            Ok(())
        }
        LocalApiResponse::TerminalProviderConfigured { config } => writeln!(
            out,
            "Terminal provider: {}  directory: {}  distribution: {}",
            if config.enabled {
                "enabled"
            } else {
                "disabled"
            },
            if config.directory.is_empty() {
                "default"
            } else {
                &config.directory
            },
            opt(config.distribution.as_deref()),
        ),
        LocalApiResponse::WebOriginsConfigured { enabled, origins } => writeln!(
            out,
            "Web origins: {} ({})",
            if *enabled { "enabled" } else { "disabled" },
            if origins.is_empty() {
                "none".to_owned()
            } else {
                origins
                    .iter()
                    .map(|o| terminal_text(o))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        LocalApiResponse::WebProxyOpened { session } => writeln!(
            out,
            "Web proxy {}: {} -> {} ({})",
            terminal_text(&session.id),
            terminal_text(&session.local_url),
            terminal_text(&session.peer),
            terminal_text(&session.origin),
        ),
        LocalApiResponse::WebProxyClosed { closed } => writeln!(
            out,
            "{}",
            if *closed {
                "Web proxy closed."
            } else {
                "Web proxy not found."
            }
        ),
        LocalApiResponse::ArchiveReady { .. }
        | LocalApiResponse::HostLocalAcl { .. }
        | LocalApiResponse::ProviderRules { .. }
        | LocalApiResponse::RecoveryCard { .. }
        | LocalApiResponse::Error { .. } => Err(io::Error::other("unexpected LocalAPI response")),
    }
}
