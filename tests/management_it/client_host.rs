//! Platform-host ownership through real shared commands, SDK connections and files.
use miopunch_native_probe::{
    client_host::{ClientHost, StartMode},
    native_client::ClientError,
    node_backup::NodeBackup,
    resources::ResourceConfig,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;

fn ensure(condition: bool, message: &'static str) -> Result<(), ClientError> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
async fn call(host: &ClientHost, mut request: Value) -> Result<Value, ClientError> {
    request["id"] = 1.into();
    let response = host.request(&request.to_string()).await;
    if response["ok"] != true {
        return Err(format!(
            "shared host command {} failed ({})",
            request["op"], response["error"]
        )
        .into());
    }
    Ok(response["result"].clone())
}

#[test]
fn native_host_retains_identity_excludes_duplicate_and_closes_pending_work()
-> Result<(), ClientError> {
    std::thread::Builder::new()
        .name("client-host-test".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("build tokio runtime")
                .block_on(run_native_host_lifecycle())
        })
        .expect("spawn test thread")
        .join()
        .expect("join test thread")
}

async fn run_native_host_lifecycle() -> Result<(), ClientError> {
    let (_temp, root) = match std::env::var_os("M121_HOST_PRIVATE") {
        Some(path) => (None, PathBuf::from(path)),
        None => {
            let dir = tempfile::tempdir()?;
            let path = dir.path().to_path_buf();
            (Some(dir), path)
        }
    };
    let (relay_server, relay) = match std::env::var("M121_HOST_LOCAL_RELAY") {
        Ok(url) => (None, url),
        Err(_) => {
            let mut relay_config = iroh_relay::server::ServerConfig::default();
            relay_config.relay = Some(iroh_relay::server::RelayConfig::new((
                std::net::Ipv4Addr::LOCALHOST,
                0,
            )));
            let server = iroh_relay::server::Server::spawn(relay_config).await?;
            let addr = server.http_addr().ok_or("local relay missing http addr")?;
            (Some(server), format!("http://{addr}/"))
        }
    };
    let config: ResourceConfig = serde_json::from_value(json!({
        "defaults":{"revision":2,"resources":[]},
        "replacement":[{"url":relay,"uses":["DataRelay"],"limitation":"owned platform host fixture"}],
        "disabled":[],"disabled_uses":["Observation","Lookup","Signaling"],
        "lan_discovery":"Disabled","port_mapping":"Disabled",
        "udp_direct_disabled":true,"tcp_direct_disabled":true
    }))?;
    let source = Arc::new(ClientHost::default());
    let member = Arc::new(ClientHost::default());
    let duplicate = ClientHost::default();
    let outcome = Box::pin(async {
        let ready = source.start(root.join("source"), StartMode::Create, config.clone()).await?;
        let source_address = ready["address"].clone();
        let source_id = ready["status"]["node"].clone();
        ensure(ready["status"]["stage"] == "AwaitingRecoverySave", "creation bypassed save gate")?;
        ensure(duplicate.start(root.join("source"), StartMode::Open, config.clone()).await.is_err(), "second host opened same directory")?;
        let password_path = root.join("card-password");
        std::fs::write(&password_path, "test-passphrase")?;
        call(&source, json!({"op":"export_recovery_card","path":root.join("card"),"password_path":password_path})).await?;
        call(&source, json!({"op":"acknowledge_recovery_saved"})).await?;
        let invite = root.join("invite");
        call(&source, json!({"op":"issue_precode","path":invite,"seconds":300,"max_uses":1})).await?;
        let joined = member.start(root.join("member"), StartMode::Join { invitation: std::fs::read_to_string(&invite)? }, config.clone()).await?;
        let identity = joined["status"]["node"].clone();
        ensure(identity != source_id, "new member reused source identity")?;
        ensure(call(&member, json!({"op":"request","path":invite})).await?["stage"] == "Complete", "member admission incomplete")?;
        ensure(call(&member, json!({"op":"ping","address":source_address})).await?["reply"] == "PONG", "member connection premise")?;
        let directory = root.join("receive");
        let member_rule = json!({"members":false,"guests":false,"allowed":[identity],"denied":[]});
        call(&source, json!({
            "op":"service_rule","provider":source_id,"service":"files","rule":member_rule
        })).await?;
        call(&source, json!({"op":"files_enable","directory":directory})).await?;
        call(&member, json!({"op":"service_sync","address":source_address})).await?;
        let input = root.join("actual-file.bin");
        let bytes = b"M121 actual SDK saved file\0\xff";
        std::fs::write(&input, bytes)?;
        let task = call(&member, json!({"op":"file_send","address":source_address,"path":input})).await?["task"].clone();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let status = call(&member, json!({"op":"files_status"})).await?;
                if status["tasks"].as_array().ok_or("task list missing")?.iter().any(|t| t["id"]==task && t["state"]=="complete") { break; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_,ClientError>(())
        }).await??;
        let files = std::fs::read_dir(&directory)?.collect::<Result<Vec<_>,_>>()?;
        ensure(files.len()==1 && std::fs::read(files[0].path())?==bytes, "independent saved file differs")?;
        // A real HTTP request is held by an owned target before host stop.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let target = format!("http://{}",listener.local_addr()?);
        call(&source, json!({
            "op":"service_rule","provider":source_id,"service":"web","rule":member_rule
        })).await?;
        call(&source, json!({"op":"web_enable","targets":[target]})).await?;
        call(&member, json!({"op":"service_sync","address":source_address})).await?;
        let pending_host = member.clone();
        let pending = tokio::spawn(async move {
            pending_host.request(&json!({"id":72,"op":"web_open","address":source_address,"url":format!("{target}/held")}).to_string()).await
        });
        let (mut socket,_) = tokio::time::timeout(Duration::from_secs(15),listener.accept()).await??;
        let mut request = [0;4096];
        let count = tokio::time::timeout(Duration::from_secs(5),socket.read(&mut request)).await??;
        ensure(request[..count].starts_with(b"GET /held "), "actual HTTP prerequisite missing")?;
        ensure(!pending.is_finished(), "request was not held before stop")?;
        let start = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10),member.stop()).await??;
        let pending_result = tokio::time::timeout(Duration::from_secs(2),pending).await??;
        ensure(pending_result["ok"]==false && !member.running().await, "stop did not settle pending request")?;
        println!("M121_HOST_CANCEL {}",json!({"actual_http_pending":true,"stop_seconds":start.elapsed().as_secs_f64(),"caller_failed_truthfully":true}));
        drop(socket); drop(listener);
        let reopened = member.start(root.join("member"),StartMode::Open,config.clone()).await?;
        ensure(reopened["status"]["node"]==identity && reopened["status"]["stage"]=="Complete", "reopen lost identity or membership")?;
        ensure(member.request("bad json").await["error"]=="invalid_command", "malformed control accepted")?;
        ensure(member.request(&" ".repeat(65537)).await["error"]=="invalid_command", "oversized control accepted")?;
        ensure(call(&member,json!({"op":"stop"})).await?["stopped"]==true, "stop response preceded close")?;
        let tcp_target = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let tcp_address = tcp_target.local_addr()?;
        let no_peers = call(&source, json!({
            "op":"forward_enable","protocol":"tcp","targets":[tcp_address]
        })).await?;
        ensure(
            no_peers["serve_rules"][0]["allowed_peers"] == json!([]),
            "omitting forwarding peers granted target access",
        )?;
        let granted = call(&source, json!({
            "op":"forward_enable","protocol":"tcp","targets":[tcp_address],"allowed_peers":[identity]
        })).await?;
        ensure(
            granted["serve_rules"][0]["allowed_peers"] == json!([identity]),
            "forwarding whitelist did not preserve the exact peer",
        )?;

        let capsule = root.join("replacement.json");
        let omitted = source.request(&json!({
            "id":73,"op":"replacement_prepare","path":capsule
        }).to_string()).await;
        ensure(
            omitted["error"] == "invalid_command" && source.running().await && !capsule.exists(),
            "missing replacement password path did not fail before pausing source",
        )?;
        call(&source, json!({
            "op":"replacement_prepare","path":capsule,"password_path":password_path
        })).await?;
        let backup = NodeBackup::import_encrypted(&std::fs::read_to_string(capsule)?, "test-passphrase")?;
        ensure(
            !source.running().await
                && backup.package.identity.to_string() == source_id.as_str().ok_or("missing source identity")?,
            "encrypted host backup did not pause and preserve the source identity",
        )?;
        println!("M121_HOST_CHAIN {}",json!({"duplicate_host_denied":true,"independent_saved_bytes":bytes.len(),"same_identity_reopened":true,"membership_retained":true,"explicit_stop_completed":true}));
        Ok::<_,ClientError>(())
    })
    .await;
    // Cleanup always executes, including assertion/error paths.
    let member_close = member.stop().await;
    let source_close = source.stop().await;
    let duplicate_close = duplicate.stop().await;
    if let Some(relay_server) = relay_server {
        let _ = relay_server.shutdown().await;
    }
    outcome?;
    member_close?;
    source_close?;
    duplicate_close?;
    Ok(())
}
