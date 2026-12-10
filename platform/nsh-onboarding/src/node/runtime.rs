//! Schedules node commands and refreshes independently of the host transport.

#[cfg(windows)]
use super::ActiveClient;
use super::backend::Controller;
use super::{Snapshot, Stage, Worker, WorkerOptions, configured_worker_options};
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
                                    node.finish_selection(done).await;
                                }
                                #[cfg(not(any(windows, test)))]
                                let _ = selection;
                            }
                            action = receiver.recv() => {
                                let Some(action) = action else { break };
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
