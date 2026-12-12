//! Schedules node commands and refreshes independently of the host transport.

#[cfg(windows)]
use super::ActiveClient;
use super::backend::Controller;
#[cfg(any(windows, test))]
use super::backend::SelectionDone;
use super::{Snapshot, Stage, Worker, WorkerOptions, configured_worker_options};
#[cfg(any(windows, test))]
use miopunch_native_probe::native_client::{ClientError, OwnedFileSelection};
#[cfg(test)]
use miopunch_native_probe::windows_service::{
    config::ServiceConfig, user_bridge::UserControlClient,
};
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
    control: &miopunch_native_probe::windows_service::user_bridge::UserControlClient,
) {
    use miopunch_native_probe::windows_service::{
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
    cancel: miopunch_native_probe::windows_service::user_bridge::UserBridgeCancellationToken,
    mut run: impl FnMut(
        miopunch_native_probe::windows_service::user_bridge::UserBridgeCancellationToken,
    ) -> F,
) where
    F: std::future::Future<
            Output = Result<(), miopunch_native_probe::windows_service::ipc::IpcError>,
        >,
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
    use miocube_types::host_ipc::LocalApiHostMode;
    use miopunch_native_probe::{
        local_api::{LocalApiHostHooks, LocalApiServer},
        windows_service::{
            leases::LeaseRegistry, scm::StandaloneCliPipe,
            user_bridge::UserBridgeCancellationToken as CancellationToken,
        },
    };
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
        )
    })
}

fn start_worker(
    base: PathBuf,
    options: WorkerOptions,
    #[cfg(test)] test_control: Option<UserControlClient>,
) -> Worker {
    let (sender, mut receiver) = unbounded_channel();
    let state = Arc::new(Mutex::new(Snapshot::default()));
    let view = state.clone();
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

                    let mut clock = tokio::time::interval(period);
                    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    #[cfg(windows)]
                    let mut stream_clock = {
                        let mut timer = tokio::time::interval(Duration::from_millis(500));
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        timer
                    };
                    loop {
                        tokio::select! {
                            response = node.poll.wait() => node.finish_poll(response).await,
                            result = node.features.wait() => node.finish_feature(result),
                            _ = async {
                                #[cfg(windows)]
                                stream_clock.tick().await;
                                #[cfg(not(windows))]
                                pending::<()>().await;
                            } => {
                                #[cfg(windows)]
                                node.refresh_stream().await;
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
                            } => {
                                #[cfg(windows)]
                                if let Some(call) = call {
                                    node.serve_standalone_call(call).await;
                                } else {
                                    standalone_calls = None;
                                }
                                #[cfg(not(windows))]
                                let (): () = call;
                            }
                            action = receiver.recv() => {
                                let Some(action) = action else {
                                    #[cfg(any(windows, test))]
                                    node.shares.shutdown().await;
                                    break;
                                };
                                #[cfg(windows)]
                                if matches!(action, super::Action::Quit(_)) {
                                    // Release queued requests and drain connections before
                                    // the controller closes its last native client.
                                    standalone_calls = None;
                                    if let Some(cli) = standalone_cli.take() {
                                        cli.stop().await;
                                    }
                                }
                                match node.perform(action).await {
                                    Ok(()) => node.change(|state| state.last_error = None),
                                    Err(error) => node.change(|state| apply_error(state, error.to_string())),
                                }
                                #[cfg(any(windows, test))]
                                if node.closed {
                                    break;
                                }
                                node.refresh().await;
                                #[cfg(windows)]
                                node.refresh_stream().await;
                            }
                            _ = clock.tick() => {
                                node.advance().await;
                                node.refresh().await;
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
