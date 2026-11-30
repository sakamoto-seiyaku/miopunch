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
        fs::{File, OpenOptions},
        io::{self, Write},
        path::Path,
        sync::{Arc, Mutex, mpsc},
        thread::{self, JoinHandle},
        time::{SystemTime, UNIX_EPOCH},
    };

    use serde_json::{Value, json};

    static SENDER: Mutex<Option<mpsc::Sender<Value>>> = Mutex::new(None);

    /// Receives this process's member diagnostics for the lifetime of the host.
    pub struct LinkLog {
        worker: Option<JoinHandle<io::Result<()>>>,
        error: Arc<Mutex<Option<String>>>,
    }

    impl LinkLog {
        /// Open a new file and enable logging before starting the node.
        pub fn start(path: impl AsRef<Path>) -> io::Result<Self> {
            let mut active = SENDER.lock().expect("link log sender");
            if active.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "link logging is active",
                ));
            }
            let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
            write_record(&mut file, timestamp(json!({"event": "link-log-started"})))?;
            let (sender, receiver) = mpsc::channel();
            let error = Arc::new(Mutex::new(None));
            let status = error.clone();
            let worker = thread::Builder::new()
                .name("miocube-link-log".into())
                .spawn(move || {
                    let result = receiver
                        .into_iter()
                        .try_for_each(|row| write_record(&mut file, row));
                    if let Err(error) = &result {
                        *status.lock().expect("link log error") = Some(error.to_string());
                    }
                    result
                })?;
            *active = Some(sender);
            Ok(Self {
                worker: Some(worker),
                error,
            })
        }

        /// The write error, if the writer has stopped.
        pub fn error(&self) -> Option<String> {
            self.error.lock().expect("link log error").clone()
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
            let _ = sender.send(timestamp(report.clone()));
        }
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

    fn write_record(file: &mut File, report: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&report)?;
        line.push(b'\n');
        file.write_all(&line)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use link_log::LinkLog;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn link_log_enabled() -> bool {
    link_log::enabled()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn emit_link(report: Value) {
    link_log::emit(&report);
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
        use std::io::Write;
        if matches!(
            report["source"].as_str(),
            Some("member_fusion" | "member_fusion_repair" | "member_fusion_tcp")
        ) {
            link_log::emit(&report);
        }
        // Keep a whole record together when stdout and stderr share a pipe.
        let _ = std::io::stderr()
            .lock()
            .write_all(format!("{report}\n").as_bytes());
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

pub(crate) fn next_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AttemptLog {
    pub(crate) local_id: usize,
    pub(crate) route_phase_id: Option<usize>,
    shared_id: Option<[u8; 16]>,
    round: Option<u16>,
    pub(crate) original: Option<usize>,
    pub(crate) control: Option<usize>,
    role: AttemptRole,
    source: &'static str,
    peer: Option<iroh::EndpointId>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) incoming_attempt_id: Option<usize>,
}

impl AttemptLog {
    pub(crate) fn new(role: AttemptRole, source: &'static str) -> Self {
        Self {
            local_id: next_id(),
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
        let mut log = Self::new(role, "connect");
        if let Some((attempt, route)) = dial {
            log.local_id = attempt;
            log.route_phase_id = Some(route);
        }
        log
    }

    pub(crate) fn with_shared(mut self, id: [u8; 16]) -> Self {
        self.shared_id = Some(id);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_peer(mut self, peer: iroh::EndpointId) -> Self {
        self.peer = Some(peer);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_round(mut self, round: u16) -> Self {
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

    pub(crate) fn event(self, phase: &'static str, result: &'static str, detail: Value) {
        self.report(phase, result, 0, detail);
    }

    pub(crate) fn connection_ended(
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

    pub(crate) fn phase(self, name: &'static str, detail: Value) -> Phase {
        let start = Instant::now();
        let id = next_id();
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

pub(crate) struct Phase {
    log: AttemptLog,
    name: &'static str,
    start: Instant,
    id: usize,
    finished: bool,
}

impl Phase {
    pub(crate) fn id(&self) -> usize {
        self.id
    }
    pub(crate) fn finish(self, result: &'static str) {
        self.finish_with(result, Value::Null);
    }

    pub(crate) fn finish_with(mut self, result: &'static str, detail: Value) {
        self.finished = true;
        self.report(result, detail);
    }

    pub(crate) fn run<T, E>(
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
