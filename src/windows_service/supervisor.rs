//! Single owner of the console agent, its pipe admission and its restart deadline.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::Instant;

/// Sentinel returned by `WTSGetActiveConsoleSessionId` when no physical
/// console session is currently attached.
const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

/// Bounded restart backoff progression for repeated Desktop agent exits.
const RESTART_BACKOFF_SCHEDULE: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

/// Minimum continuous Desktop agent uptime that resets restart backoff to 500 ms.
const BACKOFF_RESET_UPTIME: Duration = Duration::from_secs(30);

/// Converts a raw Win32 session ID into `Option<u32>`, mapping
/// [`NO_CONSOLE_SESSION`] (`0xFFFF_FFFF`) to `None`.
pub(super) fn normalize_console_session(raw_session_id: u32) -> Option<u32> {
    if raw_session_id == NO_CONSOLE_SESSION {
        None
    } else {
        Some(raw_session_id)
    }
}

/// Session notifications delivered by the service dispatcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SupervisorEvent {
    Started { active_console_session: Option<u32> },
    ConsoleConnect(u32),
    ConsoleDisconnect(u32),
    SessionLogon(u32),
    SessionLogoff(u32),
    SessionLock(u32),
    SessionUnlock(u32),
    StopRequested,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct AgentIdentity {
    pub generation: u64,
    pub session_id: u32,
    pub pid: u32,
}

pub(super) enum AgentEvent {
    Exited(AgentIdentity, Duration),
    ObserverFailed(AgentIdentity, String),
    BackoffElapsed(u64),
    CheckRetirement(u64),
}

/// The pipe listener can look up an identity but cannot publish or retire one.
#[derive(Clone, Default)]
pub(super) struct AgentAdmission(Arc<Mutex<Option<AgentIdentity>>>);

impl AgentAdmission {
    pub fn generation_for(&self, pid: u32, session_id: u32) -> Option<u64> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|id| id.pid == pid && id.session_id == session_id)
            .map(|id| id.generation)
    }
}

/// A process stays owned by the supervisor even if handing its wait handle to
/// the observer fails. Only a signaled process may yield Exited or a successful
/// terminate_and_wait.
pub(super) trait AgentPlatform {
    type Process;
    type WaitHandle;

    fn spawn_suspended(&mut self, session_id: u32) -> Result<(u32, Self::Process), String>;
    fn resume(&mut self, process: &mut Self::Process) -> Result<Self::WaitHandle, String>;
    fn observe_exit(&mut self, id: AgentIdentity, handle: Self::WaitHandle) -> Result<(), String>;
    fn terminate_and_wait(
        &mut self,
        id: AgentIdentity,
        process: &Self::Process,
        reason: &'static str,
    ) -> Result<(), String>;
    fn revoke_companions(&mut self, reason: &'static str, permanent: bool);
    fn report_started(&mut self, id: AgentIdentity);
    fn report_failure(&self, message: &str);
}

enum Phase {
    Starting,
    Running,
    Retiring { check_at: Instant },
}

struct Agent<P> {
    id: AgentIdentity,
    process: P,
    phase: Phase,
}

struct Backoff {
    generation: u64,
    started: Instant,
    delay: Duration,
}

pub(super) struct SessionSupervisor<P: AgentPlatform> {
    platform: P,
    admission: AgentAdmission,
    next_generation: u64,
    active_console_session: Option<u32>,
    locked_session: Option<u32>,
    agent: Option<Agent<P::Process>>,
    restart: Option<Backoff>,
    backoff_step: usize,
    stopping: bool,
}

impl<P: AgentPlatform> SessionSupervisor<P> {
    pub fn new(platform: P) -> Self {
        Self {
            platform,
            admission: AgentAdmission::default(),
            next_generation: 1,
            active_console_session: None,
            locked_session: None,
            agent: None,
            restart: None,
            backoff_step: 0,
            stopping: false,
        }
    }

    pub fn admission(&self) -> AgentAdmission {
        self.admission.clone()
    }

    pub fn active_console_session(&self) -> Option<u32> {
        self.active_console_session
    }

    pub fn handle_event(&mut self, event: SupervisorEvent) {
        if self.stopping {
            return;
        }
        match event {
            SupervisorEvent::Started {
                active_console_session,
            } => {
                self.change_console(
                    active_console_session.and_then(normalize_console_session),
                    "console_session_changed",
                );
            }
            SupervisorEvent::ConsoleConnect(raw) => {
                let session = normalize_console_session(raw);
                let reason = if session.is_some() {
                    "console_session_changed"
                } else {
                    "console_connect_none"
                };
                self.change_console(session, reason);
            }
            SupervisorEvent::ConsoleDisconnect(raw) => {
                if raw == NO_CONSOLE_SESSION || self.active_console_session == Some(raw) {
                    self.change_console(None, "console_disconnected");
                }
            }
            SupervisorEvent::SessionLock(sid) => {
                if let Some(sid) = normalize_console_session(sid) {
                    self.locked_session = Some(sid);
                    if self.active_console_session == Some(sid) {
                        self.ensure_agent();
                    }
                }
            }
            SupervisorEvent::SessionLogon(sid) => {
                self.unlock(sid);
                if self.active_console_session == Some(sid) {
                    self.ensure_agent();
                }
            }
            SupervisorEvent::SessionUnlock(sid) => self.unlock(sid),
            SupervisorEvent::SessionLogoff(sid) => {
                self.unlock(sid);
                // Winlogon still needs the SYSTEM agent after user logoff.
                if self.active_console_session == Some(sid) {
                    self.platform
                        .revoke_companions("console_session_logoff", false);
                }
            }
            SupervisorEvent::StopRequested => {
                self.stopping = true;
                self.restart = None;
                self.active_console_session = None;
                self.locked_session = None;
                self.platform.revoke_companions("service_stopping", true);
                let _ = self.finish_stop();
            }
        }
    }

    fn unlock(&mut self, sid: u32) {
        if self.locked_session == Some(sid) {
            self.locked_session = None;
        }
    }

    /// Shutdown gets one final bounded wait if the first attempt was uncertain.
    pub fn finish_stop(&mut self) -> Result<(), String> {
        debug_assert!(self.stopping);
        self.retire("service_stopping")
    }

    fn change_console(&mut self, session: Option<u32>, reason: &'static str) {
        if self.active_console_session != session {
            if self.active_console_session.is_some() {
                self.platform.revoke_companions(reason, false);
            }
            self.active_console_session = session;
            self.locked_session = None;
            self.restart = None;
            self.backoff_step = 0;
            if self.retire("session_transition").is_err() {
                return;
            }
        }
        self.ensure_agent();
    }

    fn ensure_agent(&mut self) {
        let Some(session_id) = self.active_console_session else {
            return;
        };
        if self.stopping || self.agent.is_some() || self.restart.is_some() {
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        if let Err(err) = self.start(generation, session_id) {
            self.recover(generation);
            self.platform.report_failure(&format!(
                "failed to start Desktop agent generation={generation} session={session_id}: {err}"
            ));
        }
    }

    fn start(&mut self, generation: u64, session_id: u32) -> Result<(), String> {
        let (pid, process) = self.platform.spawn_suspended(session_id)?;
        let id = AgentIdentity {
            generation,
            session_id,
            pid,
        };
        let agent = self.agent.insert(Agent {
            id,
            process,
            phase: Phase::Starting,
        });

        // Register before ResumeThread. A racing pipe connection waits for
        // observer attachment, never seeing a failed or half-started generation.
        let mut slot = self.admission.0.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(id);
        let result = self
            .platform
            .resume(&mut agent.process)
            .and_then(|handle| self.platform.observe_exit(id, handle));
        if let Err(err) = result {
            *slot = None;
            return Err(err);
        }
        agent.phase = Phase::Running;
        drop(slot);
        self.platform.report_started(id);
        Ok(())
    }

    fn retire(&mut self, reason: &'static str) -> Result<(), String> {
        let Some(agent) = &mut self.agent else {
            return Ok(());
        };
        *self.admission.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
        match self
            .platform
            .terminate_and_wait(agent.id, &agent.process, reason)
        {
            Ok(()) => {
                self.agent = None;
                Ok(())
            }
            Err(err) => {
                // Keep both the original process and its job. A recheck can
                // confirm retirement, but cannot launch a competing process.
                agent.phase = Phase::Retiring {
                    check_at: Instant::now() + Duration::from_secs(5),
                };
                self.platform.report_failure(&err);
                Err(err)
            }
        }
    }

    fn recover(&mut self, generation: u64) {
        if self.retire("agent_start_or_observer_failed").is_ok() {
            self.schedule_restart(generation, Duration::ZERO);
        }
    }

    fn schedule_restart(&mut self, generation: u64, ran_for: Duration) {
        if ran_for >= BACKOFF_RESET_UPTIME {
            self.backoff_step = 0;
        }
        let delay = RESTART_BACKOFF_SCHEDULE[self.backoff_step];
        self.backoff_step = (self.backoff_step + 1).min(RESTART_BACKOFF_SCHEDULE.len() - 1);
        self.restart = Some(Backoff {
            generation,
            started: Instant::now(),
            delay,
        });
    }

    /// Select on an absolute deadline: unrelated SCM events neither extend
    /// the delay nor leave a detached timer behind after a console change.
    pub async fn next_timeout(&self) -> AgentEvent {
        if let Some(restart) = &self.restart {
            tokio::time::sleep_until(restart.started + restart.delay).await;
            return AgentEvent::BackoffElapsed(restart.generation);
        }
        if let Some(agent) = &self.agent
            && let Phase::Retiring { check_at } = agent.phase
        {
            tokio::time::sleep_until(check_at).await;
            return AgentEvent::CheckRetirement(agent.id.generation);
        }
        std::future::pending().await
    }

    pub fn handle_agent_event(&mut self, event: AgentEvent) {
        if self.stopping {
            return;
        }
        match event {
            AgentEvent::BackoffElapsed(generation) => {
                if self
                    .restart
                    .as_ref()
                    .is_some_and(|r| r.generation == generation)
                {
                    self.restart = None;
                    self.ensure_agent();
                }
            }
            AgentEvent::Exited(id, ran_for) => {
                let Some(agent) = &self.agent else {
                    return;
                };
                if agent.id != id {
                    return;
                }
                let running = matches!(agent.phase, Phase::Running);
                *self.admission.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.agent = None;
                if running {
                    self.schedule_restart(id.generation, ran_for);
                } else {
                    self.after_retirement(id);
                }
            }
            AgentEvent::ObserverFailed(id, err) => {
                if self
                    .agent
                    .as_ref()
                    .is_some_and(|agent| agent.id == id && matches!(agent.phase, Phase::Running))
                {
                    self.recover(id.generation);
                    self.platform.report_failure(&err);
                }
            }
            AgentEvent::CheckRetirement(generation) => {
                let Some(agent) = &self.agent else {
                    return;
                };
                let id = agent.id;
                if id.generation == generation
                    && matches!(agent.phase, Phase::Retiring { .. })
                    && self.retire("confirm_retirement").is_ok()
                {
                    self.after_retirement(id);
                }
            }
        }
    }

    fn after_retirement(&mut self, id: AgentIdentity) {
        if self.active_console_session == Some(id.session_id) {
            self.schedule_restart(id.generation, Duration::ZERO);
        } else {
            self.ensure_agent();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentEvent::*, SupervisorEvent::*, *};

    // Reuse a PID for every generation. Only the original process handle
    // distinguishes live children in the fake, just as on Windows.
    const PID: u32 = 404;

    #[derive(PartialEq)]
    enum Failure {
        Spawn,
        Resume,
        Observer,
    }

    #[derive(Default)]
    struct Platform {
        fail_once: Option<Failure>,
        uncertain: bool,
        launches: usize,
        live_handle: Option<usize>,
        observed: Option<AgentIdentity>,
        committed: Option<AgentIdentity>,
        retirements: usize,
        revocations: Vec<(&'static str, bool)>,
    }

    impl AgentPlatform for Platform {
        type Process = usize;
        type WaitHandle = usize;

        fn spawn_suspended(&mut self, _: u32) -> Result<(u32, usize), String> {
            assert!(self.live_handle.is_none(), "competing desktop agents");
            self.launches += 1;
            if self.fail_once == Some(Failure::Spawn) {
                self.fail_once = None;
                return Err("create failed".into());
            }
            self.live_handle = Some(self.launches);
            Ok((PID, self.launches))
        }

        fn resume(&mut self, process: &mut usize) -> Result<usize, String> {
            assert_eq!(self.live_handle, Some(*process));
            if self.fail_once == Some(Failure::Resume) {
                self.fail_once = None;
                return Err("resume failed".into());
            }
            Ok(*process)
        }

        fn observe_exit(&mut self, id: AgentIdentity, handle: usize) -> Result<(), String> {
            assert_eq!(self.live_handle, Some(handle));
            if self.fail_once == Some(Failure::Observer) {
                self.fail_once = None;
                return Err("waiter thread unavailable".into());
            }
            self.observed = Some(id);
            Ok(())
        }

        fn terminate_and_wait(
            &mut self,
            _: AgentIdentity,
            process: &usize,
            _: &'static str,
        ) -> Result<(), String> {
            assert_eq!(self.live_handle, Some(*process));
            if self.uncertain {
                return Err("wait timed out".into());
            }
            self.retirements += 1;
            self.live_handle = None;
            self.observed = None;
            Ok(())
        }

        fn revoke_companions(&mut self, reason: &'static str, permanent: bool) {
            self.revocations.push((reason, permanent));
        }

        fn report_started(&mut self, id: AgentIdentity) {
            assert_eq!(self.observed, Some(id), "committed without a waiter");
            self.committed = Some(id);
        }

        fn report_failure(&self, _: &str) {}
    }

    type Supervisor = SessionSupervisor<Platform>;

    fn start(platform: Platform) -> Supervisor {
        let mut sup = Supervisor::new(platform);
        sup.handle_event(Started {
            active_console_session: Some(1),
        });
        sup
    }

    fn running(sup: &Supervisor) -> AgentIdentity {
        let agent = sup.agent.as_ref().expect("tracked process");
        assert!(matches!(agent.phase, Phase::Running));
        assert_eq!(sup.platform.observed, Some(agent.id));
        assert_eq!(sup.platform.committed, Some(agent.id));
        assert_eq!(sup.active_console_session(), Some(agent.id.session_id));
        assert_eq!(
            sup.admission().generation_for(PID, agent.id.session_id),
            Some(agent.id.generation)
        );
        assert!(sup.restart.is_none());
        agent.id
    }

    fn crash(sup: &mut Supervisor, uptime: Duration) -> AgentIdentity {
        let id = running(sup);
        sup.platform.live_handle = None;
        sup.platform.observed = None;
        sup.handle_agent_event(Exited(id, uptime));
        assert!(sup.agent.is_none());
        assert_eq!(sup.admission().generation_for(PID, id.session_id), None);
        id
    }

    #[tokio::test]
    async fn waiter_creation_failure_retires_before_retry_and_observed_successor() {
        let mut sup = start(Platform {
            fail_once: Some(Failure::Observer),
            ..Platform::default()
        });
        assert_eq!(sup.platform.committed, None);
        assert_eq!(sup.platform.retirements, 1);
        assert!(sup.platform.live_handle.is_none());
        assert!(sup.agent.is_none());
        assert_eq!(sup.admission().generation_for(PID, 1), None);
        let retry = sup.restart.as_ref().expect("retry after confirmed exit");
        assert_eq!(retry.delay, Duration::from_millis(500));
        let failed = retry.generation;

        let timer = tokio::time::timeout(Duration::from_secs(3), sup.next_timeout())
            .await
            .expect("restart timer");
        sup.handle_agent_event(timer);
        let healthy = running(&sup);
        assert!(healthy.generation > failed);
        assert_eq!(sup.platform.launches, 2);

        crash(&mut sup, Duration::from_secs(1));
        assert_eq!(sup.restart.unwrap().delay, Duration::from_secs(1));
    }

    #[test]
    fn uncertain_retirement_keeps_original_handle_and_blocks_all_replacement() {
        let mut sup = start(Platform {
            fail_once: Some(Failure::Observer),
            uncertain: true,
            ..Platform::default()
        });
        let agent = sup.agent.as_ref().unwrap();
        assert!(matches!(agent.phase, Phase::Retiring { .. }));
        let id = agent.id;
        let handle = agent.process;
        assert!(sup.restart.is_none());
        assert_eq!(sup.admission().generation_for(PID, 1), None);
        sup.handle_event(ConsoleConnect(1));
        sup.handle_event(SessionLogon(1));
        sup.handle_event(SessionLock(1));
        sup.handle_agent_event(BackoffElapsed(id.generation));
        sup.handle_agent_event(CheckRetirement(id.generation));
        assert_eq!(sup.platform.live_handle, Some(handle));
        assert_eq!(sup.platform.launches, 1);
        assert_eq!(sup.platform.committed, None);
        assert!(sup.restart.is_none());

        sup.platform.uncertain = false;
        sup.handle_agent_event(CheckRetirement(id.generation));
        assert_eq!(sup.platform.retirements, 1);
        assert_eq!(sup.platform.launches, 1);
        assert_eq!(
            sup.restart.as_ref().unwrap().delay,
            Duration::from_millis(500)
        );
        sup.handle_agent_event(BackoffElapsed(id.generation));
        assert_ne!(running(&sup), id);
    }

    #[test]
    fn failed_creation_and_failed_resume_retry_only_after_cleanup() {
        for failure in [Failure::Spawn, Failure::Resume] {
            let created = failure == Failure::Resume;
            let mut sup = start(Platform {
                fail_once: Some(failure),
                ..Platform::default()
            });
            assert_eq!(sup.platform.retirements, if created { 1 } else { 0 });
            assert_eq!(sup.platform.committed, None);
            assert_eq!(sup.admission().generation_for(PID, 1), None);
            let timer = sup.restart.as_ref().unwrap().generation;
            sup.handle_agent_event(BackoffElapsed(timer));
            running(&sup);
        }
    }

    #[test]
    fn failed_wait_is_not_proof_of_exit() {
        let mut sup = start(Platform::default());
        let id = running(&sup);
        sup.platform.uncertain = true;
        sup.handle_agent_event(ObserverFailed(id, "wait failed".into()));
        assert!(sup.restart.is_none());
        assert_eq!(sup.admission().generation_for(PID, 1), None);
        assert!(sup.platform.live_handle.is_some());
        sup.handle_event(StopRequested);
        assert!(sup.finish_stop().is_err());
        sup.platform.uncertain = false;
        sup.finish_stop().unwrap();
        assert!(sup.platform.live_handle.is_none());
        assert!(sup.restart.is_none());
    }

    #[test]
    fn stale_events_cannot_retire_a_reused_pid_or_bypass_a_later_backoff() {
        let mut sup = start(Platform::default());
        let old = crash(&mut sup, Duration::ZERO);
        sup.handle_agent_event(BackoffElapsed(old.generation));
        let current = running(&sup);
        assert_eq!(old.pid, current.pid);
        assert_ne!(old.generation, current.generation);
        for event in [
            Exited(old, Duration::ZERO),
            ObserverFailed(old, "late failure".into()),
            BackoffElapsed(old.generation),
            CheckRetirement(old.generation),
            Exited(AgentIdentity { pid: 99, ..current }, Duration::ZERO),
            Exited(
                AgentIdentity {
                    session_id: 2,
                    ..current
                },
                Duration::ZERO,
            ),
        ] {
            sup.handle_agent_event(event);
            assert_eq!(running(&sup), current);
        }
        crash(&mut sup, Duration::ZERO);
        sup.handle_agent_event(BackoffElapsed(old.generation));
        assert_eq!(sup.platform.launches, 2);
        assert_eq!(sup.restart.as_ref().unwrap().generation, current.generation);
        sup.handle_agent_event(BackoffElapsed(current.generation));
        assert!(running(&sup).generation > current.generation);
    }

    #[test]
    fn login_lock_and_logoff_keep_the_unattended_agent_alive() {
        let mut sup = start(Platform::default());
        let pre_login = running(&sup);
        sup.handle_event(SessionLogon(1));
        sup.handle_event(SessionLock(1));
        assert_eq!(sup.locked_session, Some(1));
        assert_eq!(running(&sup), pre_login);
        sup.handle_event(SessionUnlock(1));
        assert_eq!(sup.locked_session, None);
        sup.handle_event(SessionLogoff(9));
        assert!(sup.platform.revocations.is_empty());
        sup.handle_event(SessionLock(1));
        sup.handle_event(SessionLogoff(1));
        assert_eq!(sup.locked_session, None);
        assert_eq!(
            sup.platform.revocations,
            [("console_session_logoff", false)]
        );
        assert_eq!(running(&sup), pre_login);
        assert_eq!(sup.platform.launches, 1);
    }

    #[test]
    fn migration_waits_for_confirmed_exit_and_uses_the_latest_console() {
        let mut sup = start(Platform::default());
        let old = running(&sup);
        sup.platform.uncertain = true;
        sup.handle_event(ConsoleConnect(2));
        assert_eq!(sup.admission().generation_for(PID, 1), None);
        assert_eq!(
            sup.platform.revocations,
            [("console_session_changed", false)]
        );
        sup.handle_event(ConsoleConnect(3));
        assert!(sup.restart.is_none());
        assert_eq!(sup.platform.launches, 1);

        // A late signal from the old waiter resolves the uncertain termination.
        sup.platform.live_handle = None;
        sup.handle_agent_event(Exited(old, Duration::ZERO));
        assert_eq!(running(&sup).session_id, 3);
        sup.platform.uncertain = false;
        sup.handle_event(ConsoleConnect(4));
        assert_eq!(sup.platform.retirements, 1);
        assert_eq!(running(&sup).session_id, 4);
    }

    #[test]
    fn disconnect_and_console_change_cancel_obsolete_restarts() {
        let mut sup = Supervisor::new(Platform::default());
        sup.handle_event(Started {
            active_console_session: Some(NO_CONSOLE_SESSION),
        });
        sup.handle_event(ConsoleConnect(NO_CONSOLE_SESSION));
        assert_eq!(sup.active_console_session(), None);
        assert_eq!(sup.platform.launches, 0);
        sup.handle_event(ConsoleConnect(1));
        sup.handle_event(ConsoleDisconnect(99));
        assert_eq!(running(&sup).session_id, 1);
        sup.handle_event(ConsoleDisconnect(1));
        assert_eq!(sup.platform.revocations, [("console_disconnected", false)]);
        assert!(sup.platform.live_handle.is_none());
        assert_eq!(sup.active_console_session(), None);
        sup.handle_event(ConsoleConnect(2));
        let old = crash(&mut sup, Duration::ZERO);
        sup.handle_event(ConsoleConnect(3));
        sup.handle_agent_event(BackoffElapsed(old.generation));
        assert_eq!(running(&sup).session_id, 3);
        crash(&mut sup, Duration::ZERO);
        assert_eq!(sup.restart.unwrap().delay, Duration::from_millis(500));
    }

    #[test]
    fn backoff_caps_at_five_seconds_and_resets_at_exactly_thirty_seconds() {
        let mut sup = start(Platform::default());
        for millis in [500, 1000, 2000, 5000, 5000] {
            let id = crash(&mut sup, Duration::from_millis(29_999));
            sup.handle_event(SessionLock(1));
            sup.handle_event(SessionLogon(1));
            let retry = sup.restart.as_ref().unwrap();
            assert_eq!(retry.delay, Duration::from_millis(millis));
            assert_eq!(retry.generation, id.generation);
            sup.handle_agent_event(BackoffElapsed(id.generation));
        }
        crash(&mut sup, Duration::from_secs(30));
        assert_eq!(sup.restart.unwrap().delay, Duration::from_millis(500));
    }

    #[test]
    fn stop_retires_the_live_agent_or_cancels_the_pending_restart() {
        for in_backoff in [false, true] {
            let mut sup = start(Platform::default());
            let id = running(&sup);
            if in_backoff {
                crash(&mut sup, Duration::ZERO);
            }
            sup.handle_event(StopRequested);
            assert_eq!(sup.platform.revocations, [("service_stopping", true)]);
            assert_eq!(sup.active_console_session(), None);
            assert!(sup.platform.live_handle.is_none());
            assert_eq!(sup.admission().generation_for(PID, 1), None);
            sup.handle_agent_event(Exited(id, Duration::ZERO));
            sup.handle_agent_event(BackoffElapsed(id.generation));
            sup.handle_event(ConsoleConnect(2));
            assert_eq!(sup.platform.launches, 1);
            assert!(sup.agent.is_none());
            assert!(sup.restart.is_none());
        }
    }
}
