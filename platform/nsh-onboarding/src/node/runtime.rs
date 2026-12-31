//! Schedules node commands and refreshes independently of the host transport.

#[cfg(windows)]
use super::ActiveClient;
#[cfg(any(windows, test))]
use super::backend::SelectionDone;
use super::backend::{Controller, JobResult};
use super::{
    Dispatch, Driver, Event, Snapshot, Stage, Worker, WorkerOptions, configured_worker_options,
};
#[cfg(any(windows, test))]
use miocube_native::native_client::{ClientError, OwnedFileSelection};
#[cfg(test)]
use miocube_native::windows_service::{config::ServiceConfig, user_bridge::UserControlClient};
#[cfg(not(windows))]
use std::future::pending;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::mpsc::unbounded_channel;

use crate::diagnostics;

#[cfg(windows)]
pub(super) fn supervise_companion_siblings(
    pipe_name: String,
    control: &miocube_native::windows_service::user_bridge::UserControlClient,
) {
    use miocube_native::windows_service::{
        collab_bridge::run_windows_companion_collab_session, collab_files::CompanionFileDataClient,
    };

    let collab_cancel = control.session_cancellation();
    let collab_pipe = pipe_name.clone();
    tokio::spawn(async move {
        reconnect_sibling("collaboration", collab_cancel, |cancel| {
            run_windows_companion_collab_session(&collab_pipe, cancel)
        })
        .await;
    });

    let files_cancel = control.session_cancellation();
    tokio::spawn(async move {
        reconnect_sibling("file data", files_cancel, |cancel| {
            CompanionFileDataClient::run_windows_companion_file_data_session(
                &pipe_name, None, cancel,
            )
        })
        .await;
    });
}

#[cfg(windows)]
async fn reconnect_sibling<F>(
    label: &str,
    cancel: miocube_native::windows_service::user_bridge::UserBridgeCancellationToken,
    mut run: impl FnMut(miocube_native::windows_service::user_bridge::UserBridgeCancellationToken) -> F,
) where
    F: std::future::Future<Output = Result<(), miocube_native::windows_service::ipc::IpcError>>,
{
    const INITIAL: Duration = Duration::from_millis(100);
    const MAXIMUM: Duration = Duration::from_secs(3);
    let mut delay = INITIAL;
    while !cancel.is_cancelled() {
        let started = tokio::time::Instant::now();
        let result = run(cancel.child_token()).await;
        if cancel.is_cancelled() {
            break;
        }
        if started.elapsed() >= MAXIMUM {
            delay = INITIAL;
        }
        if let Err(error) = result
            && delay == INITIAL
        {
            eprintln!("MioCube companion {label} pipe disconnected: {error}");
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(MAXIMUM);
    }
}

#[cfg(windows)]
mod standalone_cli {
    use miocube_native::{
        local_api::{LocalApiHostHooks, LocalApiServer},
        windows_service::{
            leases::LeaseRegistry, scm::StandaloneCliPipe,
            user_bridge::UserBridgeCancellationToken as CancellationToken,
        },
    };
    use miocube_types::host_ipc::LocalApiHostMode;
    use std::{io, path::PathBuf, sync::Arc};
    use tokio::{
        net::windows::named_pipe::NamedPipeServer,
        task::{JoinHandle, JoinSet},
    };

    pub(super) struct StandaloneCli {
        cancel: CancellationToken,
        task: Option<JoinHandle<()>>,
    }

    impl StandaloneCli {
        pub(super) fn start(base: PathBuf, hooks: Arc<dyn LocalApiHostHooks>) -> io::Result<Self> {
            let profile = crate::launch::validate_data_dir(&base).ok();
            let profile_listener = profile
                .as_deref()
                .map(|name| StandaloneCliPipe::bind(Some(name)))
                .transpose()?;
            let user_listener = match StandaloneCliPipe::bind(None) {
                Ok(listener) => Some(listener),
                Err(_) if profile_listener.is_some() => None,
                Err(error) => return Err(error),
            };
            let api = Arc::new(
                LocalApiServer::new_unconfigured(
                    base,
                    LocalApiHostMode::Standalone,
                    None,
                    LeaseRegistry::new(),
                )
                .with_host_hooks(hooks),
            );
            let cancel = CancellationToken::new();
            let task = tokio::spawn(serve(api, user_listener, profile_listener, cancel.clone()));
            Ok(Self {
                cancel,
                task: Some(task),
            })
        }

        pub(super) async fn stop(mut self) {
            self.cancel.cancel();
            if let Some(mut task) = self.task.take()
                && tokio::time::timeout(super::Duration::from_secs(2), &mut task)
                    .await
                    .is_err()
            {
                task.abort();
                let _ = tokio::time::timeout(super::Duration::from_millis(250), task).await;
            }
        }
    }

    impl Drop for StandaloneCli {
        fn drop(&mut self) {
            self.cancel.cancel();
            if let Some(task) = &self.task {
                task.abort();
            }
        }
    }

    async fn accept(
        listener: &mut Option<StandaloneCliPipe>,
    ) -> io::Result<(NamedPipeServer, String)> {
        match listener {
            Some(listener) => {
                let pipe = listener.accept().await?;
                Ok((pipe, listener.owner_sid().to_owned()))
            }
            None => std::future::pending().await,
        }
    }

    async fn serve(
        api: Arc<LocalApiServer>,
        mut user: Option<StandaloneCliPipe>,
        mut profile: Option<StandaloneCliPipe>,
        cancel: CancellationToken,
    ) {
        let mut connections = JoinSet::new();
        loop {
            let accepted = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = connections.join_next(), if !connections.is_empty() => continue,
                accepted = accept(&mut user) => accepted,
                accepted = accept(&mut profile) => accepted,
            };
            let (pipe, owner_sid) = match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    eprintln!("MioCube standalone CLI pipe accept failed: {error}");
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(super::Duration::from_millis(100)) => {}
                    }
                    continue;
                }
            };
            if connections.len() >= 32 {
                continue;
            }
            let api = api.clone();
            let session = cancel.child_token();
            connections.spawn(async move {
                let _ = api
                    .serve_stream(
                        pipe,
                        |pipe| StandaloneCliPipe::authenticate(pipe, &owner_sid),
                        session,
                    )
                    .await;
            });
        }
        connections.shutdown().await;
        api.shutdown().await;
    }
}

#[cfg(any(windows, test))]
pub(super) fn spawn_selection_scan(
    id: SelectionDone,
    paths: Vec<PathBuf>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    completed: tokio::sync::mpsc::UnboundedSender<SelectionDone>,
) -> tokio::task::JoinHandle<Result<OwnedFileSelection, ClientError>> {
    tokio::spawn(async move {
        let result = OwnedFileSelection::open_cancellable(paths, cancel).await;
        // Only the notification is queued; the controller owns the opened files
        // through the task handle, even if the session stops before delivery.
        let _ = completed.send(id);
        result
    })
}

const FOCUSED_IDLE_BACKOFF_TICKS: u32 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PresentationPollInput {
    tray_hidden: bool,
    can_park_presentation: bool,
    window_focused: bool,
    viewer_active: bool,
    has_active_transfer: bool,
    has_pending_activity: bool,
    unchanged_idle_ticks: u32,
}

fn next_clock_delay(base_period: Duration, input: PresentationPollInput) -> Duration {
    if input.viewer_active || input.has_active_transfer || input.has_pending_activity {
        return base_period;
    }
    if input.tray_hidden {
        return if input.can_park_presentation {
            base_period * 15
        } else {
            base_period * 8
        };
    }
    if !input.window_focused {
        return base_period * 5;
    }
    if input.unchanged_idle_ticks >= FOCUSED_IDLE_BACKOFF_TICKS {
        return base_period * 5 / 2;
    }
    base_period
}

struct SnapshotPublisher {
    last_published: Option<Snapshot>,
    unchanged_idle_ticks: u32,
}

impl SnapshotPublisher {
    fn new() -> Self {
        Self {
            last_published: None,
            unchanged_idle_ticks: 0,
        }
    }

    fn publish_if_changed(&mut self, state: &Mutex<Snapshot>, notify: impl FnOnce()) -> bool {
        let changed = {
            let current = state.lock().unwrap_or_else(|e| e.into_inner());
            if self.last_published.as_ref() != Some(&*current) {
                self.last_published = Some(current.clone());
                true
            } else {
                false
            }
        };
        if changed {
            self.unchanged_idle_ticks = 0;
            notify();
        }
        changed
    }

    fn note_idle_tick(&mut self, changed: bool) {
        if changed {
            self.unchanged_idle_ticks = 0;
        } else {
            self.unchanged_idle_ticks = self.unchanged_idle_ticks.saturating_add(1);
        }
    }

    fn reset_idle(&mut self) {
        self.unchanged_idle_ticks = 0;
    }
}

fn snapshot_poll_input(
    state: &Mutex<Snapshot>,
    viewer_active: bool,
    can_park_presentation: bool,
    unchanged_idle_ticks: u32,
) -> PresentationPollInput {
    #[cfg(windows)]
    let tray_hidden = super::TRAY_HIDDEN.load(std::sync::atomic::Ordering::Acquire);
    #[cfg(not(windows))]
    let tray_hidden = false;

    #[cfg(any(windows, test, all(target_os = "linux", feature = "linux-gui")))]
    let window_focused = crate::main_window_focused();
    #[cfg(not(any(windows, test, all(target_os = "linux", feature = "linux-gui"))))]
    let window_focused = true;

    let (has_active_transfer, has_pending_activity) = {
        let snapshot = state.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let active_transfer = snapshot.files.active_transfer_count() > 0;
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        let active_transfer = false;

        let pending = !matches!(
            snapshot.stage,
            Stage::Ready
                | Stage::New
                | Stage::Down
                | Stage::Unavailable
                | Stage::Removed
                | Stage::Rejected
                | Stage::GuestEnded
        ) || snapshot.exit_pending
            || matches!(snapshot.netcheck, super::NetcheckState::Running)
            || matches!(snapshot.backup_export, super::BackupExportState::Saving)
            || snapshot.recovery_verification_running;
        (active_transfer, pending)
    };

    PresentationPollInput {
        tray_hidden,
        can_park_presentation,
        window_focused,
        viewer_active,
        has_active_transfer,
        has_pending_activity,
        unchanged_idle_ticks,
    }
}

impl Worker {
    #[cfg(test)]
    pub(crate) fn start_with_service_control_for_test(
        base: PathBuf,
        service_name: String,
        control: UserControlClient,
    ) -> Self {
        let config = ServiceConfig::new(Some(service_name), None).expect("valid test service name");
        start_worker(
            base,
            WorkerOptions::from_service_config(&config, false),
            Some(control),
            None,
            Default::default(),
        )
    }
}

pub fn worker(base: PathBuf) -> &'static Worker {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    WORKER.get_or_init(|| {
        start_worker(
            base,
            configured_worker_options(),
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
            Default::default(),
        )
    })
}

#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub(super) fn standalone_worker(base: PathBuf, state: Arc<Mutex<Snapshot>>) -> Worker {
    start_worker(
        base,
        configured_worker_options(),
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
        state,
    )
}

fn start_worker(
    base: PathBuf,
    options: WorkerOptions,
    #[cfg(test)] test_control: Option<UserControlClient>,
    #[cfg(test)] test_notify_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
    state: Arc<Mutex<Snapshot>>,
) -> Worker {
    let (sender, receiver) = unbounded_channel();
    let view = state.clone();
    let published_view = view.clone();
    #[cfg(windows)]
    let active_client = ActiveClient::default();
    #[cfg(windows)]
    let worker_client = active_client.clone();
    std::thread::Builder::new()
        .name("miocube-node".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("node runtime")
                .block_on(async move {
                    #[cfg(windows)]
                    {
                        worker_client.lock().unwrap().runtime = Some(tokio::runtime::Handle::current());
                    }
                    #[cfg(any(windows, test))]
                    let (selection_tx, mut selection_rx) = unbounded_channel();
                    #[cfg(windows)]
                    let standalone_base = options.standalone_only.then(|| base.clone());
                    let mut node = Controller::new(
                        base,
                        options,
                        view,
                        #[cfg(windows)]
                        worker_client,
                        #[cfg(any(windows, test))]
                        selection_tx,
                    );
                    #[cfg(test)]
                    let period = if test_control.is_some() {
                        Duration::from_millis(200)
                    } else {
                        Duration::from_secs(2)
                    };
                    #[cfg(not(test))]
                    let period = Duration::from_secs(2);

                    let opened = async {
                        #[cfg(test)]
                        if let Some(control) = test_control {
                            node.attach_control(Arc::new(control));
                            node.refresh().await;
                            return Ok(());
                        }
                        node.open().await
                    }.await;
                    if let Err(error) = opened {
                        node.change(|state| {
                            state.stage = Stage::Unavailable;
                            apply_error(state, error.to_string());
                        });
                    }
                    #[cfg(windows)]
                    let (mut standalone_cli, mut standalone_calls) = {
                        if let Some(base) = standalone_base
                            && node.can_serve_standalone_api()
                        {
                            let (hooks, incoming) = node.bind_standalone_api();
                            match standalone_cli::StandaloneCli::start(base, hooks) {
                                Ok(cli) => (Some(cli), Some(incoming)),
                                Err(error) => {
                                    eprintln!("MioCube could not open the standalone CLI pipe: {error}");
                                    (None, None)
                                }
                            }
                        } else {
                            (None, None)
                        }
                    };

                    let mut driver = Driver::<JobResult>::new(receiver);
                    let mut publisher = SnapshotPublisher::new();
                    let notify_view = || {
                        super::view_updates().send_replace(());
                        #[cfg(test)]
                        if let Some(counter) = &test_notify_count {
                            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    };
                    let next_tick = tokio::time::sleep(period);
                    tokio::pin!(next_tick);
                    #[cfg(windows)]
                    let mut stream_clock = {
                        let mut timer = tokio::time::interval(Duration::from_millis(500));
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        timer
                    };
                    loop {
                        if publisher.publish_if_changed(&published_view, &notify_view) {
                            let active_deadline = tokio::time::Instant::now() + period;
                            if next_tick.deadline() > active_deadline {
                                next_tick.as_mut().reset(active_deadline);
                            }
                        }
                        #[cfg(any(windows, test, feature = "linux-gui"))]
                        if node.commands.exit_only() {
                            // Do not reconnect or refresh an already suspended service.
                            match driver.next(&mut node.commands).await {
                                Event::Dispatch(Dispatch::Shutdown(super::Action::Quit(done))) => {
                                    let result = node.quit().await.map_err(|error| error.to_string());
                                    if driver.finish_shutdown(&mut node.commands, done, result) {
                                        break;
                                    }
                                }
                                Event::Closed => break,
                                _ => unreachable!("only exit can be admitted during cleanup"),
                            }
                            continue;
                        }
                        #[cfg(windows)]
                        let viewer_active = node.viewer_active();
                        #[cfg(not(windows))]
                        let viewer_active = false;
                        #[cfg(windows)]
                        let can_park = node.can_park_presentation();
                        #[cfg(not(windows))]
                        let can_park = false;
                        tokio::select! {
                            control = async {
                                #[cfg(windows)]
                                if let Some(attempt) = node.reconnect.as_mut() {
                                    return attempt.await;
                                }
                                std::future::pending().await
                            } => {
                                #[cfg(windows)]
                                node.reconnected(control).await;
                                #[cfg(not(windows))]
                                let (): () = control;
                            }
                            response = node.poll.wait() => node.finish_poll(response).await,
                            result = node.features.wait() => {
                                #[cfg(target_os = "android")]
                                node.refresh_android_attachment().await;
                                node.finish_feature(result);
                            }
                            _ = crate::presentation_wake().notified() => {
                                publisher.reset_idle();
                                node.refresh_inventory().await;
                                #[cfg(windows)]
                                if !viewer_active {
                                    node.refresh_stream().await;
                                }
                                let delay = next_clock_delay(
                                    period,
                                    snapshot_poll_input(
                                        &published_view,
                                        viewer_active,
                                        can_park,
                                        publisher.unchanged_idle_ticks,
                                    ),
                                );
                                next_tick.as_mut().reset(tokio::time::Instant::now() + delay);
                            }
                            _ = async {
                                #[cfg(windows)]
                                if viewer_active {
                                    stream_clock.tick().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                                #[cfg(not(windows))]
                                pending::<()>().await;
                            } => {
                                #[cfg(windows)]
                                node.refresh_stream().await;
                            }
                            prepared = async {
                                #[cfg(windows)]
                                { node.shares.prepared().await }
                                #[cfg(not(windows))]
                                { std::future::pending::<()>().await }
                            } => {
                                #[cfg(windows)]
                                {
                                    match node.finish_preparation(prepared).await {
                                        Ok(()) => node.change(|state| state.last_error = None),
                                        Err(error) => node.change(|state| apply_error(state, error.to_string())),
                                    }
                                    node.refresh().await;
                                }
                                #[cfg(not(windows))]
                                let _ = prepared;
                            }
                            selection = async {
                                #[cfg(any(windows, test))]
                                { selection_rx.recv().await }
                                #[cfg(not(any(windows, test)))]
                                { pending::<Option<()>>().await }
                            } => {
                                #[cfg(any(windows, test))]
                                if let Some(done) = selection {
                                    match node.shares.finish_scan(done).await {
                                        Ok(None) => continue,
                                        Ok(Some(commit)) => node.change(|state| commit.publish(state)),
                                        Err(error) => node.change(|state| apply_error(state, error.to_string())),
                                    }
                                    node.refresh().await;
                                }
                                #[cfg(not(any(windows, test)))]
                                let _ = selection;
                            }
                            call = async {
                                #[cfg(windows)]
                                if let Some(calls) = &mut standalone_calls {
                                    return calls.recv().await;
                                }
                                std::future::pending().await
                            }, if node.commands.idle() => {
                                #[cfg(windows)]
                                if let Some(call) = call {
                                    node.serve_standalone_call(call).await;
                                } else {
                                    standalone_calls = None;
                                }
                                #[cfg(not(windows))]
                                let (): () = call;
                            }
                            event = driver.next(&mut node.commands) => {
                                publisher.reset_idle();
                                if matches!(event, Event::Closed | Event::Dispatch(Dispatch::Shutdown(_))) {
                                    node.retire_waiters().cancel_and_join().await;
                                }
                                #[cfg(target_os = "android")]
                                {
                                    let epoch = node.commands.epoch();
                                    node.refresh_android_attachment().await;
                                    if node.commands.epoch() != epoch {
                                        use super::Command;
                                        match event {
                                            Event::Dispatch(Dispatch::Owner(action) | Dispatch::Start(_, action)) => {
                                                action.reject();
                                                continue;
                                            }
                                            Event::Completed(_) => continue,
                                            _ => {}
                                        }
                                    }
                                }
                                let result = match event {
                                    Event::Closed => {
                                        #[cfg(any(windows, test))]
                                        node.shares.shutdown().await;
                                        break;
                                    }
                                    Event::Dispatch(Dispatch::Start(ticket, action)) => {
                                        match node.start_job(action).await {
                                            Ok(job) => {
                                                driver.jobs.push((ticket, job));
                                                continue;
                                            }
                                            Err(error) => {
                                                let Some(error) = node.commands.complete(ticket, error) else {
                                                    continue;
                                                };
                                                Err(error)
                                            }
                                        }
                                    }
                                    Event::Completed(result) => node.finish_job(result),
                                    Event::Dispatch(Dispatch::Owner(action)) => node.perform(action).await,
                                    #[cfg(any(windows, test, feature = "linux-gui"))]
                                    Event::Dispatch(Dispatch::Shutdown(super::Action::Quit(done))) => {
                                        #[cfg(windows)]
                                        {
                                            standalone_calls = None;
                                            if let Some(cli) = standalone_cli.take() {
                                                cli.stop().await;
                                            }
                                        }
                                        let result = node.quit().await.map_err(|error| error.to_string());
                                        // Publish the new scope before acknowledging a refusal;
                                        // an immediate retry must see the reopened command epoch.
                                        if result.is_err() && !node.commands.exit_only() {
                                            node.change(|state| state.scope = node.commands.epoch());
                                        }
                                        if driver.finish_shutdown(&mut node.commands, done, result) {
                                            break;
                                        }
                                        if node.commands.exit_only() {
                                            continue;
                                        }
                                        Ok(())
                                    }
                                    Event::Dispatch(Dispatch::Shutdown(_)) => unreachable!(),
                                };
                                match result {
                                    Ok(()) => node.change(|state| state.last_error = None),
                                    Err(error) => node.change(|state| apply_error(state, error.to_string())),
                                }
                                node.refresh().await;
                                #[cfg(windows)]
                                node.refresh_stream().await;
                            }
                            _ = &mut next_tick => {
                                node.advance().await;
                                let parked = {
                                    // The Android host and receipt exporter outlive the Activity.
                                    // Retire session work above, but skip the unobserved UI inventory.
                                    #[cfg(target_os = "android")]
                                    let android_unobserved = super::view_updates().receiver_count() == 0;
                                    #[cfg(not(target_os = "android"))]
                                    let android_unobserved = false;
                                    #[cfg(windows)]
                                    let tray_parked =
                                        super::TRAY_HIDDEN.load(std::sync::atomic::Ordering::Acquire)
                                            && can_park;
                                    #[cfg(not(windows))]
                                    let tray_parked = false;
                                    android_unobserved || tray_parked
                                };
                                if !parked {
                                    node.refresh_inventory().await;
                                    #[cfg(windows)]
                                    if !viewer_active {
                                        node.refresh_stream().await;
                                    }
                                }
                                let changed = publisher.publish_if_changed(&published_view, &notify_view);
                                publisher.note_idle_tick(changed);
                                let delay = next_clock_delay(
                                    period,
                                    snapshot_poll_input(
                                        &published_view,
                                        viewer_active,
                                        can_park,
                                        publisher.unchanged_idle_ticks,
                                    ),
                                );
                                next_tick.as_mut().reset(tokio::time::Instant::now() + delay);
                            }
                        }
                    }
                });
        })
        .expect("node worker");
    Worker {
        sender,
        state,
        #[cfg(windows)]
        active_client,
    }
}

fn apply_error(state: &mut Snapshot, error: String) {
    let recorded = diagnostics::record_error(error);
    state.message = recorded
        .as_ref()
        .map(|error| error.text.clone())
        .unwrap_or_default();
    state.last_error = recorded;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{AclService, Action, BackupExportState, NetcheckState, RecoveryCardSource};
    use miocube_native::{
        desktop_stream::SasDispatcher,
        windows_service::{
            AgentBridgeHub,
            leases::LeaseRegistry,
            user_bridge::{
                ProxiedViewerSession, UserBridgeCancellationToken as CancellationToken,
                UserBridgeHub, UserControlBackend, UserViewerOpenFailure, UserViewerSessionOpener,
                VerifyingKey,
            },
        },
    };
    use miocube_types::{
        NodeId,
        desktop_stream::{CtrlAltDelOutcome, StreamSettings},
        host_ipc::{
            LocalApiNetcheckSummary, NetcheckReport, ServiceNodeStage, ServiceRuntimeSnapshot,
            ServiceUiSnapshot, UserControlRequest, UserControlResponse, UserControlServerMessage,
        },
    };
    use std::{
        pin::Pin,
        sync::atomic::{AtomicU8, Ordering},
    };
    use tokio::sync::{mpsc, oneshot};

    #[derive(Debug, PartialEq, Eq)]
    enum Feature {
        Netcheck,
        Backup,
    }

    struct PendingFeature {
        kind: Feature,
        release: oneshot::Sender<()>,
        returned: oneshot::Receiver<()>,
    }

    impl PendingFeature {
        async fn respond(self) {
            self.release.send(()).unwrap();
            self.returned.await.unwrap();
        }
    }

    struct Control {
        generation: AtomicU8,
        exit_errors: Mutex<std::collections::VecDeque<&'static str>>,
        writes: mpsc::UnboundedSender<(String, bool, oneshot::Sender<()>)>,
        features: mpsc::UnboundedSender<PendingFeature>,
    }

    impl Control {
        async fn delay(&self, kind: Feature) -> UserControlResponse {
            let generation = self.generation.load(Ordering::Acquire);
            let message = format!("{kind:?} on {generation}");
            let response = match kind {
                Feature::Netcheck => UserControlResponse::Netcheck(NetcheckReport {
                    captured_at_unix_ms: 1000,
                    udp_available: false,
                    local_ipv4: None,
                    local_ipv6: None,
                    ipv4: None,
                    ipv6: None,
                    mapping_varies_by_dest_ip: None,
                    hairpinning: None,
                    upnp: None,
                    nat_pmp: None,
                    pcp: None,
                    preferred_relay: None,
                    relays: Vec::new(),
                    https_observations: Vec::new(),
                    captive_portal_suspected: None,
                    summary_zh: message,
                    summary_code: LocalApiNetcheckSummary::Offline,
                    diagnostics_redacted: true,
                }),
                // Distinct RPC errors exercise publication without writing a backup.
                Feature::Backup => UserControlResponse::Error { message },
            };
            let (release, wait) = oneshot::channel();
            let (done, returned) = oneshot::channel();
            self.features
                .send(PendingFeature {
                    kind,
                    release,
                    returned,
                })
                .unwrap();
            let _ = wait.await;
            let _ = done.send(());
            response
        }
    }

    impl UserControlBackend for Control {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            runtime: ServiceRuntimeSnapshot,
            _: mpsc::Sender<UserControlServerMessage>,
            _: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::GetUiSnapshot => {
                        let generation = self.generation.load(Ordering::Acquire);
                        UserControlResponse::UiSnapshot {
                            snapshot: Box::new(ServiceUiSnapshot {
                                runtime: ServiceRuntimeSnapshot {
                                    run_id: Some(miocube_types::host_ipc::NodeRunId(
                                        [generation / 2; 16],
                                    )),
                                    ..runtime
                                },
                                stage: ServiceNodeStage::Ready,
                                node_id: Some("local".into()),
                                network_anchor: Some(miocube_types::NetworkId {
                                    root: miocube_types::VerifyingKeyId::from_bytes([1; 32]),
                                    genesis: miocube_types::DigestId::from_bytes([7; 32]),
                                }),
                                display_name: Some(generation.to_string()),
                                ..Default::default()
                            }),
                        }
                    }
                    UserControlRequest::QueryRemoteProviderPolicies => {
                        self.generation.store(1, Ordering::Release);
                        UserControlResponse::RemoteAcl {
                            snapshot: miocube_types::host_ipc::RemoteAclSnapshot {
                                subject: NodeId::from_bytes([3; 32]),
                                services: vec![],
                            },
                        }
                    }
                    UserControlRequest::SetRemoteProviderPolicy {
                        provider,
                        allowed,
                        expected_revision,
                        ..
                    } => {
                        assert_eq!(
                            expected_revision,
                            Some(miocube_types::DigestId::from_bytes([9; 32]))
                        );
                        let (release, response) = oneshot::channel();
                        let stale = !allowed && provider == NodeId::from_bytes([1; 32]).to_string();
                        self.writes.send((provider, allowed, release)).unwrap();
                        let _ = response.await;
                        if stale {
                            self.generation.store(3, Ordering::Release);
                            return UserControlResponse::Error {
                                message: "old network".into(),
                            };
                        }
                        UserControlResponse::Ok
                    }
                    UserControlRequest::RunNetcheck => self.delay(Feature::Netcheck).await,
                    UserControlRequest::PrepareEncryptedBackup { .. } => {
                        self.delay(Feature::Backup).await
                    }
                    UserControlRequest::SuspendDesktopAppsForTrayExit => {
                        match self.exit_errors.lock().unwrap().pop_front() {
                            Some(code) => UserControlResponse::CodedError {
                                code: code.into(),
                                message: "exit not acknowledged".into(),
                            },
                            None => UserControlResponse::Ok,
                        }
                    }
                    _ => UserControlResponse::Error {
                        message: "unexpected RPC".into(),
                    },
                }
            })
        }

        fn force_release_desktop_input(&self) {}
    }

    impl SasDispatcher for Control {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Unavailable, None)
        }
    }

    impl UserViewerSessionOpener for Control {
        fn open<'a>(
            &'a self,
            _: VerifyingKey,
            _: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            unreachable!()
        }
    }

    async fn wait_for_view(worker: &Worker, ready: impl Fn(&Snapshot) -> bool) {
        while !ready(&worker.state.lock().unwrap()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_snapshot(worker: &Worker, name: &str) {
        wait_for_view(worker, |state| state.display_name.as_deref() == Some(name)).await;
    }

    async fn start_control(
        host: Arc<Control>,
        name: &str,
    ) -> (Worker, UserControlClient, impl Future<Output = ()>) {
        let name = name.to_owned();
        let hub = UserBridgeHub::new(
            ServiceConfig::new(Some(name.clone()), None).unwrap(),
            AgentBridgeHub::new(host.clone()),
            LeaseRegistry::new(),
            Default::default(),
            host.clone(),
            host.clone(),
        );
        let stop = CancellationToken::new();
        let (control, server) = hub
            .connect_control_duplex(5207, 1, stop.clone())
            .await
            .unwrap();
        let base = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let worker = Worker::start_with_service_control_for_test(base, name, control.clone());
        (worker, control, async move {
            stop.cancel();
            let _ = server.await.unwrap();
        })
    }

    #[tokio::test]
    async fn only_precommit_refusal_reopens_the_command_loop() {
        let host = Arc::new(Control {
            generation: AtomicU8::new(0),
            exit_errors: Mutex::new(["permission_denied", "busy"].into()),
            writes: unbounded_channel().0,
            features: unbounded_channel().0,
        });
        let (worker, _, stop) = start_control(host, "MioCubeQuitTest").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            let quit = async || {
                let (done, reply) = oneshot::channel();
                worker
                    .submit(worker.observed_scope(), Action::Quit(done))
                    .unwrap();
                reply.await.unwrap()
            };
            wait_for_snapshot(&worker, "0").await;
            assert!(quit().await.is_err());
            assert!(!worker.state.lock().unwrap().exit_pending);
            worker
                .submit(worker.observed_scope(), Action::QueryRemoteProviderPolicies)
                .unwrap();
            wait_for_snapshot(&worker, "1").await;
            assert!(quit().await.is_err());
            assert!(worker.state.lock().unwrap().exit_pending);
            let (receipt, reply) = oneshot::channel();
            worker
                .submit(
                    worker.observed_scope(),
                    Action::PrepareRecoveryFile {
                        passphrase: String::from("test-passphrase").into(),
                        receipt,
                    },
                )
                .unwrap();
            assert!(reply.await.unwrap().is_err());
            quit().await.unwrap();
        })
        .await
        .expect("cleanup retry must reach the original control connection");
        stop.await;
    }

    #[tokio::test]
    async fn worker_progresses_during_remote_acl_and_retires_old_run_waiters() {
        let (writes, mut started) = unbounded_channel();
        let host = Arc::new(Control {
            generation: AtomicU8::new(0),
            exit_errors: Mutex::default(),
            writes,
            features: unbounded_channel().0,
        });
        let (worker, _, stop) = start_control(host.clone(), "MioCubeCommandTest").await;
        let write = |provider, allowed| {
            worker
                .submit(
                    worker.observed_scope(),
                    Action::SetRemoteProviderPolicy {
                        provider,
                        service: AclService::Clipboard,
                        target: crate::node::RemotePolicyTarget::LocalHost,
                        allowed,
                        expected_revision: Some(miocube_types::DigestId::from_bytes([9; 32])),
                    },
                )
                .unwrap();
        };
        let a = NodeId::from_bytes([1; 32]);
        let b = NodeId::from_bytes([2; 32]);
        tokio::time::timeout(Duration::from_secs(5), async {
            wait_for_snapshot(&worker, "0").await;
            write(a, true);
            let (provider, allowed, first) = started.recv().await.unwrap();
            assert_eq!((provider, allowed), (a.to_string(), true));
            write(a, false);
            write(b, true);
            let (provider, allowed, independent) = started.recv().await.unwrap();
            assert_eq!((provider, allowed), (b.to_string(), true));
            worker
                .submit(worker.observed_scope(), Action::QueryRemoteProviderPolicies)
                .unwrap();
            wait_for_snapshot(&worker, "1").await;
            independent.send(()).unwrap();
            assert!(started.try_recv().is_err());
            first.send(()).unwrap();
            let (provider, allowed, old) = started.recv().await.unwrap();
            assert_eq!((provider, allowed), (a.to_string(), false));

            // A new run on the same network must not inherit either the queue or its busy key.
            write(a, false);
            write(b, false);
            let (provider, allowed, barrier) = started.recv().await.unwrap();
            assert_eq!((provider, allowed), (b.to_string(), false));
            barrier.send(()).unwrap();
            host.generation.store(2, Ordering::Release);
            wait_for_snapshot(&worker, "2").await;
            write(a, true);
            let (provider, allowed, held) = started.recv().await.unwrap();
            assert_eq!((provider, allowed), (a.to_string(), true));
            old.send(()).unwrap();
            wait_for_snapshot(&worker, "3").await;
            assert!(worker.state.lock().unwrap().last_error.is_none());
            write(a, false);
            let (done, closed) = oneshot::channel();
            worker
                .submit(worker.observed_scope(), Action::Quit(done))
                .unwrap();
            closed.await.unwrap().unwrap();
            assert!(started.try_recv().is_err());
            drop(held);
        })
        .await
        .expect("quit and refresh must not wait for the control RPC timeout");
        stop.await;
    }

    fn backup_action() -> Action {
        Action::ExportEncryptedBackup {
            path: PathBuf::from("unused.backup"),
            passphrase: String::from("test passphrase").into(),
        }
    }

    async fn start_feature(
        worker: &Worker,
        started: &mut mpsc::UnboundedReceiver<PendingFeature>,
        kind: Feature,
    ) -> PendingFeature {
        let action = match kind {
            Feature::Netcheck => Action::RunNetcheck,
            Feature::Backup => backup_action(),
        };
        worker.submit(worker.observed_scope(), action).unwrap();
        let request = started.recv().await.unwrap();
        assert_eq!(request.kind, kind);
        request
    }

    fn assert_idle(worker: &Worker) {
        let state = worker.state.lock().unwrap();
        assert_eq!(state.netcheck, NetcheckState::Idle);
        assert_eq!(state.backup_export, BackupExportState::Idle);
        assert!(!state.recovery_verification_running);
        assert!(state.recovery_verification.is_none());
    }

    #[tokio::test]
    async fn worker_retires_feature_waiters_when_only_the_run_changes() {
        let (features, mut started) = unbounded_channel();
        let host = Arc::new(Control {
            generation: AtomicU8::new(0),
            exit_errors: Mutex::default(),
            writes: unbounded_channel().0,
            features,
        });
        let (worker, control, stop) = start_control(host.clone(), "MioCubeFeatureTest").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            wait_for_snapshot(&worker, "0").await;
            let old_check = start_feature(&worker, &mut started, Feature::Netcheck).await;
            let old_backup = start_feature(&worker, &mut started, Feature::Backup).await;
            let assert_busy = || {
                let state = worker.state.lock().unwrap();
                assert_eq!(state.netcheck, NetcheckState::Running);
                assert_eq!(state.backup_export, BackupExportState::Saving);
                assert!(!state.recovery_verification_running);
                assert!(state.last_error.is_none());
            };
            assert_busy();

            host.generation.store(2, Ordering::Release);
            wait_for_snapshot(&worker, "2").await;
            assert_idle(&worker);
            let check = start_feature(&worker, &mut started, Feature::Netcheck).await;

            // Retiring the waiter does not release Conn #1's single archive slot.
            // A new request must reach the bridge and fail without entering Control.
            worker
                .submit(worker.observed_scope(), backup_action())
                .unwrap();
            let busy = BackupExportState::Failed("busy: another backup is in progress".into());
            wait_for_view(&worker, |state| state.backup_export == busy).await;
            assert!(matches!(
                started.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            old_backup.respond().await;
            // The writer drains archive replies before ordinary snapshot replies.
            assert!(matches!(
                control
                    .call(UserControlRequest::GetUiSnapshot)
                    .await
                    .unwrap(),
                UserControlResponse::UiSnapshot { .. }
            ));
            assert_eq!(worker.state.lock().unwrap().backup_export, busy);
            let backup = start_feature(&worker, &mut started, Feature::Backup).await;
            assert_busy();

            // Odd display revisions keep the same network anchor. Observe a
            // fresh snapshot after both old replies have left the backend.
            old_check.respond().await;
            host.generation.store(3, Ordering::Release);
            wait_for_snapshot(&worker, "3").await;
            assert_busy();
            check.respond().await;
            backup.respond().await;
            wait_for_view(&worker, |state| {
                state.netcheck != NetcheckState::Running
                    && state.backup_export != BackupExportState::Saving
            })
            .await;
            {
                let state = worker.state.lock().unwrap();
                assert!(matches!(
                    &state.netcheck,
                    NetcheckState::Ready(report) if report.summary_zh == "Netcheck on 2"
                ));
                assert_eq!(
                    state.backup_export,
                    BackupExportState::Failed("Backup on 2".into())
                );
            }

            // Verification publishes a local result, independent of the control backend.
            worker
                .submit(
                    worker.observed_scope(),
                    Action::VerifyRecoveryCard {
                        source: RecoveryCardSource::Pasted(String::from("invalid card").into()),
                        passphrase: None,
                    },
                )
                .unwrap();
            wait_for_view(&worker, |state| state.recovery_verification.is_some()).await;
            {
                let state = worker.state.lock().unwrap();
                let outcome = state.recovery_verification.as_ref().unwrap();
                assert!(!state.recovery_verification_running);
                assert!(!outcome.ok);
                assert_eq!(outcome.message, "invalid recovery card or passphrase");
            }
            host.generation.store(4, Ordering::Release);
            wait_for_snapshot(&worker, "4").await;
            assert_idle(&worker);

            let _held = start_feature(&worker, &mut started, Feature::Backup).await;
            let (done, closed) = oneshot::channel();
            worker
                .submit(worker.observed_scope(), Action::Quit(done))
                .unwrap();
            closed.await.unwrap().unwrap();
            assert_idle(&worker);
        })
        .await
        .expect("feature requests and quit must not wait for obsolete control replies");
        stop.await;
    }

    #[test]
    fn presentation_clock_relaxes_when_idle_unfocused_or_tray_hidden() {
        let base = Duration::from_secs(2);
        let active = PresentationPollInput {
            tray_hidden: false,
            can_park_presentation: true,
            window_focused: true,
            viewer_active: false,
            has_active_transfer: false,
            has_pending_activity: false,
            unchanged_idle_ticks: 0,
        };
        assert_eq!(next_clock_delay(base, active), Duration::from_secs(2));
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    unchanged_idle_ticks: FOCUSED_IDLE_BACKOFF_TICKS,
                    ..active
                }
            ),
            Duration::from_secs(5)
        );
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    window_focused: false,
                    ..active
                }
            ),
            Duration::from_secs(10)
        );
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    tray_hidden: true,
                    can_park_presentation: false,
                    ..active
                }
            ),
            Duration::from_secs(16)
        );
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    tray_hidden: true,
                    can_park_presentation: true,
                    ..active
                }
            ),
            Duration::from_secs(30)
        );
        // Active stream or transfer always stays at responsive base cadence.
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    tray_hidden: true,
                    viewer_active: true,
                    ..active
                }
            ),
            base
        );
        assert_eq!(
            next_clock_delay(
                base,
                PresentationPollInput {
                    window_focused: false,
                    has_active_transfer: true,
                    ..active
                }
            ),
            base
        );
    }

    #[tokio::test]
    async fn idle_clock_ticks_without_state_mutation_do_not_spam_view_updates() {
        let host = Arc::new(Control {
            generation: AtomicU8::new(0),
            exit_errors: Mutex::default(),
            writes: unbounded_channel().0,
            features: unbounded_channel().0,
        });
        let name = "MioCubeIdleViewUpdatesTest".to_owned();
        let hub = UserBridgeHub::new(
            ServiceConfig::new(Some(name.clone()), None).unwrap(),
            AgentBridgeHub::new(host.clone()),
            LeaseRegistry::new(),
            Default::default(),
            host.clone(),
            host.clone(),
        );
        let stop = CancellationToken::new();
        let (control, server) = hub
            .connect_control_duplex(5209, 1, stop.clone())
            .await
            .unwrap();
        let base = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let config = ServiceConfig::new(Some(name), None).expect("valid test service name");
        let notify_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker = start_worker(
            base,
            WorkerOptions::from_service_config(&config, false),
            Some(control),
            Some(notify_count.clone()),
            Default::default(),
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            wait_for_snapshot(&worker, "0").await;
            // Allow any initial in-flight poll to settle, then snapshot the count.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let settled = notify_count.load(Ordering::Acquire);
            assert!(settled >= 1, "initial snapshot must notify UI");

            // Span multiple 200ms idle clock ticks without mutating host state.
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert_eq!(
                notify_count.load(Ordering::Acquire),
                settled,
                "idle clock ticks with unchanged snapshot must not emit view_updates"
            );

            // Real backend mutation must immediately trigger a view_updates notification.
            host.generation.store(2, Ordering::Release);
            wait_for_snapshot(&worker, "2").await;
            let after_mutation = notify_count.load(Ordering::Acquire);
            assert!(
                after_mutation > settled,
                "state mutation must emit a view_updates notification"
            );

            // Subsequent idle ticks after mutation must again emit zero notifications.
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert_eq!(
                notify_count.load(Ordering::Acquire),
                after_mutation,
                "subsequent idle ticks must remain silent"
            );

            let (done, closed) = oneshot::channel();
            worker
                .submit(worker.observed_scope(), Action::Quit(done))
                .unwrap();
            closed.await.unwrap().unwrap();
        })
        .await
        .expect("idle view_updates test must complete promptly");
        stop.cancel();
        let _ = server.await.unwrap();
    }
}

// The UI borrows only a bounded private mailbox, never a clone of the
// daemon's session or its connection. A new owner retires the old mailbox.
#[cfg(target_os = "linux")]
pub(crate) mod linux_feed {
    use super::*;
    use crate::notifications_v3::Feed;
    use miocube_native::linux_notifications::{
        Desktop, NotificationMailbox, NotificationMount, NotificationSession,
    };
    use miocube_types::notifications::NotificationHostEvent;

    static MAILBOX: NotificationMailbox<Mutex<Snapshot>> = NotificationMailbox::new();

    pub(crate) fn monitoring() -> bool {
        MAILBOX.monitoring()
    }

    pub(crate) fn set_monitoring(enabled: bool) {
        MAILBOX.set_monitoring(enabled);
    }

    pub(crate) fn retire(owner: &Arc<Mutex<Snapshot>>) {
        MAILBOX.retire(owner);
    }

    pub(crate) async fn probe(
        owner: &Arc<Mutex<Snapshot>>,
    ) -> Option<(Desktop, NotificationMount)> {
        MAILBOX.probe(owner).await
    }

    pub(crate) fn attach(mount: NotificationMount, session: NotificationSession) -> bool {
        MAILBOX.attach(mount, session)
    }

    pub(crate) fn read(worker: &Worker) -> Option<Feed> {
        let (session, commands) = MAILBOX.read(&worker.state)?;
        Some(Feed {
            session,
            commands,
            items: None,
        })
    }

    pub(crate) fn submit(worker: &Worker, event: NotificationHostEvent) -> bool {
        MAILBOX.submit(&worker.state, event).is_ok()
    }
}
