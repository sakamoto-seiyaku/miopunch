//! Reconcile one authority's inventory at a time. Always inventory again on
//! retry: the failed operation (or another administrator) may have made progress.

use std::{collections::BTreeMap, fmt, path::PathBuf};

use crate::windows_service::ServiceConfig;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallScope {
    Machine,
    User,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallOperation {
    Install,
    Repair,
    Uninstall,
}

impl InstallOperation {
    pub fn plan(self, desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
        match self {
            Self::Install => plan_install(desired, actual),
            Self::Repair => plan_repair(desired, actual),
            Self::Uninstall => plan_uninstall(desired, actual),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallationSpec {
    pub config: ServiceConfig,
    pub executable: PathBuf,
    pub display_name: String,
    pub companion_autostart: bool,
    pub share_entry: bool,
}

impl InstallationSpec {
    pub fn new(config: ServiceConfig, executable: PathBuf) -> Self {
        let production = !config.is_custom_service_name();
        Self {
            display_name: config.display_name(),
            config,
            executable,
            companion_autostart: production,
            share_entry: production,
        }
    }

    pub fn command(&self) -> String {
        self.config.service_command_line(&self.executable)
    }

    pub fn tray_command(&self) -> String {
        ServiceConfig::tray_autostart_command_line(&self.executable)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DataDirectory {
    #[default]
    Missing,
    Existing,
    /// Verified with a live directory guard, not just a successful stat.
    Secured,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ServiceState {
    #[default]
    Stopped,
    Active,
    StopPending,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServiceInventory {
    pub command: String,
    pub display_name: String,
    pub auto_start_own_process_as_system: bool,
    pub query_status_granted: bool,
    pub restart_actions_match: bool,
    pub recover_non_crash: bool,
    pub state: ServiceState,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MachineInventory {
    pub service: Option<ServiceInventory>,
    pub data: DataDirectory,
    pub sas_policy: Option<u32>,
    pub tray_command: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ShellField {
    Server,
    ThreadingModel,
    Title,
    MultiSelect,
    Handler,
}

impl ShellField {
    // Publish the handler only after the class and verb metadata are ready.
    pub const ORDER: [Self; 5] = [
        Self::Server,
        Self::ThreadingModel,
        Self::Title,
        Self::MultiSelect,
        Self::Handler,
    ];

    pub fn value(self, spec: &InstallationSpec) -> String {
        match self {
            Self::Server => {
                // Windows inventory must also compare correctly on a Unix host.
                let path = spec.executable.to_string_lossy();
                let start = path.rfind(['\\', '/']).map_or(0, |i| i + 1);
                format!("{}miocube_share_shell.dll", &path[..start])
            }
            Self::ThreadingModel => "Apartment".into(),
            Self::Title => "发送到 MioCube".into(),
            Self::MultiSelect => "Player".into(),
            Self::Handler => "{D2C58F67-6B8F-4A36-B346-8D05B9152D70}".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserInventory {
    pub fields: BTreeMap<ShellField, String>,
    // A failed value write may still have created the key.
    pub verb: bool,
    pub server: bool,
    pub class: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallInventory {
    Machine(MachineInventory),
    User(UserInventory),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallStep {
    Inventory,
    PrepareData,
    CreateService,
    UpdateService,
    GrantQueryStatus,
    SetFailureActions,
    SetFailureFlag,
    SetSas { from: Option<u32>, to: Option<u32> },
    RegisterTray,
    StopService,
    WaitForStop,
    DeleteService,
    RemoveTray,
    RegisterShell(ShellField),
    RemoveVerb,
    RemoveServer,
    RemoveClass,
}

use InstallStep::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallPlan {
    desired: InstallationSpec,
    scope: InstallScope,
    steps: Vec<InstallStep>,
}

pub fn plan_install(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, false)
}

/// Repair also recreates a service compensated by a failed first install.
pub fn plan_repair(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, false)
}

pub fn plan_uninstall(desired: &InstallationSpec, actual: &InstallInventory) -> InstallPlan {
    reconcile(desired, actual, true)
}

fn reconcile(
    desired: &InstallationSpec,
    actual: &InstallInventory,
    uninstall: bool,
) -> InstallPlan {
    let mut steps = Vec::new();
    let production = !desired.config.is_custom_service_name();
    let scope = match actual {
        InstallInventory::Machine(machine) => {
            if uninstall {
                if let Some(service) = &machine.service {
                    if service.state == ServiceState::Active {
                        steps.push(StopService);
                    }
                    if service.state != ServiceState::Stopped {
                        steps.push(WaitForStop);
                    }
                    steps.push(DeleteService);
                }
            } else {
                plan_service(desired, machine, &mut steps);
            }
            if production {
                if uninstall || !desired.companion_autostart {
                    if machine.tray_command.is_some() {
                        steps.push(RemoveTray);
                    }
                } else if machine.tray_command.as_ref() != Some(&desired.tray_command()) {
                    steps.push(RegisterTray);
                }
            }
            InstallScope::Machine
        }
        InstallInventory::User(user) => {
            if production && (uninstall || !desired.share_entry) {
                if user.verb {
                    steps.push(RemoveVerb);
                }
                if user.server {
                    steps.push(RemoveServer);
                }
                if user.class {
                    steps.push(RemoveClass);
                }
            } else if production {
                for field in ShellField::ORDER {
                    if user.fields.get(&field) != Some(&field.value(desired)) {
                        steps.push(RegisterShell(field));
                    }
                }
            }
            InstallScope::User
        }
    };
    InstallPlan {
        desired: desired.clone(),
        scope,
        steps,
    }
}

fn plan_service(
    desired: &InstallationSpec,
    machine: &MachineInventory,
    steps: &mut Vec<InstallStep>,
) {
    if machine.data != DataDirectory::Secured {
        steps.push(PrepareData);
    }
    let fresh = ServiceInventory::default();
    let service = match &machine.service {
        None => {
            steps.push(CreateService);
            &fresh
        }
        Some(existing) => {
            if existing.command != desired.command()
                || existing.display_name != desired.display_name
                || !existing.auto_start_own_process_as_system
            {
                steps.push(UpdateService);
            }
            existing
        }
    };
    if !service.query_status_granted {
        steps.push(GrantQueryStatus);
    }
    if !service.restart_actions_match {
        steps.push(SetFailureActions);
    }
    if !service.recover_non_crash {
        steps.push(SetFailureFlag);
    }
    if !matches!(machine.sas_policy, Some(1 | 3)) {
        steps.push(SetSas {
            from: machine.sas_policy,
            to: Some(if machine.sas_policy == Some(2) { 3 } else { 1 }),
        });
    }
}

/// A successful CreateService must mean exclusive ownership of the new
/// service handle. Never turn a racing "already exists" into success.
pub trait InstallExecutor {
    fn scope(&self) -> InstallScope;
    fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallOutcome {
    Completed {
        applied: Vec<InstallStep>,
    },
    Partial {
        applied: Vec<InstallStep>,
        compensated: Vec<InstallStep>,
        resume_at: InstallStep,
        cause: String,
    },
}

impl InstallOutcome {
    pub fn inventory_error(cause: String) -> Self {
        Self::Partial {
            applied: vec![],
            compensated: vec![],
            resume_at: Inventory,
            cause,
        }
    }

    pub fn into_result(self) -> Result<(), String> {
        match self {
            Self::Completed { .. } => Ok(()),
            Self::Partial { .. } => Err(self.to_string()),
        }
    }
}

impl fmt::Display for InstallOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed { applied } => write!(f, "Completed applied={applied:?}"),
            Self::Partial {
                applied,
                compensated,
                resume_at,
                cause,
            } => write!(
                f,
                "Partial applied={applied:?} compensated={compensated:?} resume_at={resume_at:?} cause={cause}"
            ),
        }
    }
}

impl InstallPlan {
    pub fn scope(&self) -> InstallScope {
        self.scope
    }

    pub fn steps(&self) -> &[InstallStep] {
        &self.steps
    }

    pub fn execute(&self, executor: &mut impl InstallExecutor) -> InstallOutcome {
        if executor.scope() != self.scope {
            return InstallOutcome::inventory_error("wrong installation scope".into());
        }
        let mut applied = Vec::new();
        for &step in &self.steps {
            if let Err(error) = executor.apply(step, &self.desired) {
                let mut cause = format!("{step:?}: {error}");
                let mut compensated = Vec::new();
                let mut resume_at = step;
                if let Some(created) = applied.iter().position(|&s| s == CreateService) {
                    // The tray write is last. Only SAS can precede a later
                    // failure outside the newly owned service object.
                    if let Some(&SetSas { from, to }) = applied.last() {
                        let undo = SetSas { from: to, to: from };
                        match executor.apply(undo, &self.desired) {
                            Ok(()) => {
                                resume_at = SetSas { from, to };
                                compensated.push(resume_at);
                            }
                            Err(err) => cause.push_str(&format!("; SAS rollback failed: {err}")),
                        }
                    }
                    match executor.apply(DeleteService, &self.desired) {
                        Ok(()) => {
                            // Deleting this handle undoes its DACL and recovery
                            // configuration together. Never remove machine data.
                            for &owned in applied[created..].iter().rev() {
                                if !matches!(owned, SetSas { .. }) {
                                    compensated.push(owned);
                                }
                            }
                            resume_at = CreateService;
                        }
                        Err(err) => {
                            cause.push_str(&format!("; DeleteService rollback failed: {err}"))
                        }
                    }
                }
                return InstallOutcome::Partial {
                    applied,
                    compensated,
                    resume_at,
                    cause,
                };
            }
            applied.push(step);
        }
        InstallOutcome::Completed { applied }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InstallOperation::{Install, Repair, Uninstall};

    const ENABLE: InstallStep = SetSas {
        from: None,
        to: Some(1),
    };

    fn spec() -> InstallationSpec {
        InstallationSpec::new(
            ServiceConfig::new(None, Some(r"C:\Program Data\MioCube".into())).unwrap(),
            r"C:\Program Files\MioCube\MioCube-Onboarding.exe".into(),
        )
    }

    struct Fake {
        actual: InstallInventory,
        faults: Vec<InstallStep>,
    }

    impl Fake {
        fn new(actual: InstallInventory) -> Self {
            Self {
                actual,
                faults: vec![],
            }
        }

        fn run(&mut self, op: InstallOperation, desired: &InstallationSpec) -> InstallOutcome {
            op.plan(desired, &self.actual).execute(self)
        }

        fn machine(&self) -> &MachineInventory {
            let InstallInventory::Machine(machine) = &self.actual else {
                panic!("expected machine inventory")
            };
            machine
        }
    }

    fn failure(step: InstallStep) -> &'static str {
        match step {
            WaitForStop => "stop timeout",
            RegisterShell(ShellField::Handler) => "user cancelled",
            _ => "injected failure",
        }
    }

    impl InstallExecutor for Fake {
        fn scope(&self) -> InstallScope {
            match &self.actual {
                InstallInventory::Machine(_) => InstallScope::Machine,
                InstallInventory::User(_) => InstallScope::User,
            }
        }

        fn apply(&mut self, step: InstallStep, desired: &InstallationSpec) -> Result<(), String> {
            if self.faults.contains(&step) {
                return Err(failure(step).into());
            }
            match &mut self.actual {
                InstallInventory::Machine(m) => match step {
                    PrepareData => m.data = DataDirectory::Secured,
                    CreateService | UpdateService => {
                        assert_eq!(m.data, DataDirectory::Secured);
                        assert_eq!(m.service.is_none(), step == CreateService);
                        let service = m.service.get_or_insert_with(Default::default);
                        service.command = desired.command();
                        service.display_name = desired.display_name.clone();
                        service.auto_start_own_process_as_system = true;
                    }
                    GrantQueryStatus => m.service.as_mut().unwrap().query_status_granted = true,
                    SetFailureActions => m.service.as_mut().unwrap().restart_actions_match = true,
                    SetFailureFlag => m.service.as_mut().unwrap().recover_non_crash = true,
                    SetSas { from, to } => {
                        assert_eq!(m.sas_policy, from);
                        m.sas_policy = to;
                    }
                    RegisterTray => m.tray_command = Some(desired.tray_command()),
                    RemoveTray => m.tray_command = None,
                    StopService => m.service.as_mut().unwrap().state = ServiceState::StopPending,
                    WaitForStop => m.service.as_mut().unwrap().state = ServiceState::Stopped,
                    DeleteService => {
                        assert_eq!(m.service.take().unwrap().state, ServiceState::Stopped);
                    }
                    _ => panic!("unexpected machine step {step:?}"),
                },
                InstallInventory::User(u) => match step {
                    RegisterShell(field) => {
                        if matches!(field, ShellField::Server | ShellField::ThreadingModel) {
                            u.class = true;
                            u.server = true;
                        } else {
                            u.verb = true;
                        }
                        u.fields.insert(field, field.value(desired));
                    }
                    RemoveVerb => {
                        u.verb = false;
                        u.fields.retain(|field, _| {
                            matches!(field, ShellField::Server | ShellField::ThreadingModel)
                        });
                    }
                    RemoveServer => {
                        assert!(!u.verb);
                        u.server = false;
                        u.fields.remove(&ShellField::Server);
                        u.fields.remove(&ShellField::ThreadingModel);
                    }
                    RemoveClass => {
                        assert!(!u.server);
                        u.class = false;
                    }
                    _ => panic!("unexpected user step {step:?}"),
                },
            }
            Ok(())
        }
    }

    // The expected order is supplied by each scenario, not read from the plan.
    // Compare the visible prefix, retry from a new snapshot, then require a no-op.
    fn every_failure(
        desired: &InstallationSpec,
        initial: InstallInventory,
        op: InstallOperation,
        expected: &[InstallStep],
    ) -> InstallInventory {
        let mut clean = Fake::new(initial.clone());
        assert_eq!(
            clean.run(op, desired),
            InstallOutcome::Completed {
                applied: expected.to_vec()
            }
        );
        let retry = if op == Uninstall { Uninstall } else { Repair };
        for (index, &failed) in expected.iter().enumerate() {
            let mut fake = Fake::new(initial.clone());
            fake.faults.push(failed);
            let prefix = &expected[..index];
            let mut visible = Fake::new(initial.clone());
            let mut compensated = Vec::new();
            for &step in prefix {
                if prefix.contains(&CreateService) && step != PrepareData {
                    compensated.push(step);
                } else {
                    visible.apply(step, desired).unwrap();
                }
            }
            compensated.reverse();
            let resume_at = if compensated.is_empty() {
                failed
            } else {
                CreateService
            };
            assert_eq!(
                fake.run(op, desired),
                InstallOutcome::Partial {
                    applied: prefix.to_vec(),
                    compensated,
                    resume_at,
                    cause: format!("{failed:?}: {}", failure(failed)),
                }
            );
            assert_eq!(fake.actual, visible.actual, "after {failed:?}");
            let remaining = retry.plan(desired, &fake.actual);
            assert_eq!(remaining.steps().first(), Some(&resume_at));
            fake.faults.clear();
            assert!(matches!(
                fake.run(retry, desired),
                InstallOutcome::Completed { .. }
            ));
            assert_eq!(fake.actual, clean.actual, "retry after {failed:?}");
            assert!(retry.plan(desired, &fake.actual).steps().is_empty());
        }
        clean.actual
    }

    fn fresh() -> InstallInventory {
        InstallInventory::Machine(MachineInventory::default())
    }

    #[test]
    fn new_and_existing_service_converge_without_destroying_data() {
        let desired = spec();
        let mut steps = [
            PrepareData,
            CreateService,
            GrantQueryStatus,
            SetFailureActions,
            SetFailureFlag,
            ENABLE,
            RegisterTray,
        ];
        let installed = every_failure(&desired, fresh(), Install, &steps);
        let old = InstallInventory::Machine(MachineInventory {
            service: Some(ServiceInventory {
                command: "old binary".into(),
                display_name: "old display name".into(),
                ..Default::default()
            }),
            data: DataDirectory::Existing,
            tray_command: Some("old tray".into()),
            sas_policy: None,
        });
        steps[1] = UpdateService;
        assert_eq!(
            every_failure(&desired, old.clone(), Install, &steps),
            installed
        );
        assert_eq!(every_failure(&desired, old, Repair, &steps), installed);
        let InstallInventory::Machine(machine) = installed else {
            unreachable!()
        };
        let service = machine.service.unwrap();
        assert_eq!(machine.data, DataDirectory::Secured);
        assert!(service.query_status_granted && service.recover_non_crash);
        assert!(service.restart_actions_match && service.auto_start_own_process_as_system);
        assert_eq!(service.display_name, "MioCube Host Service");
        assert_eq!(machine.sas_policy, Some(1));
        assert_eq!(
            machine.tray_command.as_deref(),
            Some(r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --tray"#)
        );
    }

    #[test]
    fn custom_service_preserves_existing_data_policy_and_default_tray() {
        let desired = InstallationSpec::new(
            ServiceConfig::new(
                Some("MioCubeTest".into()),
                Some(r"C:\Program Files\MioCube Data".into()),
            )
            .unwrap(),
            spec().executable,
        );
        let initial = MachineInventory {
            data: DataDirectory::Existing,
            sas_policy: Some(3),
            tray_command: Some("default tray".into()),
            service: None,
        };
        let installed = every_failure(
            &desired,
            InstallInventory::Machine(initial.clone()),
            Repair,
            &[
                PrepareData,
                CreateService,
                GrantQueryStatus,
                SetFailureActions,
                SetFailureFlag,
            ],
        );
        let InstallInventory::Machine(machine) = &installed else {
            unreachable!()
        };
        let service = machine.service.as_ref().unwrap();
        assert_eq!(service.display_name, "MioCube Host Service (MioCubeTest)");
        assert_eq!(
            service.command,
            r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --service --service-name MioCubeTest --data-dir "C:\Program Files\MioCube Data""#
        );
        assert_eq!(
            every_failure(&desired, installed, Uninstall, &[DeleteService]),
            InstallInventory::Machine(MachineInventory {
                data: DataDirectory::Secured,
                ..initial
            })
        );
        assert!(
            plan_install(&desired, &InstallInventory::User(UserInventory::default()))
                .steps()
                .is_empty()
        );
    }

    #[test]
    fn late_failure_restores_prior_policy_and_leaves_existing_tray_alone() {
        let desired = spec();
        let initial = InstallInventory::Machine(MachineInventory {
            data: DataDirectory::Existing,
            sas_policy: Some(2),
            tray_command: Some("previous tray".into()),
            service: None,
        });
        every_failure(
            &desired,
            initial,
            Install,
            &[
                PrepareData,
                CreateService,
                GrantQueryStatus,
                SetFailureActions,
                SetFailureFlag,
                SetSas {
                    from: Some(2),
                    to: Some(3),
                },
                RegisterTray,
            ],
        );
    }

    #[test]
    fn repair_preserves_a_running_service_and_only_replaces_the_drifted_flag() {
        let desired = spec();
        let mut fake = Fake::new(fresh());
        fake.run(Install, &desired).into_result().unwrap();
        let mut running = fake.machine().clone();
        let service = running.service.as_mut().unwrap();
        service.state = ServiceState::Active;
        service.recover_non_crash = false;
        let repaired = every_failure(
            &desired,
            InstallInventory::Machine(running.clone()),
            Repair,
            &[SetFailureFlag],
        );
        running.service.as_mut().unwrap().recover_non_crash = true;
        assert_eq!(repaired, InstallInventory::Machine(running));
    }

    #[test]
    fn timeout_waits_for_stop_before_deletion_and_retry_removes_orphan_tray() {
        let desired = spec();
        let mut fake = Fake::new(fresh());
        fake.run(Install, &desired).into_result().unwrap();
        let mut running = fake.machine().clone();
        running.service.as_mut().unwrap().state = ServiceState::Active;
        let removed = every_failure(
            &desired,
            InstallInventory::Machine(running),
            Uninstall,
            &[StopService, WaitForStop, DeleteService, RemoveTray],
        );
        assert_eq!(
            removed,
            InstallInventory::Machine(MachineInventory {
                data: DataDirectory::Secured,
                sas_policy: Some(1),
                ..Default::default()
            })
        );
    }

    #[test]
    fn failed_compensation_reports_only_confirmed_undo_and_can_resume() {
        let desired = spec();
        let undo = SetSas {
            from: Some(1),
            to: None,
        };
        for fault in [undo, DeleteService] {
            let mut fake = Fake::new(fresh());
            fake.faults = vec![RegisterTray, fault];
            let InstallOutcome::Partial {
                compensated,
                resume_at,
                cause,
                ..
            } = fake.run(Install, &desired)
            else {
                panic!("expected partial installation")
            };
            assert!(cause.contains("rollback failed"));
            if fault == undo {
                assert_eq!(
                    compensated,
                    [
                        SetFailureFlag,
                        SetFailureActions,
                        GrantQueryStatus,
                        CreateService
                    ]
                );
                assert_eq!(resume_at, CreateService);
                assert!(fake.machine().service.is_none());
                assert_eq!(fake.machine().sas_policy, Some(1));
            } else {
                assert_eq!(compensated, [ENABLE]);
                assert_eq!(resume_at, ENABLE);
                assert!(fake.machine().service.is_some());
                assert_eq!(fake.machine().sas_policy, None);
            }
            fake.faults.clear();
            fake.run(Repair, &desired).into_result().unwrap();
            let mut clean = Fake::new(fresh());
            clean.run(Install, &desired).into_result().unwrap();
            assert_eq!(fake.actual, clean.actual);
        }
    }

    #[test]
    fn user_registration_cancellation_and_removal_stay_in_the_interactive_scope() {
        use ShellField::*;
        let desired = spec();
        let empty = InstallInventory::User(UserInventory::default());
        let registration = [Server, ThreadingModel, Title, MultiSelect, Handler].map(RegisterShell);
        let installed = every_failure(&desired, empty.clone(), Install, &registration);
        let mut machine = Fake::new(fresh());
        assert!(matches!(
            plan_install(&desired, &empty).execute(&mut machine),
            InstallOutcome::Partial {
                resume_at: Inventory,
                ..
            }
        ));
        assert_eq!(machine.actual, fresh());
        let mut stale = installed.clone();
        let InstallInventory::User(u) = &mut stale else {
            unreachable!()
        };
        assert_eq!(
            u.fields[&ShellField::Server],
            r"C:\Program Files\MioCube\miocube_share_shell.dll"
        );
        for value in u.fields.values_mut() {
            *value = "old".into();
        }
        assert_eq!(
            every_failure(&desired, stale, Repair, &registration),
            installed
        );
        assert_eq!(
            every_failure(
                &desired,
                installed,
                Uninstall,
                &[RemoveVerb, RemoveServer, RemoveClass]
            ),
            empty
        );
    }
}
