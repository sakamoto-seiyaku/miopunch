//! Thin manual-admission fixture. The web server never handles node material.
use std::{error::Error, sync::Arc};

use iroh::{RelayMode, endpoint::presets};
use iroh_base::TransportAddr;
use miopunch_native_probe::{
    admission_gate::{ADMISSION_REQUEST_ALPN, PRECODE_REQUEST_ALPN, ProtocolScope},
    admission_rotation::{ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN},
    control_protocol::AuthenticatedControl,
    native_network::NativeNetwork,
    offline_replica::REPLICA_ALPN,
    resources::{Resource, ResourceUse},
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

const BUSINESS: &[u8] = miopunch_native_probe::connection_coordinator::MEMBER_ALPN;

// Public transport observations only; never emit admission or node secrets.
fn paths(connection: &impl AuthenticatedControl) -> Vec<serde_json::Value> {
    connection
        .paths()
        .iter()
        .map(|path| {
            let stats = path.stats();
            let relay = match path.remote_addr() {
                TransportAddr::Relay(url) => Some(url.to_string()),
                _ => None,
            };
            json!({"relay":relay, "isRelay":path.is_relay(), "selected":path.is_selected(),
                "sentBytes":stats.udp_tx.bytes, "receivedBytes":stats.udp_rx.bytes})
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(args.len() == 3 || args.len() == 4) {
        return Err("usage: browser-network-native DATA_DIR RELAY_URL [TEST_CA_DER]".into());
    }
    let path = &args[1];
    let relay = &args[2];
    let node = if std::path::Path::new(path).exists() {
        NativeNetwork::open(path).await?
    } else {
        NativeNetwork::create(path).await?
    };
    let mut resources = node.resource_configuration()?;
    resources.import_trusted_replacement(vec![Resource {
        url: relay.clone(),
        uses: [ResourceUse::DataRelay].into(),
        limitation: "explicitly selected browser qualification relay; availability not guaranteed"
            .into(),
    }])?;
    node.save_resource_configuration(&resources)?;
    node.admission_gate()
        .register_protocol(BUSINESS, ProtocolScope::Member);
    node.admission_gate()
        .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
    #[cfg(feature = "rtc-probe")]
    let rtc_transport = miopunch_native_probe::rtc_transport::RtcTransport::new();
    #[cfg(feature = "rtc-probe")]
    node.admission_gate()
        .register_data_carrier(miopunch_native_probe::rtc_transport::TRANSPORT_ID);
    let mut builder = iroh::Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::custom([relay.parse()?]))
        .alpns(vec![
            ADMISSION_REQUEST_ALPN.to_vec(),
            PRECODE_REQUEST_ALPN.to_vec(),
            BUSINESS.to_vec(),
            REPLICA_ALPN.to_vec(),
            ADMISSION_ROTATION_ALPN.to_vec(),
            ROTATION_DELIVERY_ALPN.to_vec(),
        ]);
    if let Some(path) = args.get(3) {
        let cert = rustls::pki_types::CertificateDer::from(std::fs::read(path)?);
        builder = builder.ca_tls_config(iroh_relay::tls::CaTlsConfig::custom_roots(vec![cert]));
    }
    #[cfg(feature = "rtc-probe")]
    {
        builder = builder.add_custom_transport(Arc::new(rtc_transport.clone()));
    }
    let endpoint = node.bind_endpoint_with(builder).await?;
    tokio::time::timeout(std::time::Duration::from_secs(20), endpoint.online())
        .await
        .map_err(|_| "selected browser qualification relay unavailable")?;
    println!(
        "{}",
        json!({"event":"ready", "id":endpoint.id().to_string(), "relay":endpoint.addr().relay_urls().map(ToString::to_string).collect::<Vec<_>>(),
            "invitation":hex::encode(node.manual_invitation()?.encode())})
    );
    let node = Arc::new(tokio::sync::Mutex::new(node));
    let member_data = miopunch_native_probe::member_transport::MemberDataRelay::new(
        node.lock().await.admission_gate(),
    );
    let mut forward_member_data = false;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut handlers = tokio::task::JoinSet::new();
    let mut issued = None;
    #[cfg(feature = "replica-test-hooks")]
    let replica_fixture = Arc::new(tokio::sync::Mutex::new(
        None::<Vec<miopunch_native_probe::management_store::ManagementRecord>>,
    ));
    #[cfg(feature = "replica-test-hooks")]
    let mut fault_records = Vec::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let mut node = node.lock().await;
                match line.as_str() {
                    "approve" => {
                        for request in node.manual_requests().await? {
                            node.approve_manual_admission(&request).await?;
                        }
                        println!("{}", json!({"event":"approved", "count":node.status().applied_count}));
                    }
                    "member-data-enable" | "member-data-disable" => {
                        forward_member_data = line == "member-data-enable";
                        member_data.set_enabled(forward_member_data);
                        println!("{}", json!({"event":line,"activeLinks":member_data.active_links()}));
                    }
                    #[cfg(feature="replica-test-hooks")]
                    "pending-rejections" | "pending-rejections-wire" => {
                        use p2panda_auth::{Access, GroupsExtensionArgs, group::{GroupAction, GroupMember}};
                        use p2panda_core::{Hash, Header, SigningKey};
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        use miopunch_native_probe::management_store::ManagementRecord;
                        let key = SigningKey::from_bytes(&std::fs::read(std::path::Path::new(path).join("node.key"))?.try_into().map_err(|_| "key length")?);
                        let anchor = node.status().anchor;
                        let before = node.management_history().await?;
                        let dependency = Hash::digest(before.last().ok_or("empty history")?.header());
                        let member = SigningKey::generate().verifying_key();
                        let candidate = SigningKey::generate().verifying_key();
                        let log_id = rand::random();
                        let predecessor = Header::<ManagementExtension>::builder().build(&key, ManagementExtension {
                            version: 1, log_id, group: GroupsExtensionArgs {
                                group_id: anchor.root, dependencies: vec![dependency],
                                action: GroupAction::Add { member: GroupMember::Individual(member), access: Access::read() },
                            },
                        }).encode();
                        let predecessor_id = Hash::digest(&predecessor);
                        let policy = Header::<ManagementExtension>::builder().build(&key, ManagementExtension {
                            version: 1, log_id: rand::random(), group: GroupsExtensionArgs {
                                group_id: anchor.root, dependencies: vec![predecessor_id],
                                action: GroupAction::Add { member: GroupMember::Individual(candidate), access: Access::manage() },
                            },
                        }).encode();
                        let group = Header::<ManagementExtension>::builder().build(&SigningKey::generate(), ManagementExtension {
                            version: 1, log_id: rand::random(), group: GroupsExtensionArgs {
                                group_id: anchor.root, dependencies: vec![predecessor_id],
                                action: GroupAction::Add { member: GroupMember::Individual(candidate), access: Access::read() },
                            },
                        }).encode();
                        let log = Header::<ManagementExtension>::builder().seq_num(1).backlink(Some(predecessor_id)).build(&key, ManagementExtension {
                            version: 1, log_id: rand::random(), group: GroupsExtensionArgs {
                                group_id: anchor.root, dependencies: vec![predecessor_id],
                                action: GroupAction::Promote { member: GroupMember::Individual(member), access: Access::manage() },
                            },
                        }).encode();
                        node.ingest_management_record(&predecessor, None).await?;
                        if line == "pending-rejections-wire" {
                            let originals = [&policy, &group, &log];
                            let mut pages: Vec<_> = originals.into_iter().cycle().take(128)
                                .map(|header| ManagementRecord::new(header.clone(), None)).collect();
                            pages.push(ManagementRecord::new(predecessor.clone(), None));
                            *replica_fixture.lock().await = Some(pages);
                        }
                        let rejected: Vec<_> = [policy, group, log].iter().map(|header| {
                            json!({"id": Hash::digest(header).to_string(), "header": hex::encode(header)})
                        }).collect();
                        println!("{}", json!({"event":"pending-rejections", "predecessor":{
                            "id":predecessor_id.to_string(),"header":hex::encode(predecessor)},
                            "rejected":rejected,
                            "member":member.to_string(),"candidate":candidate.to_string()}));
                    }
                    #[cfg(feature="replica-test-hooks")]
                    "prepare-faults" => {
                        use p2panda_auth::{Access,GroupsExtensionArgs,group::{GroupAction,GroupMember}};
                        use p2panda_core::{Hash,Header,SigningKey};
                        use miopunch_native_probe::{management_auth::ManagementExtension,management_store::ManagementRecord};
                        let key=SigningKey::from_bytes(&std::fs::read(std::path::Path::new(path).join("node.key"))?.try_into().map_err(|_|"key length")?);
                        let history=node.management_history().await?;
                        let mut dependency=Hash::digest(history.last().ok_or("empty history")?.header());
                        fault_records.clear();
                        for log_id in [[1;16],[0;16]] {
                            let body=b"original author body retained by browser";
                            let header=Header::<ManagementExtension>::builder().body(body).build(&key,ManagementExtension {
                                version:1,log_id,group:GroupsExtensionArgs {group_id:node.status().anchor.root,
                                action:GroupAction::Add{member:GroupMember::Individual(SigningKey::generate().verifying_key()),access:Access::read()},dependencies:vec![dependency]}
                            }).encode();
                            dependency=node.ingest_management_record(&header,Some(body)).await?;
                            fault_records.push(ManagementRecord::new(header,Some(body)));
                        }
                        println!("{}",json!({"event":"prepared","records":fault_records.iter().map(|record|Hash::digest(record.header()).to_string()).collect::<Vec<_>>() }));
                    }
                    #[cfg(feature="replica-test-hooks")]
                    "fixture-missing-body" | "fixture-child-only" | "fixture-reversed-duplicates" | "fixture-normal" => {
                        use miopunch_native_probe::management_store::ManagementRecord;
                        if line != "fixture-normal" && fault_records.len()!=2 {return Err("prepare faults first".into());}
                        *replica_fixture.lock().await=match line.as_str() {
                            "fixture-missing-body"=>Some(vec![ManagementRecord::new(fault_records[0].header().to_vec(),None)]),
                            "fixture-child-only"=>Some(vec![fault_records[1].clone()]),
                            "fixture-reversed-duplicates"=>Some(vec![fault_records[1].clone(),fault_records[0].clone(),fault_records[1].clone()]),
                            _=>None,
                        };
                        println!("{}",json!({"event":"fixture","mode":line}));
                    }
                    "issue" => {
                        let expires=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs()+3600;
                        let code=node.issue_precode(expires,Some(1)).await?;
                        issued=Some(code);

                        println!("{}",json!({"event":"issued","code":hex::encode(code.encode())}));
                    }
                    "usage" => {
                        let usage=node.precode_usage(&issued.ok_or("no code")?).await?;
                        println!("{}",json!({"event":"usage","uses":usage,"count":node.status().applied_count}));
                    }
                    #[cfg(feature = "replica-test-hooks")]
                    "rotation-history" => {
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        use p2panda_auth::{
                            Access, GroupsExtensionArgs,
                            group::{GroupAction, GroupMember},
                        };
                        use p2panda_core::{Hash, Header, SigningKey};
                        let saved = std::fs::read(std::path::Path::new(path).join("genesis.credential"))?;
                        let key = SigningKey::from_bytes(&saved[..32].try_into()?);
                        let body = vec![0; 6 * 1024 * 1024];
                        let mut ids = Vec::new();
                        for _ in 0..3 {
                            let history = node.management_history().await?;
                            let header = Header::<ManagementExtension>::builder()
                                .body(&body)
                                .build(
                                    &key,
                                    ManagementExtension {
                                        version: 1,
                                        log_id: rand::random(),
                                        group: GroupsExtensionArgs {
                                            group_id: node.status().anchor.root,
                                            action: GroupAction::Promote {
                                                member: GroupMember::Individual(node.status().node_id),
                                                access: Access::manage(),
                                            },
                                            dependencies: history
                                                .iter()
                                                .map(|record| Hash::digest(record.header()))
                                                .collect(),
                                        },
                                    },
                                )
                                .encode();
                            ids.push(
                                node.ingest_management_record(&header, Some(&body))
                                    .await?
                                    .to_string(),
                            );
                        }
                        println!(
                            "{}",
                            json!({"event":"rotation-history", "ids":ids,"body_bytes":body.len()*3,
                            "count":node.status().applied_count})
                        );
                    }
                    "rotation-begin" | "rotation-finish" => {
                        use miopunch_native_probe::genesis_recovery::GenesisCredential;
                        use p2panda_core::Hash;
                        let saved = std::fs::read(std::path::Path::new(path).join("genesis.credential"))?;
                        let credential = GenesisCredential::from_saved(
                            saved[..32].try_into()?,
                            Hash::from_bytes(saved[32..].try_into()?),
                        );
                        let mut session = node.begin_management_session();
                        node.elevate_genesis(&mut session, credential, std::time::Duration::from_secs(60))?;
                        let progress = if line == "rotation-begin" {
                            node.begin_admission_rotation(&mut session).await?
                        } else {
                            node.finish_admission_rotation(&mut session).await?
                        };
                        println!(
                            "{}",
                            json!({"event":"rotation-decision", "id":hex::encode(progress.id),
                            "generation":progress.generation,"stage":format!("{:?}",progress.stage),
                            "acknowledged":progress.acknowledged.len(),"retained":progress.retained.len()})
                        );
                    }
                    "rotation-progress" => {
                        let progress = node.rotation_progress().await?;
                        println!(
                            "{}",
                            json!({"event":"rotation-progress", "generation":progress.as_ref().map(|p|p.generation),
                            "stage":progress.as_ref().map(|p|format!("{:?}",p.stage)),
                            "acknowledged":progress.as_ref().map(|p|p.acknowledged.len()),
                            "retained":progress.as_ref().map(|p|p.retained.len())})
                        );
                    }
                    command if command.starts_with("rotation-deliver ") => {
                        let target =
                            iroh::EndpointAddr::new(command[17..].parse()?).with_relay_url(relay.parse()?);
                        let delivered: Result<(), Box<dyn Error>> = async {
                            let connection = endpoint
                                .connect_control(target, ADMISSION_ROTATION_ALPN)
                                .await?;
                            let result = node.distribute_admission_rotation(&connection).await;
                            connection.close(0u32.into(), b"rotation fixture contact ended");
                            result?;
                            Ok(())
                        }
                        .await;
                        println!(
                            "{}",
                            json!({"event":"rotation-delivery", "ok":delivered.is_ok(),
                            "failure":delivered.err().map(|e|e.to_string())})
                        );
                    }
                    #[cfg(feature = "replica-test-hooks")]
                    #[cfg(feature = "replica-test-hooks")]
                    command if command.starts_with("history-scaling ") => {
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        use p2panda_auth::{
                            Access, GroupsExtensionArgs,
                            group::{GroupAction, GroupMember},
                        };
                        use p2panda_core::{Hash, Header, SigningKey};
                        let mut arguments = command.split_whitespace().skip(1);
                        let count: usize = arguments.next().ok_or("history count missing")?.parse()?;
                        let body_bytes: usize = arguments.next().ok_or("history body size missing")?.parse()?;
                        if arguments.next().is_some() || !(1..=512).contains(&count) || !(1..=65536).contains(&body_bytes) {
                            return Err("history-scaling COUNT(1..512) BODY_BYTES(1..65536)".into());
                        }
                        let credential = std::fs::read(std::path::Path::new(path).join("genesis.credential"))?;
                        let key = SigningKey::from_bytes(&credential[..32].try_into()?);
                        let mut dependency = Hash::digest(node.management_history().await?.last().ok_or("empty history")?.header());
                        let body = vec![0x5a; body_bytes];
                        let mut records = Vec::with_capacity(count);
                        for _ in 0..count {
                            // LogSync sorts logs. Keep normal delivery causal and
                            // every log-ID integer the same encoded width.
                            let index = node.status().applied_count;
                            let mut log_id = [0xa5; 16];
                            log_id[14] = 24 + (index / 128) as u8;
                            log_id[15] = 128 + (index % 128) as u8;
                            let header = Header::<ManagementExtension>::builder().body(&body).build(&key, ManagementExtension {
                                version: 1, log_id,
                                group: GroupsExtensionArgs {
                                    group_id: node.status().anchor.root,
                                    action: GroupAction::Promote {
                                        member: GroupMember::Individual(node.status().node_id),
                                        access: Access::manage(),
                                    },
                                    dependencies: vec![dependency],
                                },
                            }).encode();
                            dependency = node.ingest_management_record(&header, Some(&body)).await?;
                            records.push(json!({"id": dependency.to_string(), "header": hex::encode(header)}));
                        }
                        println!("{}", json!({"event":"history-scaling", "records": records,
                            "body_bytes": body_bytes, "members": node.status().members.len(), "count": node.status().applied_count}));
                    }
                    "large-history" => {
                        use p2panda_auth::{Access, GroupsExtensionArgs, group::{GroupAction, GroupMember}};
                        use p2panda_core::{Hash, Header, SigningKey};
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        let key = SigningKey::from_bytes(&std::fs::read(std::path::Path::new(path).join("node.key"))?
                            .try_into().map_err(|_| "key length")?);
                        let body = vec![0; 6 * 1024 * 1024];
                        let mut ids = Vec::new();
                        let mut headers = Vec::new();
                        for _ in 0..3 {
                            let history = node.management_history().await?;
                            let header = Header::<ManagementExtension>::builder().body(&body).build(&key, ManagementExtension {
                                version: 1, log_id: rand::random(),
                                group: GroupsExtensionArgs {
                                    group_id: node.status().anchor.root,
                                    action: GroupAction::Add {
                                        member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                                        access: Access::read(),
                                    },
                                    dependencies: history.iter().map(|record| Hash::digest(record.header())).collect(),
                                },
                            }).encode();
                            headers.push(hex::encode(&header));
                            ids.push(node.ingest_management_record(&header, Some(&body)).await?.to_string());
                        }
                        println!("{}", json!({"event":"large-history","ids":ids,"headers":headers,"body_bytes":body.len()*3,
                            "count":node.status().applied_count}));
                    }
                    "record" => {
                        use p2panda_auth::{Access,GroupsExtensionArgs,group::{GroupAction,GroupMember}};
                        use p2panda_core::{Hash,Header,SigningKey};
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        let key=SigningKey::from_bytes(&std::fs::read(std::path::Path::new(path).join("node.key"))?.try_into().map_err(|_|"key length")?);
                        let history=node.management_history().await?;
                        let body=b"original-author browser replica body";
                        let header=Header::<ManagementExtension>::builder().body(body).build(&key,ManagementExtension {
                            version:1,log_id:rand::random(),group:GroupsExtensionArgs {group_id:node.status().anchor.root,
                            action:GroupAction::Add{member:GroupMember::Individual(SigningKey::generate().verifying_key()),access:Access::read()},dependencies:history.iter().map(|record|Hash::digest(record.header())).collect()}
                        }).encode();
                        let record=node.ingest_management_record(&header,Some(body)).await?;
                        println!("{}", json!({"event":"record", "record":record.to_string()}));
                    }
                    "status" => {
                        let status = node.status();
                        println!("{}", json!({"event":"status", "count":status.applied_count,
                            "members":status.members.iter().map(|(id,_)|id.to_string()).collect::<Vec<_>>(),
                            "requests":node.manual_requests().await?.len()}));
                    }
                    command if command.starts_with("remove-record ") => {
                        use p2panda_auth::{GroupsExtensionArgs,group::{GroupAction,GroupMember}};
                        use p2panda_core::{Header,SigningKey,Hash};
                        use miopunch_native_probe::management_auth::ManagementExtension;
                        let target=command[14..].parse()?;
                        let key=SigningKey::from_bytes(&std::fs::read(std::path::Path::new(path).join("node.key"))?.try_into().map_err(|_|"key length")?);
                        let history=node.management_history().await?;
                        let header=Header::<ManagementExtension>::builder().build(&key,ManagementExtension{version:1,log_id:rand::random(),group:GroupsExtensionArgs{
                            group_id:node.status().anchor.root,action:GroupAction::Remove{member:GroupMember::Individual(target)},dependencies:history.iter().map(|record|Hash::digest(record.header())).collect()
                        }}).encode();
                        println!("{}",json!({"event":"removal-record","header":hex::encode(header)}));
                    }
                    "stop" => break,
                    _ => return Err("unknown fixture command".into()),
                }
            },
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let node = node.clone();
                let member_data = forward_member_data.then(|| member_data.clone());
                #[cfg(feature = "rtc-probe")]
                let rtc_endpoint = endpoint.clone();
                #[cfg(feature = "rtc-probe")]
                let rtc_transport = rtc_transport.clone();
                #[cfg(feature="replica-test-hooks")]
                let replica_fixture=replica_fixture.clone();
                handlers.spawn(async move {
                    let mut accepting = incoming.with_caller_deadline(n0_future::time::Instant::now() + std::time::Duration::from_secs(60)).accept()?;
                    let alpn = accepting.alpn().await?;
                    if matches!(alpn.as_slice(), ADMISSION_REQUEST_ALPN | PRECODE_REQUEST_ALPN) {
                        let control = Arc::new(accepting.into_control().await?);
                        let stage = if alpn == PRECODE_REQUEST_ALPN {
                            node.lock().await.serve_precode_admission(&control).await?
                        } else {
                            node.lock().await.serve_manual_admission(&control).await?
                        };
                        println!("{}", json!({"event":"admission", "stage":format!("{stage:?}"), "paths":paths(&control)}));
                        control.closed().await;
                        return Ok(());
                    }
                    if matches!(alpn.as_slice(), ADMISSION_ROTATION_ALPN | ROTATION_DELIVERY_ALPN) {
                        let connection = accepting.into_control().await?;
                        let progress = node.lock().await.receive_admission_rotation(&connection).await?;
                        println!("{}", json!({"event":"rotation-received", "generation":progress.generation,
                            "stage":format!("{:?}",progress.stage)}));
                        connection.revocation_handle().closed().await;
                        return Ok(());
                    }
                    let connection = accepting.await?;
                    let result: Result<(), Box<dyn Error + Send + Sync>> = async {
                        if connection.alpn() == REPLICA_ALPN {
                            #[cfg(feature="replica-test-hooks")]
                            {
                                let fixture=replica_fixture.lock().await.clone();
                                if let Some(records)=fixture {
                                    node.lock().await.serve_replica_fixture(&connection,&records).await?;
                                } else {node.lock().await.serve_replica(&connection).await?;}
                            }
                            #[cfg(not(feature="replica-test-hooks"))]
                            node.lock().await.serve_replica(&connection).await?;
                            println!("{}", json!({"event":"replica", "paths":paths(&connection)}));
                            connection.closed().await;
                        } else if let Some(member_data) = member_data {
                            let _link = member_data.accept_link(&connection, std::time::Duration::from_secs(60)).await?;
                            connection.closed().await;
                        } else {
                            #[cfg(feature = "rtc-probe")]
                            {
                                let gate = node.lock().await.admission_gate().clone();
                                let mut streams = tokio::task::JoinSet::new();
                                loop {
                                    tokio::select! { biased;
                                        _ = connection.closed() => break,
                                        incoming = connection.accept_bi() => {
                                            let (send, recv) = incoming?;
                                            let endpoint = rtc_endpoint.clone();
                                            let member = connection.clone();
                                            let gate = gate.clone();
                                            let transport = rtc_transport.clone();
                                            streams.spawn(async move { miopunch_native_probe::rtc_member::serve_stream(endpoint.id(), member, gate, transport, send, recv).await });
                                        },
                                        Some(result) = streams.join_next(), if !streams.is_empty() => {
                                            if let Ok(Err(error)) = result { eprintln!("owned member stream: {error}"); }
                                        },
                                    }
                                }
                                // Original-M close wakes RTC and ordinary readers. Give the
                                // owned actors a bounded cleanup interval before forced abort.
                                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                                    while streams.join_next().await.is_some() {}
                                }).await;
                                streams.abort_all();
                                while streams.join_next().await.is_some() {}
                            }
                            #[cfg(not(feature = "rtc-probe"))]
                            {
                            let (mut send, mut recv) = connection.accept_bi().await?;
                            let request = recv.read_to_end(65536).await?;
                            send.write_all(&request).await?;
                            send.finish()?;
                            println!("{}", json!({"event":"business", "bytes":request.len(), "paths":paths(&connection)}));
                            connection.closed().await;
                            }
                        }
                        Ok(())
                    }.await;
                    if result.is_err() { connection.close(0u32.into(), b"fixture request failed"); }
                    result
                });
            },
            Some(result) = handlers.join_next(), if !handlers.is_empty() => {
                if let Err(error) = result? { eprintln!("browser fixture request: {error}"); }
            }
        }
    }
    endpoint.close().await;
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
    Arc::try_unwrap(node)
        .map_err(|_| "fixture node still owned")?
        .into_inner()
        .close()
        .await;
    Ok(())
}
