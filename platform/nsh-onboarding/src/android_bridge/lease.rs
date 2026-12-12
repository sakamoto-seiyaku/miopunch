//! The service serializes IO. Stop admission and NSH reads must remain possible
//! while an open or retirement is blocked on that executor.
use super::AndroidHostState;
use std::path::{Path, PathBuf};

pub(crate) struct AndroidHostSnapshot<C> {
    pub(crate) generation: i64,
    pub(crate) phase: AndroidHostState,
    pub(crate) client: Option<C>,
}

pub(super) trait Host {
    type Client;
    fn client(&self) -> Self::Client;
    fn directory(&self) -> &Path;
}

pub(super) struct Lease<H> {
    generation: i64,
    phase: Phase<H>,
}

enum Phase<H> {
    Idle,
    Starting,
    Opening,
    Running(H),
    // A racing open hands its resource to the stop, never to observers.
    CancellingOpen(i64),
    Stopping(Option<H>),
    Retiring,
    // Wait for the foreground service to release its started lifetime.
    Retired,
    StoppedByUser,
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Open {
    New,
    Reuse(PathBuf),
    Stale,
}

impl Open {
    pub(super) fn check_directory(&self, directory: &Path) -> Result<bool, String> {
        if let Self::Reuse(active) = self {
            return match directory.canonicalize() {
                Ok(requested) if requested == *active => Ok(true),
                Ok(_) => Err("另一个节点目录已在运行。".into()),
                Err(error) => Err(error.to_string()),
            };
        }
        match directory.join("node.key").metadata() {
            Ok(key) if key.is_file() => Ok(true),
            Ok(_) => Err("节点身份不是普通文件。".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }
}

impl<H: Host> Lease<H> {
    pub(super) const fn new() -> Self {
        Self {
            generation: 0,
            phase: Phase::Idle,
        }
    }

    pub(super) fn running(&self) -> Option<&H> {
        match &self.phase {
            Phase::Running(host) => Some(host),
            _ => None,
        }
    }

    pub(super) fn snapshot(&self) -> AndroidHostSnapshot<H::Client> {
        let phase = match &self.phase {
            Phase::Idle | Phase::StoppedByUser => AndroidHostState::Stopped,
            Phase::Starting | Phase::Opening => AndroidHostState::Starting,
            Phase::Running(_) => AndroidHostState::Running,
            Phase::CancellingOpen(_) | Phase::Stopping(_) | Phase::Retiring | Phase::Retired => {
                AndroidHostState::Stopping
            }
            Phase::Failed(detail) => AndroidHostState::Failed(detail.clone()),
        };
        AndroidHostSnapshot {
            generation: self.generation,
            phase,
            client: self.running().map(Host::client),
        }
    }

    pub(super) fn blocks_auto_start(&self) -> bool {
        !matches!(
            self.phase,
            Phase::Idle | Phase::Starting | Phase::Opening | Phase::Running(_)
        )
    }

    pub(super) fn start(&mut self, explicit: bool) -> Option<i64> {
        match self.phase {
            Phase::Idle => {}
            Phase::Failed(_) | Phase::StoppedByUser if explicit => {}
            Phase::Starting | Phase::Opening | Phase::Running(_) if !explicit => {
                return Some(self.generation);
            }
            _ => return None,
        }
        self.generation = self.generation.checked_add(1)?;
        self.phase = Phase::Starting;
        Some(self.generation)
    }

    pub(super) fn begin_open(&mut self, generation: i64) -> Open {
        if generation != self.generation {
            return Open::Stale;
        }
        match &self.phase {
            Phase::Starting => {
                self.phase = Phase::Opening;
                Open::New
            }
            Phase::Running(host) => Open::Reuse(host.directory().to_owned()),
            _ => Open::Stale,
        }
    }

    pub(super) fn opened(
        &mut self,
        generation: i64,
        result: Result<Option<H>, String>,
    ) -> Option<H::Client> {
        if generation == self.generation && matches!(self.phase, Phase::Opening) {
            self.phase = match result {
                Ok(Some(host)) => Phase::Running(host),
                Ok(None) => Phase::Idle,
                Err(detail) => Phase::Failed(detail),
            };
            return self.running().map(Host::client);
        }
        if matches!(self.phase, Phase::CancellingOpen(previous) if generation == previous) {
            self.phase = Phase::Stopping(result.ok().flatten());
        }
        None
    }

    pub(super) fn fail(&mut self, generation: i64, detail: String) {
        if matches!(self.phase, Phase::CancellingOpen(previous) if generation == previous) {
            self.phase = Phase::Stopping(None);
        } else if generation == self.generation
            && matches!(
                self.phase,
                Phase::Starting | Phase::Opening | Phase::Retiring
            )
        {
            self.phase = Phase::Failed(detail);
        }
    }

    pub(super) fn stop(&mut self, expected: i64) -> Option<i64> {
        if self.generation != expected
            || !matches!(
                self.phase,
                Phase::Starting | Phase::Opening | Phase::Running(_)
            )
        {
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        match std::mem::replace(&mut self.phase, Phase::Stopping(None)) {
            Phase::Opening => self.phase = Phase::CancellingOpen(expected),
            Phase::Running(host) => self.phase = Phase::Stopping(Some(host)),
            _ => {}
        }
        Some(self.generation)
    }

    // NSH reserves explicit starts before dispatch. Android boot and Activity
    // starts have no token. A delayed intent can observe but not change a newer lease.
    pub(super) fn service_command(&mut self, expected: i64, stop: bool) -> i64 {
        if stop {
            let _ = self.stop(expected);
        } else if expected == 0 {
            let _ = self.start(false);
        }
        self.generation
    }

    pub(super) fn begin_retirement(&mut self, generation: i64) -> Option<H> {
        if self.generation != generation {
            return None;
        }
        let Phase::Stopping(host) = &mut self.phase else {
            return None;
        };
        let host = host.take();
        self.phase = if host.is_some() {
            Phase::Retiring
        } else {
            Phase::Retired
        };
        host
    }

    pub(super) fn retired(&mut self, generation: i64, result: Result<(), String>) {
        if self.generation == generation && matches!(self.phase, Phase::Retiring) {
            self.phase = match result {
                Ok(()) => Phase::Retired,
                Err(detail) => Phase::Failed(detail),
            };
        }
    }

    pub(super) fn complete_stop(&mut self, generation: i64, by_user: bool) {
        if self.generation == generation && matches!(self.phase, Phase::Retired) {
            self.phase = if by_user {
                Phase::StoppedByUser
            } else {
                Phase::Idle
            };
        }
    }

    // Only the service sees the release prompt; NSH still sees Stopping.
    pub(super) fn observer(&self, generation: i64) -> Option<String> {
        if generation != self.generation {
            return None;
        }
        Some(match &self.phase {
            Phase::Idle => "missingIdentity".into(),
            Phase::Starting | Phase::Opening => "starting".into(),
            Phase::Running(_) => "running".into(),
            Phase::CancellingOpen(_) | Phase::Stopping(_) | Phase::Retiring => "stopping".into(),
            Phase::Retired | Phase::StoppedByUser => "stopped".into(),
            Phase::Failed(detail) => format!("failed:{detail}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{Snapshot, Stage, read_android_boot};
    use std::{
        fs,
        sync::{Arc, Mutex},
        task::{Context, Waker},
    };
    use tokio::sync::oneshot;

    #[derive(Default)]
    struct TestHost {
        directory: PathBuf,
        client: Arc<()>,
    }

    impl Host for TestHost {
        type Client = Arc<()>;

        fn client(&self) -> Self::Client {
            self.client.clone()
        }

        fn directory(&self) -> &Path {
            &self.directory
        }
    }

    fn observe(lease: &Lease<TestHost>) -> Snapshot {
        let mut view = Snapshot::default();
        view.apply_android_host(&lease.snapshot(), true, false);
        view
    }

    #[test]
    fn start_requires_identity_and_reuses_only_the_held_directory() {
        let dir =
            std::env::temp_dir().join(format!("miocube-android-lease-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut lease = Lease::<TestHost>::new();
        let start = lease.service_command(0, false);
        let plan = lease.begin_open(start);
        assert_eq!(plan, Open::New);
        assert!(!plan.check_directory(&dir).unwrap());
        assert!(lease.opened(start, Ok(None)).is_none());
        let mut view = Snapshot::default();
        view.apply_android_host(&lease.snapshot(), false, false);
        assert_eq!(view.android_host_state, AndroidHostState::Stopped);
        assert_eq!(view.stage, Stage::New);
        assert!(!view.android_host_attached);
        assert_eq!(lease.observer(start).as_deref(), Some("missingIdentity"));

        fs::write(dir.join("node.key"), b"test identity").unwrap();
        let start = lease.start(true).unwrap();
        assert!(lease.begin_open(start).check_directory(&dir).unwrap());
        assert!(lease.opened(start, Err("open failed".into())).is_none());
        assert_eq!(
            observe(&lease).android_host_state,
            AndroidHostState::Failed("open failed".into())
        );

        let start = lease.start(true).unwrap();
        assert_eq!(lease.begin_open(start), Open::New);
        let host = TestHost {
            directory: dir.canonicalize().unwrap(),
            ..Default::default()
        };
        let client = host.client();
        assert!(lease.opened(start, Ok(Some(host))).is_some());
        assert_eq!(lease.service_command(0, false), start);
        let plan = lease.begin_open(start);
        assert!(matches!(plan, Open::Reuse(_)));
        assert!(plan.check_directory(&dir.join(".")).unwrap());
        assert!(plan.check_directory(dir.parent().unwrap()).is_err());
        assert!(Arc::ptr_eq(&lease.snapshot().client.unwrap(), &client));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_before_executor_open_cannot_be_undone_by_the_queued_start() {
        let mut lease = Lease::<TestHost>::new();
        let start = lease.start(true).unwrap();
        let stop = lease.stop(start).unwrap();
        assert_eq!(lease.service_command(start, false), stop);
        assert_eq!(lease.begin_open(start), Open::Stale);
        assert!(lease.begin_retirement(stop).is_none());
        assert_eq!(
            observe(&lease).android_host_state,
            AndroidHostState::Stopping
        );
        lease.complete_stop(stop, true);
        assert_eq!(
            observe(&lease).android_host_state,
            AndroidHostState::Stopped
        );
        assert!(lease.blocks_auto_start());
    }

    #[test]
    fn stop_during_open_survives_recreation_and_delayed_boot_read() {
        for failure in [None, Some("retire failed")] {
            let mut lease = Lease::<TestHost>::new();
            let start = lease.service_command(0, false);
            assert_eq!(lease.begin_open(start), Open::New);
            let state = Arc::new(Mutex::new(observe(&lease)));
            let (release, read) = oneshot::channel();
            let mut first = std::pin::pin!(read_android_boot(state.clone(), async {
                Ok(read.await.unwrap())
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(first.as_mut().poll(&mut cx).is_pending());

            let stop = lease.service_command(start, true);
            assert!(stop > start);
            assert!(lease.blocks_auto_start());
            assert_eq!(lease.service_command(0, false), stop);
            // The recreated Activity reads the same worker's view.
            let recreated = state.clone();
            let refresh = |lease: &Lease<TestHost>| {
                let mut view = state.lock().unwrap();
                view.apply_android_host(&lease.snapshot(), true, false);
                assert_eq!(view.android_host_generation, stop);
                assert!(!view.android_host_attached);
                assert_eq!(view.stage, Stage::Down);
                view.android_host_state.clone()
            };
            assert_eq!(refresh(&lease), AndroidHostState::Stopping);
            assert!(lease.begin_retirement(stop).is_none());
            lease.complete_stop(stop, true);

            let host = TestHost::default();
            let weak = Arc::downgrade(&host.client);
            assert!(lease.opened(start, Ok(Some(host))).is_none());
            assert_eq!(refresh(&lease), AndroidHostState::Stopping);
            let retiring = lease.begin_retirement(stop).unwrap();
            assert!(lease.begin_retirement(stop).is_none());
            assert_eq!(refresh(&lease), AndroidHostState::Stopping);
            assert!(lease.start(true).is_none());
            drop(retiring);
            assert!(weak.upgrade().is_none());
            lease.retired(stop, failure.map_or(Ok(()), |error| Err(error.into())));
            if failure.is_none() {
                assert_eq!(lease.observer(stop).as_deref(), Some("stopped"));
                assert_eq!(refresh(&lease), AndroidHostState::Stopping);
            }
            lease.complete_stop(stop, true);
            let expected = failure.map_or(AndroidHostState::Stopped, |detail| {
                AndroidHostState::Failed(detail.into())
            });
            assert_eq!(refresh(&lease), expected);
            release.send(true).unwrap();
            assert!(first.as_mut().poll(&mut cx).is_ready());
            let view = recreated.lock().unwrap();
            assert_eq!(view.auto_start_on_boot, Some(Ok(true)));
            assert_eq!(view.android_host_state, expected);
            assert!(!view.android_host_attached);
            assert!(lease.start(false).is_none());
            assert!(lease.start(true).unwrap() > stop);
        }
    }

    #[test]
    fn boot_read_cannot_republish_a_pre_retirement_attachment() {
        let mut lease = Lease::<TestHost>::new();
        let start = lease.start(true).unwrap();
        assert_eq!(lease.begin_open(start), Open::New);
        assert!(lease.opened(start, Ok(Some(TestHost::default()))).is_some());
        let mut view = observe(&lease);
        assert!(view.android_host_attached);
        view.stage = Stage::Ready;
        let state = Arc::new(Mutex::new(view));
        let (release, read) = oneshot::channel();
        let mut first = std::pin::pin!(read_android_boot(state.clone(), async {
            Ok(read.await.unwrap())
        }));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let stop = lease.stop(start).unwrap();
        {
            let mut view = state.lock().unwrap();
            view.apply_android_host(&lease.snapshot(), true, false);
            assert!(!view.android_host_attached);
            assert_eq!(view.android_host_state, AndroidHostState::Stopping);
            assert_eq!(view.stage, Stage::Down);
            view.auto_start_on_boot = Some(Ok(false));
        }
        drop(lease.begin_retirement(stop).unwrap());
        lease.retired(stop, Ok(()));
        lease.complete_stop(stop, true);
        state
            .lock()
            .unwrap()
            .apply_android_host(&lease.snapshot(), true, false);
        release.send(true).unwrap();
        assert!(first.as_mut().poll(&mut cx).is_ready());
        let view = state.lock().unwrap();
        assert_eq!(view.auto_start_on_boot, Some(Ok(false)));
        assert_eq!(view.android_host_state, AndroidHostState::Stopped);
        assert!(!view.android_host_attached);
        assert_eq!(view.stage, Stage::Down);
        assert!(view.network_paused);
    }

    #[test]
    fn stale_completions_cannot_retire_a_restarted_client() {
        let mut lease = Lease::<TestHost>::new();
        let start = lease.start(true).unwrap();
        assert_eq!(lease.begin_open(start), Open::New);
        assert!(lease.opened(start, Ok(Some(TestHost::default()))).is_some());
        let stop = lease.stop(start).unwrap();
        drop(lease.begin_retirement(stop).unwrap());
        lease.retired(stop, Ok(()));
        lease.complete_stop(stop, true);

        let restart = lease.start(true).unwrap();
        assert!(restart > stop);
        assert_eq!(lease.begin_open(restart), Open::New);
        let live = TestHost::default();
        let client = live.client();
        assert!(lease.opened(restart, Ok(Some(live))).is_some());
        assert!(lease.opened(start, Ok(Some(TestHost::default()))).is_none());
        assert_eq!(lease.service_command(start, true), restart);
        assert!(lease.begin_retirement(stop).is_none());
        lease.retired(stop, Err("late failure".into()));
        lease.complete_stop(stop, true);
        lease.fail(start, "late start failure".into());
        assert!(lease.observer(stop).is_none());
        let view = observe(&lease);
        assert_eq!(view.android_host_generation, restart);
        assert_eq!(view.android_host_state, AndroidHostState::Running);
        assert!(view.android_host_attached);
        assert!(Arc::ptr_eq(&lease.snapshot().client.unwrap(), &client));
    }
}
