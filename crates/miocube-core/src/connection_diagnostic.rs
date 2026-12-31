use std::{
    future::Future,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures_util::FutureExt;
use iroh::endpoint::ConnectionError;
use n0_future::time::Instant;
use serde_json::{Value, json};

use super::AttemptRole;

#[cfg(not(target_arch = "wasm32"))]
mod link_log {
    use std::{
        fs::OpenOptions,
        io::{self, Write},
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread::{self, JoinHandle},
        time::{SystemTime, UNIX_EPOCH},
    };

    use serde_json::{Value, json};

    const QUEUE_CAPACITY: usize = 1024;
    /// Maximum size (`8 MiB`) of a single `link-*.log` file before in-flight rotation.
    const MAX_LINK_LOG_BYTES: u64 = 8 * 1024 * 1024;
    /// Maximum retained `link-*.log*` files per log directory (`<= 40 MiB` total).
    const MAX_RETAINED_LINK_LOGS: usize = 5;
    struct Sender {
        channel: mpsc::SyncSender<Value>,
        dropped: Arc<AtomicUsize>,
    }
    static SENDER: Mutex<Option<Sender>> = Mutex::new(None);
    static STDERR_SENDER: OnceLock<Option<mpsc::SyncSender<String>>> = OnceLock::new();
    static STDERR_DROPPED: AtomicUsize = AtomicUsize::new(0);

    fn enqueue<T>(sender: &mpsc::SyncSender<T>, record: T, dropped: &AtomicUsize) {
        if sender.try_send(record).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Receives this process's member diagnostics for the lifetime of the host.
    pub struct LinkLog {
        worker: Option<JoinHandle<io::Result<()>>>,
        status: LinkLogStatus,
        dropped: Arc<AtomicUsize>,
    }

    /// The current run's file and a live view of its writer failure. A write
    /// failure does not invalidate the file or prevent exporting old records.
    #[derive(Clone)]
    pub struct LinkLogStatus(Arc<LogRun>);

    struct LogRun {
        path: PathBuf,
        write_error: Mutex<Option<String>>,
    }

    impl LinkLogStatus {
        pub fn path(&self) -> &Path {
            &self.0.path
        }

        pub fn write_error(&self) -> Option<String> {
            self.0.write_error.lock().expect("link log error").clone()
        }
    }

    impl LinkLog {
        /// Open a new file and enable logging before starting the node.
        pub fn start(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref();
            prune_old_link_logs(path, MAX_RETAINED_LINK_LOGS.saturating_sub(1));
            Self::start_rotating_file(path, MAX_LINK_LOG_BYTES, MAX_RETAINED_LINK_LOGS)
        }

        fn start_rotating_file(
            path: &Path,
            max_file_bytes: u64,
            max_retained_files: usize,
        ) -> io::Result<Self> {
            struct RotatingLinkFile {
                path: PathBuf,
                file: std::fs::File,
                written: u64,
                max_file_bytes: u64,
                max_retained_files: usize,
                generation: u32,
            }

            impl Write for RotatingLinkFile {
                fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                    if self.written > 0
                        && self.written.saturating_add(buf.len() as u64) > self.max_file_bytes
                    {
                        let _ = self.file.flush();
                        self.generation = self.generation.saturating_add(1);
                        let rotated = PathBuf::from(format!(
                            "{}.{}",
                            self.path.display(),
                            self.generation
                        ));
                        let _ = std::fs::rename(&self.path, &rotated);
                        prune_old_link_logs(&self.path, self.max_retained_files.saturating_sub(1));
                        if let Ok(fresh) = OpenOptions::new()
                            .create(true)
                            .truncate(true)
                            .write(true)
                            .open(&self.path)
                        {
                            self.file = fresh;
                            self.written = 0;
                        }
                    }
                    let n = self.file.write(buf)?;
                    self.written = self.written.saturating_add(n as u64);
                    Ok(n)
                }

                fn flush(&mut self) -> io::Result<()> {
                    self.file.flush()
                }
            }

            Self::start_with(path, |target| {
                let file = OpenOptions::new().create_new(true).write(true).open(target)?;
                Ok(RotatingLinkFile {
                    path: target.to_path_buf(),
                    file,
                    written: 0,
                    max_file_bytes,
                    max_retained_files,
                    generation: 0,
                })
            })
        }

        fn start_with<W: Write + Send + 'static>(
            path: &Path,
            open: impl FnOnce(&Path) -> io::Result<W>,
        ) -> io::Result<Self> {
            let mut active = SENDER.lock().expect("link log sender");
            if active.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "link logging is active",
                ));
            }
            let mut file = open(path)?;
            write_record(&mut file, timestamp(json!({"event": "link-log-started"})))?;
            let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
            let status = LinkLogStatus(Arc::new(LogRun {
                path: path.to_owned(),
                write_error: Mutex::new(None),
            }));
            let dropped = Arc::new(AtomicUsize::new(0));
            let writer_status = status.clone();
            let worker = thread::Builder::new()
                .name("miocube-link-log".into())
                .spawn(move || {
                    let result = receiver
                        .into_iter()
                        .try_for_each(|row| write_record(&mut file, row));
                    if let Err(error) = &result {
                        *writer_status.0.write_error.lock().expect("link log error") =
                            Some(error.to_string());
                    }
                    result
                })?;
            *active = Some(Sender {
                channel: sender,
                dropped: dropped.clone(),
            });
            Ok(Self {
                worker: Some(worker),
                status,
                dropped,
            })
        }

        /// The write error, if the writer has stopped.
        pub fn error(&self) -> Option<String> {
            self.status.write_error()
        }

        /// Share this run's status without sharing ownership of the writer.
        pub fn status(&self) -> LinkLogStatus {
            self.status.clone()
        }

        /// Records omitted because the writer could not accept them.
        pub fn dropped_records(&self) -> usize {
            self.dropped.load(Ordering::Relaxed)
        }

        /// Close the file after draining the records already submitted.
        pub fn finish(mut self) -> io::Result<()> {
            self.stop()
        }

        fn stop(&mut self) -> io::Result<()> {
            let Some(worker) = self.worker.take() else {
                return Ok(());
            };
            SENDER.lock().expect("link log sender").take();
            worker
                .join()
                .map_err(|_| io::Error::other("link log writer stopped"))?
        }
    }

    impl Drop for LinkLog {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    pub(super) fn enabled() -> bool {
        SENDER.lock().expect("link log sender").is_some()
    }

    pub(super) fn emit(report: &Value) {
        if let Some(sender) = &*SENDER.lock().expect("link log sender") {
            enqueue(&sender.channel, timestamp(report.clone()), &sender.dropped);
        }
    }

    pub(super) fn emit_stderr(report: &Value) {
        let sender = STDERR_SENDER.get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<String>(QUEUE_CAPACITY);
            thread::Builder::new()
                .name("miocube-diagnostic-stderr".into())
                .spawn(move || {
                    for line in receiver {
                        let _ = io::stderr().lock().write_all(line.as_bytes());
                    }
                })
                .ok()?;
            Some(sender)
        });
        if let Some(sender) = sender {
            enqueue(sender, format!("{report}\n"), &STDERR_DROPPED);
        } else {
            STDERR_DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn stderr_dropped() -> usize {
        STDERR_DROPPED.load(Ordering::Relaxed)
    }

    fn timestamp(mut report: Value) -> Value {
        if report.get("monotonicMs").is_none() {
            report["monotonicMs"] = json!(super::monotonic_ms());
        }
        report["unixMs"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
        );
        report
    }

    fn prune_old_link_logs(active_path: &Path, keep_siblings: usize) {
        let Some(parent) = active_path.parent() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        let mut siblings: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let candidate = entry.path();
                if candidate == active_path {
                    return None;
                }
                let name = candidate.file_name()?.to_str()?;
                if !(name.starts_with("link-") && name.contains(".log")) {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                Some((modified, candidate))
            })
            .collect();
        if siblings.len() <= keep_siblings {
            return;
        }
        siblings.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, stale) in siblings.into_iter().skip(keep_siblings) {
            let _ = std::fs::remove_file(stale);
        }
    }

    fn write_record(file: &mut impl Write, report: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&report)?;
        line.push(b'\n');
        file.write_all(&line)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn full_queue_drops_without_blocking_and_counts_records() {
            let (sender, receiver) = mpsc::sync_channel(1);
            let dropped = AtomicUsize::new(0);
            enqueue(&sender, 1, &dropped);
            enqueue(&sender, 2, &dropped);
            assert_eq!(dropped.load(Ordering::Relaxed), 1);
            assert_eq!(receiver.try_recv().unwrap(), 1);
        }

        #[test]
        fn readable_file_keeps_its_live_writer_failure_and_next_run_starts_clean() {
            struct FailsAfterStart {
                file: std::fs::File,
                can_write: bool,
                closed: mpsc::Sender<()>,
            }

            impl Write for FailsAfterStart {
                fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                    if !self.can_write {
                        return Err(io::Error::other("test log write failed"));
                    }
                    self.file.write_all(data)?;
                    self.can_write = false;
                    Ok(data.len())
                }

                fn flush(&mut self) -> io::Result<()> {
                    self.file.flush()
                }
            }

            impl Drop for FailsAfterStart {
                fn drop(&mut self) {
                    let _ = self.closed.send(());
                }
            }

            let path = std::env::temp_dir().join(format!(
                "miocube-link-log-{}",
                hex::encode(rand::random::<[u8; 16]>())
            ));
            let (closed, stopped) = mpsc::channel();
            let log = LinkLog::start_with(&path, |path| {
                let file = std::fs::File::create_new(path)?;
                Ok(FailsAfterStart {
                    file,
                    can_write: true,
                    closed,
                })
            })
            .unwrap();
            let status = log.status();
            assert_eq!(status.path(), path.as_path());
            assert_eq!(status.write_error(), None);
            emit(&json!({"event": "first-ping"}));
            stopped
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                status.write_error().as_deref(),
                Some("test log write failed")
            );
            assert_eq!(log.error(), status.write_error());
            let contents = std::fs::read_to_string(status.path()).unwrap();
            assert_eq!(contents.lines().count(), 1);
            assert!(contents.contains("link-log-started"));
            assert!(log.finish().is_err());
            std::fs::remove_file(&path).unwrap();
            let next = LinkLog::start(&path).unwrap();
            assert_eq!(next.status().write_error(), None);
            assert!(status.write_error().is_some());
            next.finish().unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use link_log::{LinkLog, LinkLogStatus};

#[cfg(not(target_arch = "wasm32"))]
pub fn link_log_enabled() -> bool {
    link_log::enabled()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn emit_link(report: Value) {
    link_log::emit(&report);
}

#[cfg(not(target_arch = "wasm32"))]
pub fn stderr_dropped_records() -> usize {
    link_log::stderr_dropped()
}

/// Local clock shared by connection diagnostics in this process.
pub fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Fixed transport reason categories. In particular, never log peer close bytes.
pub fn close_reason(reason: Option<&ConnectionError>) -> &'static str {
    match reason {
        None => "open",
        Some(ConnectionError::ApplicationClosed(_)) => "peer_application_close",
        Some(ConnectionError::ConnectionClosed(_)) => "peer_transport_close",
        Some(ConnectionError::Reset) => "peer_reset",
        Some(ConnectionError::TimedOut) => "transport_timeout",
        Some(ConnectionError::LocallyClosed) => "locally_closed",
        Some(_) => "transport_error",
    }
}

/// Attribution available from transport alone. LocallyClosed carries no owner.
pub fn close_origin(reason: Option<&ConnectionError>) -> &'static str {
    match reason {
        Some(ConnectionError::ApplicationClosed(_) | ConnectionError::ConnectionClosed(_)) => {
            "peer"
        }
        Some(ConnectionError::TimedOut | ConnectionError::Reset) => "transport",
        _ => "unknown",
    }
}

pub(crate) fn emit(report: Value) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if matches!(
            report["source"].as_str(),
            Some("member_fusion" | "member_fusion_repair" | "member_fusion_tcp" | "connect")
        ) {
            link_log::emit(&report);
        }
        link_log::emit_stderr(&report);
    }
    #[cfg(target_arch = "wasm32")]
    {
        #[wasm_bindgen::prelude::wasm_bindgen]
        extern "C" {
            #[wasm_bindgen::prelude::wasm_bindgen(js_namespace = console, js_name = debug)]
            fn debug(message: &str);
        }
        debug(&report.to_string());
    }
}

/// Allocates a strictly monotonic `localAttemptId` for an actual connection attempt.
pub fn next_id() -> usize {
    static NEXT_ATTEMPT_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_ATTEMPT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Allocates a phase identifier independent from `localAttemptId`.
pub fn next_phase_id() -> usize {
    static NEXT_PHASE_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_PHASE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Allocates a ping trace request identifier independent from `localAttemptId`.
pub fn next_ping_id() -> usize {
    static NEXT_PING_ID: AtomicUsize = AtomicUsize::new(1);
    NEXT_PING_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
pub struct AttemptLog {
    pub local_id: usize,
    pub route_phase_id: Option<usize>,
    shared_id: Option<[u8; 16]>,
    round: Option<u16>,
    pub original: Option<usize>,
    pub control: Option<usize>,
    role: AttemptRole,
    source: &'static str,
    peer: Option<iroh::EndpointId>,
    #[cfg(not(target_arch = "wasm32"))]
    pub incoming_attempt_id: Option<usize>,
}

impl AttemptLog {
    pub fn new(role: AttemptRole, source: &'static str) -> Self {
        Self::with_local_id(next_id(), role, source)
    }

    pub fn with_local_id(local_id: usize, role: AttemptRole, source: &'static str) -> Self {
        Self {
            local_id,
            route_phase_id: None,
            shared_id: None,
            round: None,
            original: None,
            control: None,
            role,
            source,
            peer: None,
            #[cfg(not(target_arch = "wasm32"))]
            incoming_attempt_id: None,
        }
    }

    pub(crate) fn for_dial(role: AttemptRole, dial: Option<(usize, usize)>) -> Self {
        match dial {
            Some((attempt, route)) => {
                let mut log = Self::with_local_id(attempt, role, "connect");
                log.route_phase_id = Some(route);
                log
            }
            None => Self::new(role, "connect"),
        }
    }

    pub fn with_shared(mut self, id: [u8; 16]) -> Self {
        self.shared_id = Some(id);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_peer(mut self, peer: iroh::EndpointId) -> Self {
        self.peer = Some(peer);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_round(mut self, round: u16) -> Self {
        self.round = Some(round);
        self
    }

    fn report(self, phase: &'static str, result: &'static str, duration_ms: u64, detail: Value) {
        let mut report = json!({
            "event":"connection-timeline","monotonicMs":monotonic_ms(),
            "localAttemptId":self.local_id,"routePhaseId":self.route_phase_id,"attemptId":self.shared_id.map(hex::encode),
            "stableId":self.original,"controlStableId":self.control,
            "role":match self.role { AttemptRole::Initiator => "initiator", AttemptRole::Responder => "responder" },
            "source":self.source,"phase":phase,"result":result,"durationMs":duration_ms,
            "detail":detail,
        });
        if let Some(round) = self.round {
            report["round"] = json!(round);
        }
        if let Some(peer) = self.peer {
            report["peer"] = json!(peer);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(id) = self.incoming_attempt_id {
            report["incomingAttemptId"] = json!(id);
        }
        emit(report);
    }

    pub fn event(self, phase: &'static str, result: &'static str, detail: Value) {
        self.report(phase, result, 0, detail);
    }

    pub fn connection_ended(
        self,
        reason: &ConnectionError,
        local_close_owner: Option<&'static str>,
    ) {
        let owner = if matches!(reason, ConnectionError::LocallyClosed) {
            local_close_owner.unwrap_or("unknown")
        } else {
            close_origin(Some(reason))
        };
        self.event(
            "connection-ended",
            "closed",
            json!({
                "owner":owner,"reason":close_reason(Some(reason)),
            }),
        );
    }

    pub fn phase(self, name: &'static str, detail: Value) -> Phase {
        let start = Instant::now();
        let id = next_phase_id();
        self.report(name, "started", 0, json!({"phaseId":id,"input":detail}));
        Phase {
            log: self,
            name,
            start,
            id,
            finished: false,
        }
    }
}

pub struct Phase {
    log: AttemptLog,
    name: &'static str,
    start: Instant,
    id: usize,
    finished: bool,
}

impl Phase {
    pub fn id(&self) -> usize {
        self.id
    }
    pub fn finish(self, result: &'static str) {
        self.finish_with(result, Value::Null);
    }

    pub fn finish_with(mut self, result: &'static str, detail: Value) {
        self.finished = true;
        self.report(result, detail);
    }

    pub fn run<T, E>(
        self,
        work: impl Future<Output = Result<T, E>>,
    ) -> impl Future<Output = Result<T, E>> {
        work.inspect(move |result| {
            self.finish(if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            });
        })
    }

    fn report(&self, result: &'static str, detail: Value) {
        self.log.report(
            self.name,
            result,
            self.start.elapsed().as_millis() as u64,
            json!({"phaseId":self.id,"output":detail}),
        );
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        if !self.finished {
            self.report("cancelled", Value::Null);
        }
    }
}

#[cfg(test)]
mod counter_tests {
    use super::*;

    #[test]
    fn with_local_id_phases_and_pings_do_not_advance_local_attempt_id() {
        let before = next_id();
        let phase_before = next_phase_id();
        let ping_before = next_ping_id();

        for idx in 0..256 {
            let reused =
                AttemptLog::with_local_id(before, AttemptRole::Initiator, "member_fusion");
            assert_eq!(reused.local_id, before);

            let dial_reused = AttemptLog::for_dial(AttemptRole::Initiator, Some((before, idx)));
            assert_eq!(dial_reused.local_id, before);
            assert_eq!(dial_reused.route_phase_id, Some(idx));

            assert!(next_phase_id() > phase_before);
            assert!(next_ping_id() > ping_before);
        }

        let reused = AttemptLog::with_local_id(before, AttemptRole::Initiator, "member_fusion");
        let p1 = reused.phase("stage-a", json!({}));
        let p2 = reused.phase("stage-b", json!({}));
        assert!(p1.id() > phase_before);
        assert!(p2.id() > p1.id());
        p1.finish("succeeded");
        p2.finish("succeeded");

        let after = next_id();
        assert!(
            after - before < 128,
            "AttemptLog::with_local_id, for_dial(Some), phase(), and next_ping_id() must never consume localAttemptId values (delta={})",
            after - before
        );
    }
}
