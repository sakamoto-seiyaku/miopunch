//! Blocking probes own only their inputs. Cancellation stops waiting for a
//! syscall, not the syscall itself; only the waiter can publish its result.

use super::{
    Arc, CancellationToken, Duration, Instant, NativeVirtualNetwork, OverlayProbeState,
    PhysicalPrefixes, State, TunDriver, TunRoute, io, tun,
};

type Overlays = Vec<(String, std::net::IpAddr, u8)>;

struct Snapshot {
    revision: u64,
    sampled: Instant,
    overlays: Result<Overlays, String>,
}

impl Snapshot {
    fn status(&self) -> (OverlayProbeState, Overlays) {
        match &self.overlays {
            Ok(overlays) => (OverlayProbeState::Checked, overlays.clone()),
            Err(reason) => (
                OverlayProbeState::Unavailable {
                    reason: reason.clone(),
                },
                Vec::new(),
            ),
        }
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    cancel: CancellationToken,
    driver: Option<Snapshot>,
    diagnostic: Option<Snapshot>,
    refreshing: bool,
}

impl Inventory {
    pub(super) fn invalidate(&mut self) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        self.refreshing = false;
        self.diagnostic = None;
    }

    pub(super) fn clear_driver(&mut self) {
        self.driver = None;
    }
}

pub(super) struct Probe {
    revision: u64,
    cancel: CancellationToken,
}

impl State {
    pub(super) fn advance_config(&mut self) {
        self.config_revision += 1;
        self.inventory.invalidate();
        self.inventory.clear_driver();
    }

    pub(super) fn probe(&self) -> Probe {
        Probe {
            revision: self.config_revision,
            cancel: self.inventory.cancel.clone(),
        }
    }
}

impl Probe {
    pub(super) fn same_config(&self, state: &State) -> bool {
        self.revision == state.config_revision
    }

    pub(super) fn current(&self, state: &State) -> bool {
        self.same_config(state) && !self.cancel.is_cancelled()
    }

    fn snapshot(&self, overlays: Result<Overlays, String>) -> Snapshot {
        Snapshot {
            revision: self.revision,
            sampled: Instant::now(),
            overlays,
        }
    }

    pub(super) async fn read_driver(
        &self,
        driver: Arc<dyn TunDriver>,
    ) -> Option<Result<(PhysicalPrefixes, Overlays, bool), tun::TunError>> {
        self.run(move || {
            let inventory = driver.host_network_inventory()?;
            let mut prefixes = PhysicalPrefixes::default();
            for prefix in inventory.physical_prefixes {
                match prefix {
                    TunRoute::V4(p) => prefixes.ipv4.push(p),
                    TunRoute::V6(p) => prefixes.ipv6.push(p),
                }
            }
            Ok((
                prefixes,
                inventory.overlay_prefixes,
                driver.guarantees_physical_precedence(),
            ))
        })
        .await
    }

    pub(super) fn record_driver(&self, state: &mut State, overlays: Overlays) {
        state.inventory.driver = Some(self.snapshot(Ok(overlays)));
    }

    pub(super) async fn run<T, E>(
        &self,
        read: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Option<Result<T, E>>
    where
        T: Send + 'static,
        E: From<io::Error> + Send + 'static,
    {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            result = tokio::task::spawn_blocking(read) => Some(match result {
                Ok(snapshot) => snapshot,
                Err(error) => Err(io::Error::other(error).into()),
            }),
        }
    }
}

impl NativeVirtualNetwork {
    // The independent probe never supplies routes or grants an exit. Keep it
    // separate so a late fallback cannot replace a recovered driver's view.
    pub(super) fn overlay_snapshot(
        &self,
        state: &mut State,
        running: bool,
    ) -> (OverlayProbeState, Overlays) {
        let cache = &state.inventory;
        if running
            && let Some(driver) = &cache.driver
            && driver.revision == state.config_revision
        {
            return driver.status();
        }
        if !self.stop.is_cancelled()
            && !cache.refreshing
            && cache
                .diagnostic
                .as_ref()
                .is_none_or(|snapshot| snapshot.sampled.elapsed() >= Duration::from_secs(1))
        {
            state.inventory.refreshing = true;
            let probe = state.probe();
            let shared = self.state.clone();
            self.tasks.spawn(async move {
                let Some(result) = probe.run(tun::diagnostic_overlays).await else {
                    return;
                };
                let snapshot = probe.snapshot(result.map_err(|e| e.to_string()));
                let mut state = shared.lock().unwrap();
                if probe.current(&state) {
                    state.inventory.refreshing = false;
                    state.inventory.diagnostic = Some(snapshot);
                }
            });
        }
        if let Some(snapshot) = &state.inventory.diagnostic
            && snapshot.revision == state.config_revision
        {
            return snapshot.status();
        }
        (
            OverlayProbeState::Unavailable {
                reason: "host network inventory pending".into(),
            },
            Vec::new(),
        )
    }
}
