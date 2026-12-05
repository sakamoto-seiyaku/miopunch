use std::time::{Duration, Instant};

use crate::connection_coordinator::connection_diagnostic;

pub(super) const INTERVAL: Duration = Duration::from_secs(1);

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn note_gap(last: &mut Option<Instant>, max: &mut f64) {
    let now = Instant::now();
    if let Some(previous) = last.replace(now) {
        *max = max.max(ms(now.duration_since(previous)));
    }
}

macro_rules! report {
    ($event:literal, $transport:ident, $stats:ident, $($field:ident),+ $(,)?) => {
        tracing::info!(transport = $transport, $($field = $stats.$field,)+ $event);
        if connection_diagnostic::link_log_enabled() {
            connection_diagnostic::emit_link(serde_json::json!({
                "event": $event, "transport": $transport, $(stringify!($field): $stats.$field,)+
            }));
        }
    };
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct Tx {
    pub raw_events: u64,
    pub sent_packets: u64,
    pub coalesced_events: u64,
    pub flush_for_click: u64,
    pub max_send_gap_ms: f64,
    pub write_wait_max_ms: f64,
    pub paused_count: u64,
    pub datagram_err_count: u64,
    last_send: Option<Instant>,
}

#[cfg(any(windows, test))]
impl Tx {
    pub fn packet(&mut self) {
        self.sent_packets += 1;
        note_gap(&mut self.last_send, &mut self.max_send_gap_ms);
    }

    pub fn write_wait(&mut self, since: Instant) {
        self.write_wait_max_ms = self.write_wait_max_ms.max(ms(since.elapsed()));
    }

    pub fn tick(&mut self, transport: &'static str) {
        let last_send = self.last_send.filter(|at| at.elapsed() < INTERVAL);
        self.log(transport);
        *self = Self {
            last_send,
            ..Self::default()
        };
    }

    pub fn log(&self, transport: &'static str) {
        report!(
            "desktop_input_perf_tx",
            transport,
            self,
            raw_events,
            sent_packets,
            coalesced_events,
            flush_for_click,
            max_send_gap_ms,
            write_wait_max_ms,
            paused_count,
            datagram_err_count
        );
    }
}

pub(super) struct Rx {
    pub recv_dgrams: u64,
    pub recv_stream_motions: u64,
    pub drained_batches: u64,
    pub dropped_stale_dgrams: u64,
    pub max_arrival_gap_ms: f64,
    pub inject_max_ms: f64,
    pub transport: &'static str,
    inject_mode: &'static str,
    last_arrival: Option<Instant>,
}

impl Rx {
    pub fn new(datagrams: bool) -> Self {
        Self {
            recv_dgrams: 0,
            recv_stream_motions: 0,
            drained_batches: 0,
            dropped_stale_dgrams: 0,
            max_arrival_gap_ms: 0.0,
            inject_max_ms: 0.0,
            transport: if datagrams { "datagram" } else { "stream" },
            inject_mode: "relative",
            last_arrival: None,
        }
    }

    pub fn datagram_arrived(&mut self) {
        self.recv_dgrams += 1;
        self.transport = "datagram";
        note_gap(&mut self.last_arrival, &mut self.max_arrival_gap_ms);
    }

    pub fn stream_motion(&mut self, plain: bool) {
        self.recv_stream_motions += 1;
        if plain {
            self.transport = "stream";
        }
        note_gap(&mut self.last_arrival, &mut self.max_arrival_gap_ms);
    }

    pub fn injected(&mut self, since: Instant) {
        self.inject_max_ms = self.inject_max_ms.max(ms(since.elapsed()));
    }

    pub fn tick(&mut self) {
        self.log();
        self.recv_dgrams = 0;
        self.recv_stream_motions = 0;
        self.drained_batches = 0;
        self.dropped_stale_dgrams = 0;
        self.max_arrival_gap_ms = 0.0;
        self.inject_max_ms = 0.0;
        self.last_arrival = self.last_arrival.filter(|at| at.elapsed() < INTERVAL);
    }

    fn log(&self) {
        let transport = self.transport;
        report!(
            "desktop_input_perf_rx",
            transport,
            self,
            recv_dgrams,
            recv_stream_motions,
            drained_batches,
            dropped_stale_dgrams,
            max_arrival_gap_ms,
            inject_max_ms,
            inject_mode
        );
    }
}

impl Drop for Rx {
    fn drop(&mut self) {
        self.log();
    }
}
