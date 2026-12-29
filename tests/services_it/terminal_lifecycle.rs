//! Public Native terminal future/host ownership, limits and real backpressure.
//! All commands, directories, tmux sessions and process observations are owned.
use crate::common::spawn_local_relay_config;
use miocube_native::{
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    service_policy,
    terminal::{
        MAX_BYTES, QUEUE_CAPACITY, TerminalInput, TerminalProvider, TerminalRequest,
        retained_workspace,
    },
};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;

struct Pair {
    relay: Option<iroh_relay::server::Server>,
    root: PathBuf,
    provider: Option<NativeClient>,
    consumer: Option<NativeClient>,
    _temp: tempfile::TempDir,
}
impl Pair {
    async fn start(name: &str) -> Result<Self, ClientError> {
        Self::start_with_mode(name, true).await
    }

    #[cfg(target_os = "linux")]
    async fn start_user_default(name: &str) -> Result<Self, ClientError> {
        Self::start_with_mode(name, false).await
    }

    async fn start_with_mode(name: &str, isolated: bool) -> Result<Self, ClientError> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join(name);
        std::fs::create_dir(&root)?;
        let (relay, _, configuration) = spawn_local_relay_config(true).await;
        let mut pair = Self {
            relay: Some(relay),
            root,
            provider: None,
            consumer: None,
            _temp: temp,
        };
        let result = async {
            pair.provider = Some(
                NativeClient::create_with_resources(
                    pair.root.join("provider"),
                    Ipv4Addr::LOCALHOST,
                    configuration.clone(),
                )
                .await?,
            );
            let provider = pair.provider.as_ref().unwrap();
            provider
                .export_recovery_card_to(pair.root.join("card"), Some("test-passphrase"))
                .await?;
            provider.acknowledge_recovery_saved().await?;
            let invitation = provider
                .issue_precode(service_policy::now() + 300, Some(1))
                .await?;
            pair.consumer = Some(
                NativeClient::join_with_resources(
                    pair.root.join("consumer"),
                    &invitation,
                    Ipv4Addr::LOCALHOST,
                    configuration,
                )
                .await?,
            );
            let consumer = pair.consumer.as_ref().unwrap();
            if consumer.request_admission(&invitation).await? != AdmissionStage::Complete {
                return Err("real terminal admission incomplete".into());
            }
            provider.sync_services(consumer.address()).await?;
            if consumer.address().id == provider.address().id
                || consumer.ping(provider.address()).await?["reply"] != "PONG"
            {
                return Err("distinct real member premise failed".into());
            }
            crate::common::grant_member_service(
                provider,
                service_policy::Service::Terminal,
                [consumer.status().await.node.node_id],
            )
            .await?;
            let directory = if isolated {
                pair.root
                    .join("terminal")
                    .to_str()
                    .ok_or("owned path encoding")?
                    .into()
            } else {
                String::new()
            };
            provider
                .enable_terminal(TerminalProvider {
                    directory,
                    distribution: None,
                })
                .await?;
            Ok::<_, ClientError>(())
        }
        .await;
        if let Err(primary) = result {
            let cleanup = pair.close().await;
            return Err(format!("pair primary={primary}; independent cleanup={cleanup:?}").into());
        }
        Ok(pair)
    }
    fn provider(&self) -> &NativeClient {
        self.provider.as_ref().unwrap()
    }
    fn consumer(&self) -> &NativeClient {
        self.consumer.as_ref().unwrap()
    }
    async fn create(&self) -> Result<String, ClientError> {
        self.consumer()
            .create_terminal_workspace(self.provider().address(), None)
            .await
    }
    #[cfg(target_os = "linux")]
    async fn create_named(&self, workspace: &str) -> Result<String, ClientError> {
        self.consumer()
            .create_terminal_workspace(self.provider().address(), Some(workspace.to_owned()))
            .await
    }
    #[cfg(target_os = "linux")]
    async fn list(&self) -> Result<Vec<String>, ClientError> {
        let response = self
            .consumer()
            .request_terminal(self.provider().address(), TerminalRequest::List)
            .await?;
        Ok(response["workspaces"]
            .as_array()
            .ok_or("workspace list missing")?
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect())
    }
    async fn attach(&self, workspace: &str) -> Result<String, ClientError> {
        Ok(self.open_workspace(workspace).await?.0)
    }
    async fn open_workspace(&self, workspace: &str) -> Result<(String, String), ClientError> {
        let opened = self
            .consumer()
            .attach_terminal(self.provider().address(), workspace.into(), 80, 24)
            .await?;
        let retained =
            retained_workspace(&opened, false)?.ok_or("missing interactive workspace")?;
        if retained != workspace {
            return Err("wrong workspace in attachment receipt".into());
        }
        let id = opened["id"]
            .as_str()
            .ok_or("attachment missing")?
            .to_owned();
        send(
            self.consumer(),
            &id,
            "stty -echo; printf 'SDK_'; printf 'READY\\n'\n",
        )
        .await?;
        read_until(self.consumer(), &id, b"SDK_READY").await?;
        Ok((id, retained))
    }
    async fn end(&self, workspace: &str) -> Result<(), ClientError> {
        let response = self
            .consumer()
            .request_terminal(
                self.provider().address(),
                TerminalRequest::End {
                    workspace: workspace.into(),
                },
            )
            .await?;
        if response["ended"] != true {
            return Err("public explicit end not acknowledged".into());
        }
        Ok(())
    }
    fn file(&self, workspace: &str, filename: &str) -> PathBuf {
        self.root.join("terminal").join(workspace).join(filename)
    }
    async fn settle_provider(&self) -> Result<(), ClientError> {
        wait_until(Duration::from_secs(7), || {
            let status = self.provider().terminal_status();
            status["active_operations"] == 0
                && status["attachment_process_owners"] == 0
                && status["process_cleanup_unknown"] == false
        })
        .await
    }
    async fn close(&mut self) -> Result<(), ClientError> {
        let mut failures = Vec::new();
        if let Some(client) = self.consumer.take() {
            match tokio::time::timeout(Duration::from_secs(8), client.close()).await {
                Ok(Ok(())) => {}
                outcome => failures.push(format!("consumer:{outcome:?}")),
            }
        }
        if let Some(client) = self.provider.take() {
            match tokio::time::timeout(Duration::from_secs(8), client.close()).await {
                Ok(Ok(())) => {}
                outcome => failures.push(format!("provider:{outcome:?}")),
            }
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.shutdown().await;
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!("independent SDK cleanup:{failures:?}").into())
        }
    }
}

async fn send(client: &NativeClient, id: &str, command: &str) -> Result<(), ClientError> {
    client
        .send_terminal(
            id,
            TerminalInput::Bytes {
                data: command.as_bytes().to_vec(),
            },
        )
        .await
}
async fn read_until(client: &NativeClient, id: &str, literal: &[u8]) -> Result<(), ClientError> {
    let started = Instant::now();
    let mut bytes = Vec::new();
    while started.elapsed() < Duration::from_secs(5) {
        let response = client.read_terminal(id, Duration::from_millis(100)).await?;
        if response["message"]["type"] == "bytes" {
            let message: Vec<u8> = serde_json::from_value(response["message"]["data"].clone())?;
            bytes.extend(message);
            if bytes.len() > 128 * 1024 {
                return Err("bounded output oracle exceeded".into());
            }
            if bytes.windows(literal.len()).any(|window| window == literal) {
                return Ok(());
            }
        }
        if response["attached"] != true {
            return Err("terminal closed before literal output".into());
        }
    }
    Err("literal terminal output not observed within five monotonic seconds".into())
}
async fn wait_until(deadline: Duration, predicate: impl Fn() -> bool) -> Result<(), ClientError> {
    let started = Instant::now();
    while started.elapsed() < deadline {
        if predicate() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("owned independent observation exceeded monotonic bound".into())
}

async fn observe_pending_operation<T>(
    client: &NativeClient,
    mut operation: std::pin::Pin<&mut impl std::future::Future<Output = T>>,
) -> Result<(), ClientError> {
    use std::task::Poll;
    tokio::time::timeout(
        Duration::from_secs(1),
        std::future::poll_fn(|context| match operation.as_mut().poll(context) {
            Poll::Ready(_) => Poll::Ready(Err(
                "terminal operation ended before observing its pending owner".into(),
            )),
            Poll::Pending if client.terminal_status()["active_operations"] == 1 => {
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }),
    )
    .await?
}
async fn exact_file(path: &Path, literal: &[u8]) -> Result<(), ClientError> {
    wait_until(Duration::from_secs(10), || {
        std::fs::read(path).is_ok_and(|bytes| bytes == literal)
    })
    .await
}
fn process_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat[stat.rfind(')')? + 2..]
        .split_whitespace()
        .collect::<Vec<_>>();
    if fields[0] == "Z" {
        return None;
    }
    Some(fields.get(19)?.to_string())
}
fn finish(product: Result<(), ClientError>, cleanup: Result<(), ClientError>) {
    assert!(
        product.is_ok() && cleanup.is_ok(),
        "terminal primary={product:?}; independent cleanup={cleanup:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_terminal_future_cancel_close_drop_and_reopen_are_bounded() {
    let mut pair = Pair::start("lifecycle")
        .await
        .expect("fresh admitted terminal pair");
    let product = async {
        let workspace = pair.create().await?;
        let mut opening = Box::pin(pair.consumer().attach_terminal(pair.provider().address(), workspace.clone(), 80,24));
        observe_pending_operation(pair.consumer(), opening.as_mut()).await?;
        if pair.consumer().terminal_status()["active_operations"] != 1 || pair.consumer().terminal_status()["attachment_handles"] != 0 { return Err("pending attach ownership premise invalid".into()); }
        drop(opening);
        wait_until(Duration::from_secs(1), || pair.consumer().terminal_status()["active_operations"] == 0).await?;
        pair.settle_provider().await?;
        let mut listing = Box::pin(pair.consumer().request_terminal(pair.provider().address(), TerminalRequest::List));
        observe_pending_operation(pair.consumer(), listing.as_mut()).await?;
        if pair.consumer().terminal_status()["active_operations"] != 1 { return Err("pending request owner premise invalid".into()); }
        drop(listing);
        wait_until(Duration::from_secs(1), || pair.consumer().terminal_status()["active_operations"] == 0).await?;
        pair.settle_provider().await?;
        let id = pair.attach(&workspace).await?;
        if pair.consumer().send_terminal(&id, TerminalInput::Bytes { data:vec![b'X';MAX_BYTES+1] }).await.is_ok() { return Err("oversized terminal input was accepted".into()); }
        send(pair.consumer(), &id, "printf 'started' > close-start; (sleep 1; printf 'close-retained' > close-done) &\n").await?;
        exact_file(&pair.file(&workspace,"close-start"), b"started").await?;
        let identity = pair.consumer().address().id;
        tokio::time::timeout(Duration::from_secs(8), pair.consumer.take().unwrap().close()).await??;
        pair.settle_provider().await?;
        exact_file(&pair.file(&workspace,"close-done"), b"close-retained").await?;
        pair.consumer = Some(NativeClient::open(pair.root.join("consumer"),Ipv4Addr::LOCALHOST).await?);
        if pair.consumer().address().id != identity { return Err("saved terminal consumer identity changed".into()); }
        let id = pair.attach(&workspace).await?;
        send(pair.consumer(), &id, "printf 'started' > drop-start; (sleep 1; printf 'drop-retained' > drop-done) &\n").await?;
        exact_file(&pair.file(&workspace,"drop-start"), b"started").await?;
        drop(pair.consumer.take().unwrap());
        pair.settle_provider().await?;
        exact_file(&pair.file(&workspace,"drop-done"), b"drop-retained").await?;
        pair.consumer = Some(NativeClient::open(pair.root.join("consumer"),Ipv4Addr::LOCALHOST).await?);
        if pair.consumer().address().id != identity { return Err("drop/reopen identity changed".into()); }
        let id = pair.attach(&workspace).await?;
        send(pair.consumer(), &id, "printf '%s' $$ > foreground.pid; exec sleep 300\n").await?;
        wait_until(Duration::from_secs(5), || pair.file(&workspace,"foreground.pid").exists()).await?;
        let pid:u32 = std::fs::read_to_string(pair.file(&workspace,"foreground.pid"))?.parse()?;
        let original = process_start(pid).ok_or("owned foreground process was not live")?;
        pair.end(&workspace).await?;
        wait_until(Duration::from_secs(5), || process_start(pid).as_ref() != Some(&original)).await?;
        pair.consumer().cancel_terminal(&id).await?;
        pair.settle_provider().await?;
        println!("M120_SDK_LIFECYCLE future_cancel=true explicit_close=true drop=true same_identity=true retained_work=true selected_process_ended=true");
        Ok::<_, ClientError>(())
    }.await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_cuts_keep_the_shell_and_revocation_reaps_the_control_client() {
    let mut pair = Pair::start("recovery").await.unwrap();
    let product = async {
        let workspace = pair.create().await?;
        let id = pair.attach(&workspace).await?;
        let provider = pair.provider();
        let consumer = pair.consumer();
        let peer = consumer.status().await.node.node_id;
        send(consumer, &id, "original=$$; printf 'BOUND\\n'\n").await?;
        read_until(consumer, &id, b"BOUND").await?;
        let original = provider.terminal_status()["operations"][0].clone();
        assert!(original["channel"].is_string());
        let interrupt = async || {
            let previous =
                provider.terminal_status()["operations"][0]["transport"]["control_stream"].clone();
            assert!(consumer.test_interrupt_terminal_control(&id));
            wait_until(Duration::from_secs(5), || {
                let status = provider.terminal_status();
                let current = &status["operations"][0];
                let stream = &current["transport"]["control_stream"];
                status["active_operations"] == 1
                    && current["id"] == original["id"]
                    && current["channel"] == original["channel"]
                    && stream.is_string()
                    && *stream != previous
            })
            .await
        };
        for step in ["first", "second"] {
            interrupt().await?;
            let command = format!(
                "test \"$original\" = \"$$\" && printf '{step}' >> effects && printf '{step}\\n'\n"
            );
            send(consumer, &id, &command).await?;
            read_until(consumer, &id, step.as_bytes()).await?;
        }

        // Revoke between binding and Ready. The control client must be reaped
        // without waiting for the peer or destroying the workspace.
        provider.test_pause_terminal_ready(true);
        interrupt().await?;
        provider
            .set_local_service_peer_rule(service_policy::Service::Terminal, peer, false)
            .await?;
        pair.settle_provider().await?;
        provider.test_pause_terminal_ready(false);
        exact_file(&pair.file(&workspace, "effects"), b"firstsecond").await?;
        provider
            .set_local_service_peer_rule(service_policy::Service::Terminal, peer, true)
            .await?;
        consumer.sync_services(provider.address()).await?;
        pair.end(&workspace).await
    }
    .await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_workspaces_reattach_by_their_own_open_receipts_in_reverse_order() {
    let mut pair = Pair::start("workspace-receipts").await.unwrap();
    let product = async {
        let pair = &pair;
        let open = |value: &'static str| async move {
            let (id, retained) = pair.open_workspace(&pair.create().await?).await?;
            let command = format!("saved={value}; printf 'SET_'; printf 'OK\\n'\n");
            send(pair.consumer(), &id, &command).await?;
            read_until(pair.consumer(), &id, b"SET_OK").await?;
            let detached = pair.consumer().detach_terminal(&id).await?;
            if detached["failed"] != false || detached["workspace_ended"] != false {
                return Err("workspace not retained".into());
            }
            Ok::<_, ClientError>(retained)
        };
        let (first, second) = tokio::try_join!(open("first"), open("second"))?;
        if first == second {
            return Err("workspace receipts collided".into());
        }
        for (workspace, expected) in [(second, "second"), (first, "first")] {
            let id = pair.attach(&workspace).await?;
            send(pair.consumer(), &id, "printf 'VALUE=%s\\n' \"$saved\"\n").await?;
            read_until(pair.consumer(), &id, format!("VALUE={expected}").as_bytes()).await?;
            pair.consumer().detach_terminal(&id).await?;
            pair.end(&workspace).await?;
        }
        Ok::<_, ClientError>(())
    }
    .await;
    finish(product, pair.close().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn natural_exit_acknowledges_full_output_before_the_application_resumes() {
    let mut pair = Pair::start("natural-exit").await.unwrap();
    let product = async {
        let consumer = pair.consumer();
        for count in [QUEUE_CAPACITY - 1, QUEUE_CAPACITY] {
            let workspace = pair.create().await?;
            let id = pair.attach(&workspace).await?;
            let failures = pair.provider().terminal_status()["failed_operations"].clone();
            // Replace the shell so no prompt or logout text can consume a slot.
            // One line of input releases exactly one byte of output.
            send(
                consumer,
                &id,
                "exec sh -c 'stty -echo; printf GO; printf !; while IFS= read -r line && [ \"$line\" != ! ]; do printf %s \"$line\"; done'\n",
            )
            .await?;
            read_until(consumer, &id, b"GO!").await?;
            for index in 0..count {
                let line = format!("{}\n", char::from(b'A' + index as u8));
                send(consumer, &id, &line).await?;
                wait_until(Duration::from_secs(3), || {
                    consumer.terminal_status()["queued_output_records"] == index + 1
                })
                .await?;
            }
            send(consumer, &id, "!\n").await?;
            wait_until(Duration::from_secs(3), || {
                consumer.terminal_status()["queued_output_records"] == count + 1
            })
            .await?;
            tokio::time::sleep(Duration::from_secs(6)).await;
            pair.settle_provider().await?;
            if pair.provider().terminal_status()["failed_operations"] != failures {
                return Err("natural exit failed while the application was paused".into());
            }
            for index in 0..count {
                let row = consumer.read_terminal(&id, Duration::from_secs(1)).await?;
                if row["message"]["type"] != "bytes"
                    || row["message"]["data"] != serde_json::json!([b'A' + index as u8])
                {
                    return Err(format!("wrong output at {index}: {row}").into());
                }
            }
            let end = consumer.read_terminal(&id, Duration::from_secs(1)).await?;
            let drained = consumer.read_terminal(&id, Duration::from_secs(1)).await?;
            if end["message"]["type"] != "detached"
                || end["attached"] != false
                || drained["failed"] != false
                || !drained["message"].is_null()
            {
                return Err(format!("unexpected terminal tail: {end}, {drained}").into());
            }
            consumer.cancel_terminal(&id).await?;
        }
        Ok::<_, ClientError>(())
    }
    .await;
    finish(product, pair.close().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_terminal_detach_with_output_in_flight_is_normal() {
    let mut pair = Pair::start("normal-detach")
        .await
        .expect("fresh normal-detach pair");
    let product = async {
        let workspace = pair.create().await?;
        let id = pair.attach(&workspace).await?;
        let failures = pair.provider().terminal_status()["failed_operations"].clone();
        // Finite output fills the consumer's application and channel buffers.
        // detach_terminal then resumes the real reader while the provider
        // finishes its current output record and the completion handshake.
        send(
            pair.consumer(),
            &id,
            "python3 -c 'import os; [os.write(1,b\"R\"*16384) for _ in range(64)]'\n",
        )
        .await?;
        wait_until(Duration::from_secs(10), || {
            let consumer = pair.consumer().terminal_status();
            consumer["channel_buffers"]["receive_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 0
                && consumer["queued_output_records"] == QUEUE_CAPACITY
        })
        .await?;
        let detached = tokio::time::timeout(
            Duration::from_millis(6250),
            pair.consumer().detach_terminal(&id),
        )
        .await??;
        if detached["attached"] != false
            || detached["workspace_ended"] != false
            || detached["failed"] != false
        {
            return Err("normal detach corrupted an in-flight output record".into());
        }
        pair.settle_provider().await?;
        if pair.provider().terminal_status()["failed_operations"] != failures {
            return Err("provider did not receive the normal detach receipt".into());
        }
        if !pair
            .consumer()
            .request_terminal(pair.provider().address(), TerminalRequest::List)
            .await?["workspaces"]
            .as_array()
            .ok_or("workspace list")?
            .iter()
            .any(|value| value == &workspace)
        {
            return Err("normal detach ended the retained workspace".into());
        }
        pair.end(&workspace).await?;
        Ok::<_, ClientError>(())
    }
    .await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_terminal_real_output_and_input_pressure_are_bounded() {
    let mut pair = Pair::start("pressure")
        .await
        .expect("fresh pressure terminal pair");
    let product = async {
        let workspace = pair.create().await?;
        let id = pair.attach(&workspace).await?;
        let failures = pair.provider().terminal_status()["failed_operations"].as_u64().ok_or("failure counter")?;
        // Ordinary finite output and an intentionally absent application reader.
        // This is not an interposed stream, clock or fault implementation.
        send(pair.consumer(), &id, "python3 -c 'import os; open(\"output-start\",\"w\").write(\"started\"); [os.write(1,b\"P\"*16384) for _ in range(1024)]; open(\"output-done\",\"w\").write(\"completed\")'\n").await?;
        exact_file(&pair.file(&workspace,"output-start"),b"started").await?;
        wait_until(Duration::from_secs(10), || {
            let status=pair.consumer().terminal_status();
            status["queued_output_records"] == QUEUE_CAPACITY
                && status["channel_buffers"]["receive_bytes"].as_u64().unwrap_or(0) > 0
        }).await?;
        if pair.provider().terminal_status()["enabled"] != true
            || pair.consumer().terminal_status()["active_operations"] != 1
            || pair.provider().terminal_status()["failed_operations"].as_u64().unwrap_or(0) != failures {
            return Err("output pressure did not preserve the bounded live channel".into());
        }
        let outcome = pair.consumer().read_terminal(&id,Duration::from_millis(100)).await?;
        if outcome["attached"] != true || outcome["message"]["type"] != "bytes" {
            return Err("confirmed output unavailable under backpressure".into());
        }
        let started = Instant::now();
        let detached = tokio::time::timeout(Duration::from_millis(6250), pair.consumer().detach_terminal(&id)).await??;
        let detach_seconds = started.elapsed().as_secs_f64();
        if detached["attached"] != false || detached["workspace_ended"] != false {
            return Err("output-pressure detach retained the attachment or ended its workspace".into());
        }
        pair.settle_provider().await?;
        // A finite output burst can drain normally. If tmux instead exceeds
        // its close bound, the consumer must report the provider's failure.
        let failed = pair.provider().terminal_status()["failed_operations"].as_u64().ok_or("failure counter")?;
        if !(failures..=failures + 1).contains(&failed)
            || detached["failed"] != (failed != failures) {
            return Err("output-pressure detach did not report the actual provider outcome".into());
        }
        exact_file(&pair.file(&workspace,"output-done"), b"completed").await?;
        println!("M120_OUTPUT_PRESSURE produced_bytes=16777216 reader_absent_until_full=true confirmed_chunk_read_before_close=true detach_seconds={detach_seconds} retained_job=true backpressure_live=true provider_failed={} outcome_matches_provider=true", failed != failures);
        pair.end(&workspace).await?;

        let workspace = pair.create().await?;
        let id = pair.attach(&workspace).await?;
        send(pair.consumer(), &id, "stty -echo -icanon; printf 'started' > input-start; sleep 20\n").await?;
        exact_file(&pair.file(&workspace,"input-start"),b"started").await?;
        let accepted = std::cell::Cell::new(0usize);
        let failed = std::cell::RefCell::new(Vec::new());
        let mut sends = (0..1024).map(|_| Some(Box::pin(pair.consumer().send_terminal(&id,
            TerminalInput::Bytes { data:vec![b'Q';MAX_BYTES] })))).collect::<Vec<_>>();
        let pending_count = std::cell::Cell::new(0usize);
        let (result, detach_seconds, pending_at_close, accepted_at_close) = {
            let batch = std::future::poll_fn(|context| {
                let mut pending = 0;
                for slot in &mut sends {
                    if let Some(future) = slot {
                        match std::future::Future::poll(future.as_mut(), context) {
                            std::task::Poll::Ready(result) => {
                                match result { Ok(()) => accepted.set(accepted.get()+1), Err(error) => failed.borrow_mut().push(error.to_string()) }
                                *slot = None;
                            }
                            std::task::Poll::Pending => pending += 1,
                        }
                    }
                }
                pending_count.set(pending);
                if pending > 0 { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
            });
            tokio::pin!(batch);
            // Observe actual public queue pressure, without requiring the
            // product to keep a finite batch Pending for an arbitrary duration.
            std::future::poll_fn(|context| {
                let _ = std::future::Future::poll(batch.as_mut(), context);
                std::task::Poll::Ready(())
            }).await;
            let pending_at_close = pending_count.get();
            let accepted_at_close = accepted.get();
            println!("M120_INPUT_PRESSURE_PREMISE accepted={accepted_at_close} pending={pending_at_close} errors={:?} provider={}",failed.borrow(),pair.provider().terminal_status());
            if pending_at_close == 0 || !failed.borrow().is_empty()
                || pair.provider().terminal_status()["enabled"] != true
                || pair.consumer().terminal_status()["active_operations"] != 1 {
                return Err("input pressure lacked a real pending public queue and enabled/live owner".into());
            }
            let close_started = Instant::now();
            let detaching = pair.consumer().detach_terminal(&id);
            tokio::pin!(detaching);
            let closing = async {
                // Continue polling all send callers during close. Rejections
                // after close are observations, never manufactured pending work.
                tokio::select! {
                    result = &mut detaching => result,
                    _ = &mut batch => (&mut detaching).await,
                }
            };
            let result = tokio::time::timeout(Duration::from_millis(6250), closing).await?;
            // Closing the owner releases every remaining queued caller.
            tokio::time::timeout(Duration::from_secs(1), &mut batch).await?;
            (result, close_started.elapsed().as_secs_f64(), pending_at_close, accepted_at_close)
        };
        drop(sends);
        wait_until(Duration::from_secs(1), || pair.consumer().terminal_status()["active_operations"] == 0).await?;
        pair.settle_provider().await?;
        println!("M120_INPUT_PRESSURE accepted_at_close={accepted_at_close} accepted_final={} errors_final={} bytes_per_frame={MAX_BYTES} public_send_pending_at_close={pending_at_close} detach_seconds={detach_seconds} result={result:?} error_examples={:?}",accepted.get(),failed.borrow().len(),failed.borrow().iter().take(3).collect::<Vec<_>>());
        if accepted.get()+failed.borrow().len() != 1024 { return Err("a public input caller did not settle".into()); }
        if !pair.consumer().request_terminal(pair.provider().address(), TerminalRequest::List).await?["workspaces"].as_array().ok_or("workspace list")?.iter().any(|value| value == &workspace) { return Err("input close ended retained workspace".into()); }
        pair.end(&workspace).await?;
        Ok::<_, ClientError>(())
    }.await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_terminal_attachment_and_workspace_limits_have_no_extra_effect() {
    let mut pair = Pair::start("bounds")
        .await
        .expect("fresh bounded terminal pair");
    let product = async {
        let workspace = pair.create().await?;
        let mut attachments = Vec::new();
        for _ in 0..16 {
            attachments.push(pair.consumer().attach_terminal(pair.provider().address(),workspace.clone(),80,24).await?["id"].as_str().ok_or("attachment id")?.to_owned());
        }
        if pair.consumer().terminal_status()["attachment_handles"] != 16 || pair.provider().terminal_status()["attachment_process_owners"] != 16 { return Err("sixteen actual attachment premise absent".into()); }
        if pair.consumer().attach_terminal(pair.provider().address(),workspace.clone(),80,24).await.is_ok() { return Err("seventeenth attachment accepted".into()); }
        if pair.provider().terminal_status()["attachment_process_owners"] != 16 { return Err("rejected attachment changed provider owner count".into()); }
        for id in attachments { pair.consumer().cancel_terminal(&id).await?; }
        pair.settle_provider().await?;
        pair.end(&workspace).await?;
        let mut workspaces = Vec::new();
        for _ in 0..16 { workspaces.push(pair.create().await?); }
        if pair
            .consumer()
            .request_terminal(
                pair.provider().address(),
                TerminalRequest::Create { workspace: None },
            )
            .await
            .is_ok()
        {
            return Err("seventeenth workspace accepted".into());
        }
        let response = pair.consumer().request_terminal(pair.provider().address(),TerminalRequest::List).await?;
        let mut actual = response["workspaces"].as_array().ok_or("actual workspace list")?.iter().map(|value|value.as_str().unwrap().to_owned()).collect::<Vec<_>>();
        actual.sort(); workspaces.sort();
        if actual != workspaces { return Err("workspace limit negative created an extra session".into()); }
        for workspace in workspaces { pair.end(&workspace).await?; }
        pair.settle_provider().await?;
        println!("M120_NATIVE_BOUNDS attachments=16 workspaces=16 extra_no_effect=true all_publicly_ended=true");
        Ok::<_, ClientError>(())
    }.await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_create_delivery_reclaims_only_unadopted_workspaces() {
    let mut pair = Pair::start("handoff").await.unwrap();
    let product = async {
        let list = || {
            pair.consumer()
                .request_terminal(pair.provider().address(), TerminalRequest::List)
        };
        let retained = pair.create().await?;
        pair.settle_provider().await?;
        let before = list().await?;
        for _ in 0..miocube_native::terminal::MAX_WORKSPACES {
            pair.provider().test_lose_terminal_create_reply();
            if pair.create().await.is_ok() {
                return Err("lost reply returned success".into());
            }
            pair.settle_provider().await?;
            if list().await? != before {
                return Err("unclaimed workspace consumed a slot".into());
            }
        }
        for adopt in [false, true] {
            let received = pair.consumer().test_hold_terminal_create_ack();
            let mut create = Box::pin(pair.create());
            let workspace = tokio::select! {
                name = received => name?,
                _ = &mut create => return Err("create finished before acknowledgement".into()),
            };
            if adopt {
                let id = pair.attach(&workspace).await?;
                drop(create);
                pair.consumer().detach_terminal(&id).await?;
                pair.settle_provider().await?;
                let again = pair.attach(&workspace).await?;
                pair.consumer().detach_terminal(&again).await?;
                pair.end(&workspace).await?;
            } else {
                // Keep the stream open past the provider's ACK deadline.
                pair.settle_provider().await?;
                drop(create);
            }
            pair.settle_provider().await?;
            if list().await? != before {
                return Err("lost acknowledgement changed retained workspaces".into());
            }
        }
        pair.end(&retained).await?;
        Ok::<_, ClientError>(())
    }
    .await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[cfg(feature = "nat-lab-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_before_first_ready_reclaims_unacknowledged_workspace() {
    let mut pair = Pair::start("first-ready").await.unwrap();
    let product = async {
        let provider = pair.provider();
        let consumer = pair.consumer();
        let peer = consumer.status().await.node.node_id;
        let list = || consumer.request_terminal(provider.address(), TerminalRequest::List);
        let retained = pair.create().await?;
        pair.settle_provider().await?;
        let before = list().await?;

        let received = consumer.test_hold_terminal_create_ack();
        let mut create = Box::pin(pair.create());
        let workspace = tokio::select! {
            name = received => name?,
            _ = &mut create => return Err("unacknowledged Create finished early".into()),
        };
        provider.test_pause_terminal_ready(true);
        let mut attach = Box::pin(consumer.attach_terminal(
            provider.address(), workspace.clone(), 80, 24,
        ));
        let started = wait_until(Duration::from_secs(5), || {
            provider.terminal_status()["attachment_process_owners"] == 1
        });
        tokio::select! {
            result = started => result?,
            result = &mut attach => return Err(format!("first attachment bypassed Ready: {result:?}").into()),
        }
        assert_eq!(consumer.terminal_status()["attachment_handles"], 0);

        provider.set_local_service_peer_rule(service_policy::Service::Terminal, peer, false).await?;
        assert!(tokio::time::timeout(Duration::from_secs(5), attach).await?.is_err());
        drop(create);
        pair.settle_provider().await?;
        provider.test_pause_terminal_ready(false);
        provider.set_local_service_peer_rule(service_policy::Service::Terminal, peer, true).await?;
        consumer.sync_services(provider.address()).await?;
        assert_eq!(list().await?, before, "only the acknowledged Create survives");

        let id = pair.attach(&retained).await?;
        consumer.detach_terminal(&id).await?;
        pair.settle_provider().await?;
        let mut filled = vec![retained];
        for _ in 1..miocube_native::terminal::MAX_WORKSPACES {
            filled.push(pair.create().await?);
        }
        assert!(pair.create().await.is_err(), "workspace limit was not enforced");
        for name in filled {
            assert_ne!(name, workspace);
            pair.end(&name).await?;
        }
        Ok::<_, ClientError>(())
    }
    .await;
    let cleanup = pair.close().await;
    finish(product, cleanup);
}

#[cfg(target_os = "linux")]
static USER_TMUX_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(target_os = "linux")]
struct TmuxSandboxGuard {
    tmpdir: PathBuf,
    prev_tmpdir: Option<std::ffi::OsString>,
    prev_tmux: Option<std::ffi::OsString>,
    _dir: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl TmuxSandboxGuard {
    fn enter() -> Result<Self, ClientError> {
        let dir = tempfile::tempdir()?;
        let tmpdir = dir.path().to_path_buf();
        let prev_tmpdir = std::env::var_os("TMUX_TMPDIR");
        let prev_tmux = std::env::var_os("TMUX");
        // SAFETY: Serialized by USER_TMUX_TEST_LOCK; other terminal_lifecycle tests
        // run in isolated `-S <dir>/server.sock` mode and ignore TMUX_TMPDIR/TMUX.
        unsafe {
            std::env::set_var("TMUX_TMPDIR", &tmpdir);
            std::env::remove_var("TMUX");
        }
        Ok(Self {
            tmpdir,
            prev_tmpdir,
            prev_tmux,
            _dir: dir,
        })
    }

    fn tmux(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        std::process::Command::new("tmux")
            .env("TMUX_TMPDIR", &self.tmpdir)
            .env_remove("TMUX")
            .args(args)
            .output()
    }
}

#[cfg(target_os = "linux")]
impl Drop for TmuxSandboxGuard {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        // SAFETY: Restoring process environment while still under USER_TMUX_TEST_LOCK.
        unsafe {
            match &self.prev_tmpdir {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
            match &self.prev_tmux {
                Some(value) => std::env::set_var("TMUX", value),
                None => std::env::remove_var("TMUX"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn read_window_collecting(
    client: &NativeClient,
    id: &str,
    needle: &[u8],
    forbidden: &[u8],
) -> Result<(), ClientError> {
    let started = Instant::now();
    let mut bytes = Vec::new();
    while started.elapsed() < Duration::from_secs(5) {
        let response = client.read_terminal(id, Duration::from_millis(100)).await?;
        if response["message"]["type"] == "bytes" {
            let chunk: Vec<u8> = serde_json::from_value(response["message"]["data"].clone())?;
            bytes.extend(chunk);
            if bytes.len() > 128 * 1024 {
                return Err("bounded output oracle exceeded".into());
            }
            if !forbidden.is_empty() && bytes.windows(forbidden.len()).any(|w| w == forbidden) {
                return Err(format!(
                    "cross-talk detected: unexpected output {:?}",
                    String::from_utf8_lossy(forbidden)
                )
                .into());
            }
            if bytes.windows(needle.len()).any(|w| w == needle) {
                return Ok(());
            }
        }
        if response["attached"] != true {
            return Err("terminal closed before expected output".into());
        }
    }
    Err("expected terminal output not observed within five monotonic seconds".into())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_default_tmux_named_native_exact_target_rename_and_base_index() {
    let _guard_lock = USER_TMUX_TEST_LOCK.lock().await;
    let sandbox = TmuxSandboxGuard::enter().expect("sandbox TMUX_TMPDIR");
    let mut pair = Pair::start_user_default("user-default")
        .await
        .expect("fresh user-default terminal pair");
    let product = async {
        // 1. Environment probe & provider config DTOs in production user-default mode.
        let env = pair.provider().terminal_environments_dto().await?;
        if env.platform != "linux" || !env.tmux_available || env.version.is_none() || !env.active_user_session {
            return Err(format!("unexpected linux terminal environments dto: {env:?}").into());
        }
        let cfg = pair.provider().terminal_provider_config();
        if !cfg.enabled || !cfg.directory.is_empty() || cfg.distribution.is_some() {
            return Err(format!("unexpected terminal provider config: {cfg:?}").into());
        }

        // 2. Unnamed creation uses tmux native session naming ("0").
        let native = pair.create().await?;
        if native != "0" {
            return Err(format!("expected tmux native name \"0\", got {native:?}").into());
        }
        if !pair.list().await?.contains(&native) {
            return Err("native workspace missing from list".into());
        }

        // 3. Simulate user tmux.conf with base-index 1 & pane-base-index 1.
        // Pin default-shell/default-command in the sandbox tmux server so host
        // interactive shells (e.g. zsh with slow rc/ZLE) do not interfere while
        // still exercising MioCube's production `directory == ""` user-default path.
        for args in [
            ["set-option", "-g", "base-index", "1"],
            ["set-option", "-g", "pane-base-index", "1"],
            ["set-option", "-g", "default-shell", "/bin/sh"],
            ["set-option", "-g", "default-command", "/bin/sh"],
        ] {
            let out = sandbox.tmux(&args)?;
            if !out.status.success() {
                return Err(format!(
                    "tmux {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                )
                .into());
            }
        }

        // 4. Named workspace "api-prod" create / base-index 1 verify / reconnect / resize.
        let prod = pair.create_named("api-prod").await?;
        if prod != "api-prod" {
            return Err(format!("expected \"api-prod\", got {prod:?}").into());
        }
        let windows_out = sandbox.tmux(&["list-windows", "-t", "=api-prod", "-F", "#{window_index}"])?;
        if !windows_out.status.success() || String::from_utf8_lossy(&windows_out.stdout).trim() != "1" {
            return Err(format!(
                "expected base-index 1 window for api-prod, got {:?}",
                String::from_utf8_lossy(&windows_out.stdout)
            )
            .into());
        }

        // 5. Duplicate name conflict must be rejected without destroying existing session.
        if pair.create_named("api-prod").await.is_ok() {
            return Err("duplicate named workspace creation was accepted".into());
        }

        let prod_id = pair
            .consumer()
            .attach_terminal(pair.provider().address(), "api-prod".into(), 80, 24)
            .await?["id"]
            .as_str()
            .ok_or("prod attachment id")?
            .to_owned();
        send(
            pair.consumer(),
            &prod_id,
            "stty -echo; prod_tag=KEEP_PROD; printf '%s_%s\\n' PROD BOOT\n",
        )
        .await?;
        read_until(pair.consumer(), &prod_id, b"PROD_BOOT").await?;

        // Resize must work with base-index 1 (no hardcoded :0).
        pair.consumer()
            .send_terminal(
                &prod_id,
                TerminalInput::Resize {
                    columns: 100,
                    rows: 30,
                },
            )
            .await?;
        wait_until(Duration::from_secs(5), || {
            sandbox
                .tmux(&[
                    "display-message",
                    "-p",
                    "-t",
                    "=api-prod:",
                    "#{window_width}x#{window_height}",
                ])
                .is_ok_and(|out| {
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).trim() == "100x30"
                })
        })
        .await?;

        // 6. Prefix-collision isolation: "api" vs "api-prod" concurrently must not cross-talk.
        let api = pair.create_named("api").await?;
        if api != "api" {
            return Err(format!("expected \"api\", got {api:?}").into());
        }
        let api_id = pair
            .consumer()
            .attach_terminal(pair.provider().address(), "api".into(), 80, 24)
            .await?["id"]
            .as_str()
            .ok_or("api attachment id")?
            .to_owned();
        send(
            pair.consumer(),
            &api_id,
            "stty -echo; api_tag=KEEP_API; printf '%s_%s\\n' API BOOT\n",
        )
        .await?;
        read_until(pair.consumer(), &api_id, b"API_BOOT").await?;

        send(pair.consumer(), &api_id, "printf 'ONLY_API_MSG\\n'\n").await?;
        send(pair.consumer(), &prod_id, "printf 'ONLY_PROD_MSG\\n'\n").await?;
        read_window_collecting(pair.consumer(), &api_id, b"ONLY_API_MSG", b"ONLY_PROD_MSG")
            .await?;
        read_window_collecting(pair.consumer(), &prod_id, b"ONLY_PROD_MSG", b"ONLY_API_MSG")
            .await?;

        // Resize "api" independently and verify "api-prod" stays at 100x30.
        pair.consumer()
            .send_terminal(
                &api_id,
                TerminalInput::Resize {
                    columns: 88,
                    rows: 22,
                },
            )
            .await?;
        wait_until(Duration::from_secs(5), || {
            sandbox
                .tmux(&[
                    "display-message",
                    "-p",
                    "-t",
                    "=api:",
                    "#{window_width}x#{window_height}",
                ])
                .is_ok_and(|out| {
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).trim() == "88x22"
                })
        })
        .await?;
        let prod_size = sandbox.tmux(&[
            "display-message",
            "-p",
            "-t",
            "=api-prod:",
            "#{window_width}x#{window_height}",
        ])?;
        if String::from_utf8_lossy(&prod_size.stdout).trim() != "100x30" {
            return Err(format!(
                "resizing api affected api-prod size: {:?}",
                String::from_utf8_lossy(&prod_size.stdout)
            )
            .into());
        }

        // Detach and reconnect to "api-prod" to verify retained state.
        pair.consumer().detach_terminal(&prod_id).await?;
        pair.consumer().detach_terminal(&api_id).await?;
        pair.settle_provider().await?;

        let prod_re = pair
            .consumer()
            .attach_terminal(pair.provider().address(), "api-prod".into(), 100, 30)
            .await?["id"]
            .as_str()
            .ok_or("prod reattach id")?
            .to_owned();
        send(
            pair.consumer(),
            &prod_re,
            "printf 'REATTACH=%s\\n' \"$prod_tag\"\n",
        )
        .await?;
        read_until(pair.consumer(), &prod_re, b"REATTACH=KEEP_PROD").await?;
        pair.consumer().detach_terminal(&prod_re).await?;
        pair.settle_provider().await?;

        // 7. Live rename via `tmux rename-session` must reflect immediately in list().
        let renamed = sandbox.tmux(&["rename-session", "-t", "=api", "api-renamed"])?;
        if !renamed.status.success() {
            return Err(format!(
                "tmux rename-session failed: {}",
                String::from_utf8_lossy(&renamed.stderr)
            )
            .into());
        }
        let listed = pair.list().await?;
        if !listed.iter().any(|name| name == "api-renamed")
            || listed.iter().any(|name| name == "api")
        {
            return Err(format!("rename-session not reflected in list: {listed:?}").into());
        }
        let renamed_id = pair
            .consumer()
            .attach_terminal(pair.provider().address(), "api-renamed".into(), 80, 24)
            .await?["id"]
            .as_str()
            .ok_or("renamed attach id")?
            .to_owned();
        send(
            pair.consumer(),
            &renamed_id,
            "printf 'RENAMED=%s\\n' \"$api_tag\"\n",
        )
        .await?;
        read_until(pair.consumer(), &renamed_id, b"RENAMED=KEEP_API").await?;
        pair.consumer().detach_terminal(&renamed_id).await?;
        pair.settle_provider().await?;

        // 8. End all workspaces explicitly.
        for name in ["api-renamed", "api-prod", native.as_str()] {
            pair.end(name).await?;
        }
        if !pair.list().await?.is_empty() {
            return Err("workspaces remained after explicit end".into());
        }

        // 9. Hot-reconfigure provider when no attachments are active.
        let disabled = pair
            .provider()
            .configure_terminal_provider(String::new(), None, false)
            .await?;
        if disabled.enabled {
            return Err("provider remained enabled after disable".into());
        }
        let isolated_dir = pair
            .root
            .join("reconfigured")
            .to_str()
            .ok_or("isolated dir")?
            .to_owned();
        let switched = pair
            .provider()
            .configure_terminal_provider(isolated_dir.clone(), None, true)
            .await?;
        if !switched.enabled || switched.directory != isolated_dir {
            return Err(format!("hot reconfigure did not take effect: {switched:?}").into());
        }
        Ok::<_, ClientError>(())
    }
    .await;
    let cleanup = pair.close().await;
    drop(sandbox);
    finish(product, cleanup);
}
