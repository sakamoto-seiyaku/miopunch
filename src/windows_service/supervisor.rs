//! Deterministic pure-Rust console session supervisor state machine.
//!
//! Driven by SCM `SERVICE_CONTROL_SESSIONCHANGE` events and generation-tagged
//! Desktop agent exits / restart timers, returning ordered
//! [`SupervisorCommand`] actions for the platform runtime to execute.

use std::time::Duration;

/// Sentinel returned by `WTSGetActiveConsoleSessionId` when no physical
/// console session is currently attached.
pub const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

/// Bounded restart backoff progression for repeated Desktop agent exits.
pub const RESTART_BACKOFF_SCHEDULE: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

/// Minimum continuous Desktop agent uptime that resets restart backoff to 500 ms.
pub const BACKOFF_RESET_UPTIME: Duration = Duration::from_secs(30);

/// Converts a raw Win32 session ID into `Option<u32>`, mapping
/// [`NO_CONSOLE_SESSION`] (`0xFFFF_FFFF`) to `None`.
pub fn normalize_console_session(raw_session_id: u32) -> Option<u32> {
    if raw_session_id == NO_CONSOLE_SESSION {
        None
    } else {
        Some(raw_session_id)
    }
}

/// Inputs feeding [`SessionSupervisor`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SupervisorEvent {
    Started {
        active_console_session: Option<u32>,
    },
    ConsoleConnect(u32),
    ConsoleDisconnect(u32),
    SessionLogon(u32),
    SessionLogoff(u32),
    SessionLock(u32),
    SessionUnlock(u32),
    AgentExited {
        generation: u64,
        session_id: u32,
        pid: u32,
        exit_code: u32,
        ran_for: Duration,
    },
    BackoffElapsed {
        generation: u64,
    },
    StopRequested,
}

/// Ordered side effects emitted by [`SessionSupervisor`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SupervisorCommand {
    /// Immediately cancels all live `UserCompanion` pipe connections and drops their leases.
    RevokeUserCompanions {
        reason: &'static str,
    },
    /// Spawns a Session N `SYSTEM` Desktop agent tagged with a monotonic `generation`.
    SpawnAgent {
        generation: u64,
        session_id: u32,
    },
    /// Terminates and awaits exit of the tracked Desktop agent identified by `generation`.
    TerminateAgent {
        generation: u64,
        pid: u32,
    },
    /// Schedules a generation-tagged restart timer after an unexpected agent exit.
    ScheduleRestart {
        generation: u64,
        session_id: u32,
        delay: Duration,
    },
    UpdateActiveConsoleSession(Option<u32>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RunningAgent {
    generation: u64,
    session_id: u32,
    pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingRestart {
    generation: u64,
    session_id: u32,
}

/// Pure deterministic supervisor for the Session N `SYSTEM` Desktop agent.
#[derive(Clone, Debug)]
pub struct SessionSupervisor {
    next_generation: u64,
    active_console_session: Option<u32>,
    running_agent: Option<RunningAgent>,
    pending_restart: Option<PendingRestart>,
    locked_session: Option<u32>,
    backoff_step: usize,
    stopping: bool,
}

impl Default for SessionSupervisor {
    fn default() -> Self {
        Self {
            next_generation: 1,
            active_console_session: None,
            running_agent: None,
            pending_restart: None,
            locked_session: None,
            backoff_step: 0,
            stopping: false,
        }
    }
}

impl SessionSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_console_session(&self) -> Option<u32> {
        self.active_console_session
    }

    pub fn running_agent_pid(&self) -> Option<u32> {
        self.running_agent.and_then(|agent| agent.pid)
    }

    pub fn running_agent_session(&self) -> Option<u32> {
        self.running_agent.map(|agent| agent.session_id)
    }

    pub fn running_agent_generation(&self) -> Option<u64> {
        self.running_agent.map(|agent| agent.generation)
    }

    pub fn locked_session(&self) -> Option<u32> {
        self.locked_session
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping
    }

    fn alloc_generation(&mut self) -> u64 {
        let current = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        current
    }

    /// Processes a [`SupervisorEvent`] and returns ordered commands to run.
    pub fn handle_event(&mut self, event: SupervisorEvent) -> Vec<SupervisorCommand> {
        match event {
            SupervisorEvent::Started {
                active_console_session,
            } => self.on_started(active_console_session),
            SupervisorEvent::ConsoleConnect(raw_sid) => self.on_console_connect(raw_sid),
            SupervisorEvent::ConsoleDisconnect(raw_sid) => self.on_console_disconnect(raw_sid),
            SupervisorEvent::SessionLogon(raw_sid) => self.on_session_logon(raw_sid),
            SupervisorEvent::SessionLogoff(raw_sid) => self.on_session_logoff(raw_sid),
            SupervisorEvent::SessionLock(raw_sid) => self.on_session_lock(raw_sid),
            SupervisorEvent::SessionUnlock(raw_sid) => self.on_session_unlock(raw_sid),
            SupervisorEvent::AgentExited {
                generation,
                session_id,
                pid,
                exit_code: _,
                ran_for,
            } => self.on_agent_exited(generation, session_id, pid, ran_for),
            SupervisorEvent::BackoffElapsed { generation } => self.on_backoff_elapsed(generation),
            SupervisorEvent::StopRequested => self.on_stop_requested(),
        }
    }

    /// Records the OS process ID after executing [`SupervisorCommand::SpawnAgent`].
    ///
    /// If the active console session changed, generation advanced, or shutdown
    /// began while the spawn was in flight, immediately returns
    /// [`SupervisorCommand::TerminateAgent`].
    pub fn record_agent_started(
        &mut self,
        generation: u64,
        session_id: u32,
        pid: u32,
    ) -> Vec<SupervisorCommand> {
        if self.stopping || self.active_console_session != Some(session_id) {
            return vec![SupervisorCommand::TerminateAgent { generation, pid }];
        }
        match self.running_agent {
            Some(agent)
                if agent.generation == generation
                    && agent.session_id == session_id
                    && agent.pid.is_none() =>
            {
                self.running_agent = Some(RunningAgent {
                    generation,
                    session_id,
                    pid: Some(pid),
                });
                Vec::new()
            }
            Some(agent)
                if agent.generation == generation
                    && agent.session_id == session_id
                    && agent.pid == Some(pid) =>
            {
                Vec::new()
            }
            _ => vec![SupervisorCommand::TerminateAgent { generation, pid }],
        }
    }

    /// Records a failed `SpawnAgent` attempt and schedules a bounded retry if
    /// `generation` and `session_id` are still current and the supervisor is not stopping.
    pub fn record_agent_spawn_failed(
        &mut self,
        generation: u64,
        session_id: u32,
    ) -> Vec<SupervisorCommand> {
        let matches = self.running_agent.is_some_and(|agent| {
            agent.generation == generation && agent.session_id == session_id && agent.pid.is_none()
        });
        if !matches {
            return Vec::new();
        }
        self.running_agent = None;
        if self.stopping || self.active_console_session != Some(session_id) {
            return Vec::new();
        }
        let delay = self.next_backoff_delay(Duration::ZERO);
        let timer_gen = self.alloc_generation();
        self.pending_restart = Some(PendingRestart {
            generation: timer_gen,
            session_id,
        });
        vec![SupervisorCommand::ScheduleRestart {
            generation: timer_gen,
            session_id,
            delay,
        }]
    }

    fn on_started(&mut self, active_console_session: Option<u32>) -> Vec<SupervisorCommand> {
        let session = active_console_session.and_then(normalize_console_session);
        self.stopping = false;
        self.active_console_session = session;
        self.pending_restart = None;
        self.backoff_step = 0;

        let mut cmds = vec![SupervisorCommand::UpdateActiveConsoleSession(session)];
        if let Some(sid) = session {
            let generation = self.alloc_generation();
            self.running_agent = Some(RunningAgent {
                generation,
                session_id: sid,
                pid: None,
            });
            // Startup display/audio recovery runs inside the Session N SYSTEM
            // Desktop agent (not Session 0) as soon as it boots.
            cmds.push(SupervisorCommand::SpawnAgent {
                generation,
                session_id: sid,
            });
        }
        cmds
    }

    fn on_console_connect(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        let Some(sid) = normalize_console_session(raw_sid) else {
            return self.clear_active_console_session("console_connect_none");
        };

        if self.active_console_session == Some(sid) {
            if self.running_agent.is_none() && self.pending_restart.is_none() {
                let generation = self.alloc_generation();
                self.running_agent = Some(RunningAgent {
                    generation,
                    session_id: sid,
                    pid: None,
                });
                return vec![SupervisorCommand::SpawnAgent {
                    generation,
                    session_id: sid,
                }];
            }
            return Vec::new();
        }

        let had_previous = self.active_console_session.is_some();
        self.active_console_session = Some(sid);
        self.pending_restart = None;
        self.backoff_step = 0;
        self.locked_session = None;

        let mut cmds = Vec::new();
        if had_previous {
            cmds.push(SupervisorCommand::RevokeUserCompanions {
                reason: "console_session_changed",
            });
        }
        cmds.push(SupervisorCommand::UpdateActiveConsoleSession(Some(sid)));
        if let Some(old_agent) = self.running_agent.take()
            && let Some(pid) = old_agent.pid
        {
            cmds.push(SupervisorCommand::TerminateAgent {
                generation: old_agent.generation,
                pid,
            });
        }
        let generation = self.alloc_generation();
        self.running_agent = Some(RunningAgent {
            generation,
            session_id: sid,
            pid: None,
        });
        cmds.push(SupervisorCommand::SpawnAgent {
            generation,
            session_id: sid,
        });
        cmds
    }

    fn on_console_disconnect(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        if raw_sid == NO_CONSOLE_SESSION || self.active_console_session == Some(raw_sid) {
            return self.clear_active_console_session("console_disconnected");
        }
        Vec::new()
    }

    fn clear_active_console_session(&mut self, reason: &'static str) -> Vec<SupervisorCommand> {
        let had_session = self.active_console_session.is_some();
        self.active_console_session = None;
        self.pending_restart = None;
        self.locked_session = None;

        let mut cmds = Vec::new();
        if had_session {
            cmds.push(SupervisorCommand::RevokeUserCompanions { reason });
            cmds.push(SupervisorCommand::UpdateActiveConsoleSession(None));
        }
        if let Some(agent) = self.running_agent.take()
            && let Some(pid) = agent.pid
        {
            cmds.push(SupervisorCommand::TerminateAgent {
                generation: agent.generation,
                pid,
            });
        }
        cmds
    }

    fn on_session_logon(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        let Some(sid) = normalize_console_session(raw_sid) else {
            return Vec::new();
        };
        if self.locked_session == Some(sid) {
            self.locked_session = None;
        }
        // Keep an already-running pre-login SYSTEM agent uninterrupted across logon.
        if self.active_console_session == Some(sid)
            && self.running_agent.is_none()
            && self.pending_restart.is_none()
        {
            let generation = self.alloc_generation();
            self.running_agent = Some(RunningAgent {
                generation,
                session_id: sid,
                pid: None,
            });
            return vec![SupervisorCommand::SpawnAgent {
                generation,
                session_id: sid,
            }];
        }
        Vec::new()
    }

    fn on_session_logoff(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        let Some(sid) = normalize_console_session(raw_sid) else {
            return Vec::new();
        };
        if self.locked_session == Some(sid) {
            self.locked_session = None;
        }
        // Revoke active UserCompanion connections/leases for the logged-off console
        // session while retaining the SYSTEM Desktop agent for Winlogon access.
        if self.active_console_session == Some(sid) {
            return vec![SupervisorCommand::RevokeUserCompanions {
                reason: "console_session_logoff",
            }];
        }
        Vec::new()
    }

    fn on_session_lock(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        let Some(sid) = normalize_console_session(raw_sid) else {
            return Vec::new();
        };
        self.locked_session = Some(sid);
        if self.active_console_session == Some(sid)
            && self.running_agent.is_none()
            && self.pending_restart.is_none()
        {
            let generation = self.alloc_generation();
            self.running_agent = Some(RunningAgent {
                generation,
                session_id: sid,
                pid: None,
            });
            return vec![SupervisorCommand::SpawnAgent {
                generation,
                session_id: sid,
            }];
        }
        Vec::new()
    }

    fn on_session_unlock(&mut self, raw_sid: u32) -> Vec<SupervisorCommand> {
        if let Some(sid) = normalize_console_session(raw_sid)
            && self.locked_session == Some(sid)
        {
            self.locked_session = None;
        }
        Vec::new()
    }

    fn on_agent_exited(
        &mut self,
        generation: u64,
        session_id: u32,
        pid: u32,
        ran_for: Duration,
    ) -> Vec<SupervisorCommand> {
        let matches_current = self.running_agent.is_some_and(|agent| {
            agent.generation == generation
                && agent.session_id == session_id
                && (agent.pid == Some(pid) || agent.pid.is_none())
        });
        if !matches_current {
            return Vec::new();
        }
        self.running_agent = None;

        if self.stopping || self.active_console_session != Some(session_id) {
            return Vec::new();
        }

        let delay = self.next_backoff_delay(ran_for);
        let timer_gen = self.alloc_generation();
        self.pending_restart = Some(PendingRestart {
            generation: timer_gen,
            session_id,
        });
        vec![SupervisorCommand::ScheduleRestart {
            generation: timer_gen,
            session_id,
            delay,
        }]
    }

    fn on_backoff_elapsed(&mut self, generation: u64) -> Vec<SupervisorCommand> {
        if self.stopping {
            return Vec::new();
        }
        let Some(pending) = self.pending_restart else {
            return Vec::new();
        };
        if pending.generation != generation {
            return Vec::new();
        }
        self.pending_restart = None;
        if self.active_console_session == Some(pending.session_id) && self.running_agent.is_none() {
            let spawn_gen = self.alloc_generation();
            self.running_agent = Some(RunningAgent {
                generation: spawn_gen,
                session_id: pending.session_id,
                pid: None,
            });
            return vec![SupervisorCommand::SpawnAgent {
                generation: spawn_gen,
                session_id: pending.session_id,
            }];
        }
        Vec::new()
    }

    fn on_stop_requested(&mut self) -> Vec<SupervisorCommand> {
        self.stopping = true;
        self.pending_restart = None;
        self.locked_session = None;
        let had_session = self.active_console_session.take().is_some();

        let mut cmds = vec![SupervisorCommand::RevokeUserCompanions {
            reason: "service_stopping",
        }];
        if let Some(agent) = self.running_agent.take()
            && let Some(pid) = agent.pid
        {
            cmds.push(SupervisorCommand::TerminateAgent {
                generation: agent.generation,
                pid,
            });
        }
        if had_session {
            cmds.push(SupervisorCommand::UpdateActiveConsoleSession(None));
        }
        cmds
    }

    fn next_backoff_delay(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= BACKOFF_RESET_UPTIME {
            self.backoff_step = 0;
        }
        let idx = self.backoff_step.min(RESTART_BACKOFF_SCHEDULE.len() - 1);
        let delay = RESTART_BACKOFF_SCHEDULE[idx];
        self.backoff_step = (idx + 1).min(RESTART_BACKOFF_SCHEDULE.len() - 1);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_spawns_generation_tagged_agent_without_session0_recovery() {
        let mut sup = SessionSupervisor::new();
        let cmds = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });
        assert_eq!(
            cmds,
            vec![
                SupervisorCommand::UpdateActiveConsoleSession(Some(1)),
                SupervisorCommand::SpawnAgent {
                    generation: 1,
                    session_id: 1,
                },
            ]
        );
        assert_eq!(sup.active_console_session(), Some(1));
        assert_eq!(sup.running_agent_generation(), Some(1));
        assert!(sup.record_agent_started(1, 1, 1001).is_empty());
        assert_eq!(sup.running_agent_pid(), Some(1001));
    }

    #[test]
    fn startup_handles_no_console_session_sentinel_cleanly() {
        let mut sup = SessionSupervisor::new();
        let cmds = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(NO_CONSOLE_SESSION),
        });
        assert_eq!(
            cmds,
            vec![SupervisorCommand::UpdateActiveConsoleSession(None)]
        );
        assert_eq!(sup.active_console_session(), None);
        assert_eq!(sup.running_agent_session(), None);

        assert!(
            sup.handle_event(SupervisorEvent::ConsoleConnect(NO_CONSOLE_SESSION))
                .is_empty()
        );
    }

    #[test]
    fn console_session_migration_revokes_companions_terminates_old_and_ignores_stale_generation() {
        let mut sup = SessionSupervisor::new();
        let _ = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });
        assert!(sup.record_agent_started(1, 1, 2001).is_empty());

        let cmds = sup.handle_event(SupervisorEvent::ConsoleConnect(2));
        assert_eq!(
            cmds,
            vec![
                SupervisorCommand::RevokeUserCompanions {
                    reason: "console_session_changed",
                },
                SupervisorCommand::UpdateActiveConsoleSession(Some(2)),
                SupervisorCommand::TerminateAgent {
                    generation: 1,
                    pid: 2001,
                },
                SupervisorCommand::SpawnAgent {
                    generation: 2,
                    session_id: 2,
                },
            ]
        );
        assert!(sup.record_agent_started(2, 2, 2002).is_empty());

        // Stale exit for generation 1 (even if PID were reused!) is strictly ignored.
        let stale = sup.handle_event(SupervisorEvent::AgentExited {
            generation: 1,
            session_id: 2,
            pid: 2002,
            exit_code: 1,
            ran_for: Duration::from_secs(1),
        });
        assert!(stale.is_empty());
        assert_eq!(sup.running_agent_pid(), Some(2002));
        assert_eq!(sup.running_agent_generation(), Some(2));
    }

    #[test]
    fn logoff_revokes_user_companions_while_keeping_system_agent_alive_for_winlogon() {
        let mut sup = SessionSupervisor::new();
        let _ = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });
        assert!(sup.record_agent_started(1, 1, 3001).is_empty());

        assert!(sup.handle_event(SupervisorEvent::SessionLogon(1)).is_empty());
        assert!(sup.handle_event(SupervisorEvent::SessionLock(1)).is_empty());
        assert_eq!(sup.locked_session(), Some(1));
        assert!(sup.handle_event(SupervisorEvent::SessionUnlock(1)).is_empty());
        assert_eq!(sup.locked_session(), None);

        // Logoff on active console session revokes UserCompanion leases, keeps SYSTEM agent running.
        assert_eq!(
            sup.handle_event(SupervisorEvent::SessionLogoff(1)),
            vec![SupervisorCommand::RevokeUserCompanions {
                reason: "console_session_logoff",
            }]
        );
        assert_eq!(sup.running_agent_pid(), Some(3001));

        // Logoff on an unrelated session does nothing.
        assert!(sup.handle_event(SupervisorEvent::SessionLogoff(9)).is_empty());
    }

    #[test]
    fn console_disconnect_revokes_companions_terminates_agent_and_reconnect_respawns() {
        let mut sup = SessionSupervisor::new();
        let _ = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });
        assert!(sup.record_agent_started(1, 1, 4001).is_empty());

        assert!(
            sup.handle_event(SupervisorEvent::ConsoleDisconnect(99))
                .is_empty()
        );

        let disc = sup.handle_event(SupervisorEvent::ConsoleDisconnect(1));
        assert_eq!(
            disc,
            vec![
                SupervisorCommand::RevokeUserCompanions {
                    reason: "console_disconnected",
                },
                SupervisorCommand::UpdateActiveConsoleSession(None),
                SupervisorCommand::TerminateAgent {
                    generation: 1,
                    pid: 4001,
                },
            ]
        );
        assert_eq!(sup.active_console_session(), None);

        let reconn = sup.handle_event(SupervisorEvent::ConsoleConnect(3));
        assert_eq!(
            reconn,
            vec![
                SupervisorCommand::UpdateActiveConsoleSession(Some(3)),
                SupervisorCommand::SpawnAgent {
                    generation: 2,
                    session_id: 3,
                },
            ]
        );
    }

    #[test]
    fn bounded_backoff_generation_gating_and_thirty_second_reset() {
        let mut sup = SessionSupervisor::new();
        let _ = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });

        let expected = [
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_secs(5),
        ];

        let mut current_gen = 1u64;
        for (i, &delay) in expected.iter().enumerate() {
            let pid = 5000 + i as u32;
            assert!(sup.record_agent_started(current_gen, 1, pid).is_empty());
            let exited = sup.handle_event(SupervisorEvent::AgentExited {
                generation: current_gen,
                session_id: 1,
                pid,
                exit_code: 1,
                ran_for: Duration::from_secs(3),
            });
            let timer_gen = current_gen + 1;
            assert_eq!(
                exited,
                vec![SupervisorCommand::ScheduleRestart {
                    generation: timer_gen,
                    session_id: 1,
                    delay,
                }]
            );

            // Stale timer generation MUST be ignored.
            assert!(
                sup.handle_event(SupervisorEvent::BackoffElapsed {
                    generation: timer_gen - 1,
                })
                .is_empty()
            );

            let elapsed = sup.handle_event(SupervisorEvent::BackoffElapsed {
                generation: timer_gen,
            });
            current_gen = timer_gen + 1;
            assert_eq!(
                elapsed,
                vec![SupervisorCommand::SpawnAgent {
                    generation: current_gen,
                    session_id: 1,
                }]
            );
        }

        // Running >= 30s resets backoff to 500ms.
        assert!(sup.record_agent_started(current_gen, 1, 6000).is_empty());
        let exited = sup.handle_event(SupervisorEvent::AgentExited {
            generation: current_gen,
            session_id: 1,
            pid: 6000,
            exit_code: 1,
            ran_for: Duration::from_secs(30),
        });
        assert_eq!(
            exited,
            vec![SupervisorCommand::ScheduleRestart {
                generation: current_gen + 1,
                session_id: 1,
                delay: Duration::from_millis(500),
            }]
        );
    }

    #[test]
    fn stop_requested_revokes_companions_terminates_agent_and_suppresses_restarts() {
        let mut sup = SessionSupervisor::new();
        let _ = sup.handle_event(SupervisorEvent::Started {
            active_console_session: Some(1),
        });
        assert!(sup.record_agent_started(1, 1, 7001).is_empty());

        let stop = sup.handle_event(SupervisorEvent::StopRequested);
        assert_eq!(
            stop,
            vec![
                SupervisorCommand::RevokeUserCompanions {
                    reason: "service_stopping",
                },
                SupervisorCommand::TerminateAgent {
                    generation: 1,
                    pid: 7001,
                },
                SupervisorCommand::UpdateActiveConsoleSession(None),
            ]
        );
        assert!(sup.is_stopping());
        assert!(sup.handle_event(SupervisorEvent::ConsoleConnect(2)).is_empty());
        assert!(
            sup.handle_event(SupervisorEvent::BackoffElapsed { generation: 99 })
                .is_empty()
        );

        // Late in-flight spawn completion after StopRequested gets immediately terminated.
        assert_eq!(
            sup.record_agent_started(2, 1, 7002),
            vec![SupervisorCommand::TerminateAgent {
                generation: 2,
                pid: 7002,
            }]
        );
    }
}
