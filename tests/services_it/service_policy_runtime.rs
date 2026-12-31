//! Actual Native hosts and an ordinary member carrying a signed correction.
//! No private node key, process interposition, alternate data plane or SDK hook.
use crate::common::{grant_member_service, local_direct_resource_config, spawn_local_relay_config};
use miocube_native::{
    admission_gate::ProtocolScope,
    data_stream::DataStream,
    file_transfer::{FileState, FileTaskStatus},
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
    management_store::ManagementStore,
    native_client::NativeClient,
    native_network::NativeNetwork,
    recovery_card::RecoveryCard,
    resources::{ResourceConfig, ResourceEndpoint, ResourceUse},
    service_policy::{POLICY_ALPN, Service, ServiceRule, now},
    service_protocol::{ManagementRecords, ServiceBundle},
};
use p2panda_auth::{
    Access, GroupsExtensionArgs,
    group::{GroupAction, GroupMember},
};
use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::{Read, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
fn ensure(condition: bool, message: &str) -> Result<()> {
    if !condition {
        return Err(std::io::Error::other(message).into());
    }
    Ok(())
}

async fn records(path: &Path, anchor: NetworkAnchor) -> Result<ManagementRecords> {
    let store = ManagementStore::open(path.join("management.sqlite"), anchor).await?;
    let records = store
        .applied_records()
        .await?
        .iter()
        .map(|record| (record.header().to_vec(), record.body().map(Vec::from)))
        .collect();
    store.close().await;
    Ok(records)
}
fn correction(
    card: &RecoveryCard,
    records: &ManagementRecords,
    administrator: VerifyingKey,
) -> Result<Vec<u8>> {
    let auth = ManagementAuth::replay_records(card.anchor(), records)?;
    let key = SigningKey::from_bytes(&card.credential().0);
    Ok(Header::builder()
        .build(
            &key,
            ManagementExtension {
                version: 1,
                log_id: *SigningKey::generate()
                    .as_bytes()
                    .first_chunk::<16>()
                    .unwrap(),
                group: GroupsExtensionArgs {
                    group_id: card.anchor().root,
                    dependencies: auth.tips(),
                    action: GroupAction::Demote {
                        member: GroupMember::Individual(administrator),
                        access: Access::read(),
                    },
                },
            },
        )
        .encode())
}
async fn joined(
    issuer: &NativeClient,
    path: &Path,
    resources: ResourceConfig,
) -> Result<NativeClient> {
    let invitation = issuer.issue_precode(now() + 3600, Some(1)).await?;
    let node = NativeClient::join_with_resources(path, &invitation, Ipv4Addr::LOCALHOST, resources)
        .await?;
    ensure(
        node.request_admission(&invitation).await?
            == miocube_native::manual_admission::AdmissionStage::Complete,
        "ordinary admission incomplete",
    )?;
    Ok(node)
}
async fn task(node: &NativeClient, id: &str, progress: bool) -> Result<FileTaskStatus> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(task) = node.file_tasks().into_iter().find(|task| task.id == id) {
            if if progress {
                task.bytes > 0 && task.state == FileState::Transferring
            } else {
                task.state.terminal()
            } {
                return Ok(task);
            }
            if progress && task.state.terminal() {
                return Err(std::io::Error::other(format!(
                    "progress prerequisite ended: {:?}",
                    task.state
                ))
                .into());
            }
        }
        ensure(
            tokio::time::Instant::now() < deadline,
            "real file task did not reach the required state",
        )?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
fn hash(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
async fn saved(
    source: &NativeClient,
    destination: &NativeClient,
    input: &Path,
    directory: &Path,
) -> Result<()> {
    let id = source.send_file(destination.address(), input).await?;
    let sent = task(source, &id, false).await?;
    let received = task(destination, &id, false).await?;
    ensure(
        sent.state == FileState::Complete && received.receipt == sent.receipt,
        "real saved receipt missing",
    )?;
    let receipt = received
        .receipt
        .ok_or_else(|| std::io::Error::other("receiver receipt absent"))?;
    let output = directory.join(&receipt.saved_name);
    ensure(
        hash(&output)? == hash(input)? && receipt.sha256 == hash(input)?,
        "independent saved SHA256 differs",
    )?;
    fs::remove_file(output)?;
    Ok(())
}

#[derive(Default)]
struct Hosts {
    receiver: Option<NativeClient>,
    provider: Option<NativeClient>,
    carrier: Option<NativeClient>,
    carrier_network: Option<NativeNetwork>,
    carrier_resources: Option<miocube_native::resources::ResourceEndpoint>,
}
impl Hosts {
    async fn cleanup(&mut self) -> Vec<String> {
        let mut errors = vec![];
        for node in [&self.provider, &self.receiver, &self.carrier]
            .into_iter()
            .flatten()
        {
            for task in node
                .file_tasks()
                .into_iter()
                .filter(|task| !task.state.terminal())
            {
                let _ = node.cancel_file(&task.id);
            }
        }
        if let Some(resources) = self.carrier_resources.take() {
            resources.close().await;
        }
        if let Some(node) = self.carrier_network.take() {
            node.close().await;
        }
        for node in [&mut self.provider, &mut self.carrier, &mut self.receiver] {
            if let Some(node) = node.take() {
                if let Err(error) = node.close().await {
                    errors.push(error.to_string());
                }
            }
        }
        errors
    }
}
async fn native_case(hosts: &mut Hosts, directory: &Path, obsolete_policy: bool) -> Result<Value> {
    let receiver_path = directory.join("receiver");
    let carrier_path = directory.join("carrier");
    let provider_path = directory.join("provider");
    let received = directory.join("received");
    let (_relay, _, resources) = spawn_local_relay_config(true).await;
    hosts.receiver = Some(
        NativeClient::create_with_resources(&receiver_path, Ipv4Addr::LOCALHOST, resources.clone())
            .await?,
    );
    let receiver = hosts.receiver.as_ref().unwrap();
    let card = RecoveryCard::import_encrypted(
        &receiver
            .export_recovery_card(Some("test-passphrase"))
            .await?,
        "test-passphrase",
    )?;
    receiver.acknowledge_recovery_saved().await?;
    receiver.enable_files(&received).await?;
    let receiver_id = receiver.status().await.node.node_id;
    hosts.carrier = Some(joined(receiver, &carrier_path, resources.clone()).await?);
    let carrier = hosts.carrier.as_ref().unwrap();
    let carrier_id = carrier.status().await.node.node_id;
    // Persist the carrier's grant on the common branch so it can still send
    // after correction without importing any policy from the removed provider.
    let receiver_rule = grant_member_service(receiver, Service::Files, [carrier_id]).await?;
    carrier.sync_services(receiver.address()).await?;
    hosts.carrier.take().unwrap().close().await?;
    let common = records(&carrier_path, card.anchor()).await?;
    let demotion = correction(&card, &common, receiver_id)?;
    hosts.provider = Some(joined(receiver, &provider_path, resources).await?);
    let provider = hosts.provider.as_ref().unwrap();
    let provider_id = provider.status().await.node.node_id;
    receiver
        .set_service_rule(
            receiver_id,
            Service::Files,
            Some(receiver_rule),
            ServiceRule {
                allowed: [carrier_id, provider_id].into(),
                ..Default::default()
            },
        )
        .await?;
    grant_member_service(provider, Service::Files, [receiver_id]).await?;
    provider
        .enable_files(directory.join("provider-received"))
        .await?;
    provider.sync_services(receiver.address()).await?;
    let small = directory.join("source-small.bin");
    fs::write(&small, b"actual save")?;
    saved(provider, receiver, &small, &received)
        .await
        .map_err(|error| std::io::Error::other(format!("provider baseline save: {error}")))?;
    let incoming_services = if obsolete_policy {
        provider.disable_files().await?;
        serde_json::from_slice(&fs::read(provider_path.join("services.records"))?)?
    } else {
        vec![]
    };
    hosts.carrier_network = Some(NativeNetwork::open(&carrier_path).await?);
    let network = hosts.carrier_network.as_mut().unwrap();
    network.ingest_management_record(&demotion, None).await?;
    network
        .admission_gate()
        .register_protocol(POLICY_ALPN, ProtocolScope::Member);
    hosts.carrier_resources = Some(
        network
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await?,
    );
    let resources = hosts.carrier_resources.as_ref().unwrap();
    let connection = resources.connect(receiver.address(), POLICY_ALPN).await?;
    let mut stream = DataStream::open(&connection).await?;
    let large = directory.join("source-live.bin");
    let block: Vec<_> = (0..65536).map(|index| (index % 251) as u8).collect();
    {
        let mut file = fs::File::create(&large)?;
        for _ in 0..8192 {
            file.write_all(&block)?;
        }
        file.sync_all()?;
    }
    let id = provider.send_file(receiver.address(), &large).await?;
    let progress = task(receiver, &id, true).await?;
    ensure(
        progress.bytes < progress.size,
        "large source completed before correction",
    )?;
    let mut management = common;
    management.push((demotion.clone(), None));
    ServiceBundle {
        management,
        services: incoming_services,
    }
    .write(&mut stream)
    .await?;
    stream.finish()?;
    let reply = ServiceBundle::read(&mut stream).await;
    connection.close(0u32.into(), b"correction probe ended");
    let status = receiver.status().await;
    ensure(
        !status.node.members.iter().any(|(id, _)| *id == provider_id),
        "valid StrongRemove correction was blocked by service history",
    )?;
    ensure(
        !status
            .node
            .members
            .contains(&(receiver_id, Access::manage())),
        "demotion did not enter the actual host",
    )?;
    ensure(
        reply.is_ok() != obsolete_policy,
        "control reply does not distinguish accepted/rejected accompanying policy",
    )?;
    let sent = task(provider, &id, false).await?;
    let stopped = task(receiver, &id, false).await?;
    ensure(
        sent.state != FileState::Complete
            && stopped.state != FileState::Complete
            && sent.receipt.is_none()
            && stopped.receipt.is_none(),
        "revoked transfer acquired a receipt",
    )?;
    ensure(
        stopped.bytes > 0
            && stopped.bytes < stopped.size
            && fs::read_dir(&received)?.next().is_none(),
        "real stopped transfer retained saved or partial bytes",
    )?;
    ensure(
        receiver.files_enabled(),
        "revocation disabled the entire service",
    )?;
    hosts.carrier_resources.take().unwrap().close().await;
    hosts.carrier_network.take().unwrap().close().await;
    hosts.carrier = Some(NativeClient::open(&carrier_path, Ipv4Addr::LOCALHOST).await?);
    saved(hosts.carrier.as_ref().unwrap(), receiver, &small, &received)
        .await
        .map_err(|error| std::io::Error::other(format!("carrier post-correction save: {error}")))?;
    Ok(
        json!({"case":if obsolete_policy {"incoming_obsolete_policy"} else {"retained_declaration"},
        "actualBytesBeforeCorrection":progress.bytes,"actualBytesAtStop":stopped.bytes,"noReceipt":true,
        "independentDirectoryEmpty":true,"serviceStillEnabled":true,"baselineAndPostCorrectionSavedHashes":true,
        "managementSavedDespitePolicyRejection":obsolete_policy,"controlReplyAccepted":reply.is_ok()}),
    )
}
async fn run_native(obsolete: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::default();
    let result = native_case(&mut hosts, directory.path(), obsolete).await;
    let cleanup = hosts.cleanup().await;
    println!(
        "{}",
        json!({"runtimeQualification":result.as_ref().ok(),"error":result.as_ref().err().map(ToString::to_string),"cleanupErrors":cleanup})
    );
    assert!(cleanup.is_empty(), "owned Native host cleanup failed");
    assert!(result.is_ok(), "{}", result.err().unwrap());
    directory.close().unwrap();
}
#[tokio::test]
async fn native_retained_declaration_cannot_block_a_live_strong_remove() {
    run_native(false).await;
}
#[tokio::test]
async fn native_rejected_policy_cannot_block_a_live_strong_remove() {
    run_native(true).await;
}

#[cfg(feature = "nat-lab-test-hooks")]
struct SmallSource(Vec<u8>);
#[cfg(feature = "nat-lab-test-hooks")]
impl miocube_native::file_transfer::FileSource for SmallSource {
    fn read_at(
        &mut self,
        offset: u64,
        length: usize,
    ) -> miocube_native::file_transfer::FileFuture<'_, Vec<u8>> {
        Box::pin(async move { Ok(self.0[offset as usize..offset as usize + length].to_vec()) })
    }
}

#[cfg(feature = "nat-lab-test-hooks")]
async fn metadata_case(hosts: &mut Hosts, directory: &Path) -> Result<Value> {
    use miocube_native::file_transfer::{FileError, FileOffer, send_file};
    let received = directory.join("received");
    let peer_received = directory.join("peer-received");
    let peer_path = directory.join("peer");
    let requester_path = directory.join("requester");
    let resources = local_direct_resource_config();
    hosts.receiver = Some(
        NativeClient::create_with_resources(
            directory.join("receiver"),
            Ipv4Addr::LOCALHOST,
            resources.clone(),
        )
        .await?,
    );
    let receiver = hosts.receiver.as_ref().unwrap();
    receiver
        .export_recovery_card(Some("test-passphrase"))
        .await?;
    receiver.acknowledge_recovery_saved().await?;
    receiver.enable_files(&received).await?;
    hosts.carrier = Some(joined(receiver, &peer_path, resources.clone()).await?);
    hosts
        .carrier
        .as_ref()
        .unwrap()
        .enable_files(&peer_received)
        .await?;
    hosts.provider = Some(joined(receiver, &requester_path, resources).await?);
    let requester = hosts.provider.as_ref().unwrap();
    let carrier = hosts.carrier.as_ref().unwrap();
    grant_member_service(
        receiver,
        Service::Files,
        [
            carrier.status().await.node.node_id,
            requester.status().await.node.node_id,
        ],
    )
    .await?;
    grant_member_service(
        carrier,
        Service::Files,
        [receiver.status().await.node.node_id],
    )
    .await?;
    requester.sync_services(receiver.address()).await?;
    carrier.sync_services(receiver.address()).await?;
    receiver.sync_services(carrier.address()).await?;
    let source = directory.join("source-small.bin");
    fs::write(&source, b"actual save")?;
    let original_id = hosts
        .carrier
        .as_ref()
        .unwrap()
        .send_file(receiver.address(), &source)
        .await?;
    task(hosts.carrier.as_ref().unwrap(), &original_id, false).await?;
    let original = task(receiver, &original_id, false)
        .await?
        .receipt
        .ok_or_else(|| std::io::Error::other("original committed receipt absent"))?;
    let original_path = received.join(&original.saved_name);
    ensure(
        hash(&original_path)? == hash(&source)?,
        "original saved bytes differ",
    )?;
    // Outgoing real saves evict the receive summary without creating another
    // incoming partial at the provider. Every delivery is independently read.
    for _ in 0..63 {
        saved(
            receiver,
            hosts.carrier.as_ref().unwrap(),
            &source,
            &peer_received,
        )
        .await?;
    }
    // Establish the independent authorized requester before the eviction.
    // Opening another identity after eviction can let ordinary maintenance
    // remove the completed cache before this negative-case prerequisite.
    let mut stream = requester.test_file_records(receiver.address()).await?;
    let last_delivery = receiver
        .send_file(hosts.carrier.as_ref().unwrap().address(), &source)
        .await?;
    ensure(
        !receiver
            .file_tasks()
            .iter()
            .any(|task| task.id == original_id),
        "old receive summary was not evicted",
    )?;
    let offer = FileOffer {
        selected_destination: false,
        tree_entries: None,
        id: original_id.clone(),
        name: "different-name.bin".into(),
        size: 11,
        sha256: hash(&source)?,
    };
    let transfer = send_file(
        &mut stream,
        &offer,
        &mut SmallSource(fs::read(&source)?),
        |_, _| {},
    )
    .await;
    drop(stream);
    let sent = task(receiver, &last_delivery, false).await?;
    let delivered = task(hosts.carrier.as_ref().unwrap(), &last_delivery, false).await?;
    ensure(
        sent.state == FileState::Complete && sent.receipt == delivered.receipt,
        "last summary-evicting delivery was not saved",
    )?;
    let delivered_path = peer_received.join(&delivered.receipt.unwrap().saved_name);
    ensure(
        hash(&delivered_path)? == hash(&source)?,
        "last summary-evicting saved hash differs",
    )?;
    fs::remove_file(delivered_path)?;
    let retained_negative = match &transfer {
        Ok(_) => false,
        Err(FileError::Rejected) => true,
        Err(error) => {
            return Err(std::io::Error::other(format!(
                "mismatched offer failed without a retained-cache rejection: {error}"
            ))
            .into());
        }
    };
    let status = task(receiver, &original_id, false).await?;
    if retained_negative {
        ensure(
            status.state == FileState::Failed
                && status.error == Some(FileError::Rejected)
                && status.receipt.is_none(),
            "mismatched offer was not a failed new task",
        )?;
    } else {
        // Once both bounded summaries and completed cache have retired this
        // ID, it is a new transfer. Its new filename/receipt must match actual
        // new saved bytes; it must never adopt the earlier saved receipt.
        let receipt = transfer.as_ref().unwrap();
        ensure(
            status.state == FileState::Complete
                && status.receipt.as_ref() == Some(receipt)
                && receipt.saved_name == offer.name,
            "retired cache supplied a mismatched receipt",
        )?;
        ensure(
            hash(&received.join(&receipt.saved_name))? == hash(&source)?,
            "fresh post-retirement saved hash differs",
        )?;
    }
    receiver.disable_files().await?;
    let status = receiver
        .file_tasks()
        .into_iter()
        .find(|task| task.id == original_id)
        .unwrap();
    if retained_negative {
        ensure(
            status.state == FileState::Failed
                && status.error == Some(FileError::Rejected)
                && status.receipt.is_none(),
            "disable cleanup rewrote a mismatched new task using the old committed receipt",
        )?;
    } else {
        ensure(
            status.state == FileState::Complete
                && status.receipt.as_ref() == transfer.as_ref().ok(),
            "disable cleanup rewrote a fresh post-retirement receipt",
        )?;
        ensure(
            hash(&received.join(&offer.name))? == hash(&source)?,
            "disable removed a new committed file",
        )?;
    }
    ensure(
        hash(&original_path)? == hash(&source)?,
        "mismatched request or disable removed the committed file",
    )?;
    Ok(
        json!({"actualSavedDeliveries":if retained_negative {65} else {66},"allSavedHashesIndependent":true,"evictedSummary":true,
        "retainedCacheNegativeObserved":retained_negative,"retainedNegativeError":transfer.as_ref().err().map(ToString::to_string),
        "currentResultSurvivedDisable":true,"originalSavedFilePreserved":true}),
    )
}

#[tokio::test]
#[cfg(feature = "nat-lab-test-hooks")]
async fn completed_cache_retirement_preserves_current_task_and_saved_files() {
    let directory = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::default();
    let result = metadata_case(&mut hosts, directory.path()).await;
    let cleanup = hosts.cleanup().await;
    println!(
        "{}",
        json!({"metadataQualification":result.as_ref().ok(),"error":result.as_ref().err().map(ToString::to_string),"cleanupErrors":cleanup})
    );
    assert!(cleanup.is_empty());
    assert!(result.is_ok(), "{}", result.err().unwrap());
    directory.close().unwrap();
}

/// Keep the external receiver's saved loopback relay (if any), without
/// letting a missing or misconfigured fixture profile fall back to public relays.
async fn bind_external_fixture(node: &NativeNetwork) -> Result<ResourceEndpoint> {
    let config = node.resource_configuration()?;
    let resources = config
        .replacement
        .as_ref()
        .unwrap_or(&config.defaults.resources);
    let loopback_only = resources.iter().all(|resource| {
        resource.uses.iter().all(|&usage| {
            !config.allows(&resource.url, usage)
                || (usage == ResourceUse::DataRelay
                    && url::Url::parse(&resource.url).is_ok_and(|url| {
                        matches!(url.scheme(), "http" | "https")
                            && match url.host() {
                                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                                _ => false,
                            }
                    }))
        })
    });
    ensure(
        loopback_only && config.tcp_listen.is_none_or(|address| address.port() == 0),
        "external policy fixture requires direct paths or a loopback relay, and ephemeral local ports",
    )?;
    Ok(node.bind_configured_endpoint(Ipv4Addr::UNSPECIFIED).await?)
}

#[tokio::test]
#[ignore = "ordinary carrier for an externally orchestrated real Browser/Native receiver"]
async fn external_correction_carrier() {
    let path = std::env::var_os("MIOCUBE_CORRECTION_CONFIG").expect("private owned config path");
    let config: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let node_path = PathBuf::from(config["carrierNode"].as_str().unwrap());
    let card_path = config["recoveryCard"].as_str().unwrap();
    let password_path = config["recoveryCardPasswordPath"]
        .as_str()
        .expect("recovery card password file");
    let card = miocube_native::client_commands::read_recovery_card(card_path, Some(password_path))
        .unwrap();
    let common = records(&node_path, card.anchor()).await.unwrap();
    let administrator = config["administrator"].as_str().unwrap().parse().unwrap();
    let demotion = correction(&card, &common, administrator).unwrap();
    let mut node = NativeNetwork::open(&node_path).await.unwrap();
    node.ingest_management_record(&demotion, None)
        .await
        .unwrap();
    node.admission_gate()
        .register_protocol(POLICY_ALPN, ProtocolScope::Member);
    let resources = bind_external_fixture(&node).await.unwrap();
    let address = serde_json::from_value::<iroh::EndpointAddr>(config["receiver"].clone()).unwrap();
    let connection = resources.connect(address, POLICY_ALPN).await.unwrap();
    let mut stream = DataStream::open(&connection).await.unwrap();
    let mut management = common;
    management.push((demotion, None));
    let services = config["incomingServices"]
        .as_str()
        .map(|path| serde_json::from_slice(&fs::read(path).unwrap()).unwrap())
        .unwrap_or_default();
    let sent = ServiceBundle {
        management,
        services,
    }
    .write(&mut stream)
    .await;
    if sent.is_ok() {
        let _ = stream.finish();
    }
    let reply = if sent.is_ok() {
        ServiceBundle::read(&mut stream).await.ok()
    } else {
        None
    };
    connection.close(0u32.into(), b"external correction carrier ended");
    resources.close().await;
    node.close().await;
    fs::write(config["report"].as_str().unwrap(), json!({"sent":sent.is_ok(),"replyAccepted":reply.is_some(),"ordinaryMemberCarrier":true,"originalSignedCorrection":true}).to_string()).unwrap();
    assert!(sent.is_ok(), "signed correction could not be delivered");
}

#[tokio::test]
#[ignore = "signed policy batch for the owned current Native/WASM integration fixture"]
async fn external_desktop_input_policy_batch() -> Result<()> {
    use miocube_native::service_policy::{Service, ServiceAction, ServiceLedger};

    let config: Value = serde_json::from_slice(&fs::read(
        std::env::var_os("MIOCUBE_INPUT_POLICY_FIXTURE").expect("private owned config path"),
    )?)?;
    let directory = PathBuf::from(config["authorDirectory"].as_str().unwrap());
    let node = NativeNetwork::open(&directory).await?;
    let status = node.status();
    let key = SigningKey::from_bytes(
        &fs::read(directory.join("node.key"))?
            .try_into()
            .map_err(|_| "invalid isolated fixture node key length")?,
    );
    ensure(
        key.verifying_key() == status.node_id,
        "fixture author identity changed",
    )?;
    let management = records(&directory, status.anchor).await?;
    let auth = ManagementAuth::replay_records(status.anchor, &management)?;
    let mut services: Vec<Vec<u8>> =
        serde_json::from_slice(&fs::read(directory.join("services.records"))?)?;
    let ledger = ServiceLedger::replay(status.anchor, &auth, &services)?;
    let service = Service::DesktopInput;
    let created = now();
    ensure(
        ledger
            .author(
                status.anchor,
                &auth,
                &key,
                ServiceAction::InviteGuest {
                    provider: status.node_id,
                    service,
                    token_hash: Hash::from_bytes(*status.node_id.as_bytes()),
                    created,
                    expires: created + 60,
                },
            )
            .is_err(),
        "shared ledger accepted a guest invitation to DesktopInput",
    )?;
    let declaration = ledger.author(
        status.anchor,
        &auth,
        &key,
        ServiceAction::Declare {
            provider: status.node_id,
            service,
            previous: None,
            capable: true,
            enabled: true,
        },
    )?;
    ensure(
        !service.guest_supported(),
        "DesktopInput must remain member-only",
    )?;
    services.push(declaration);
    node.admission_gate()
        .register_protocol(POLICY_ALPN, ProtocolScope::Member);
    let resources = bind_external_fixture(&node).await?;
    let address = serde_json::from_value(config["receiver"].clone())?;
    let connection = resources.connect(address, POLICY_ALPN).await?;
    let mut stream = DataStream::open(&connection).await?;
    let sent = async {
        ServiceBundle {
            management,
            services,
        }
        .write(&mut stream)
        .await?;
        stream.finish()?;
        ServiceBundle::read(&mut stream).await
    }
    .await;
    connection.close(0u32.into(), b"input policy fixture ended");
    resources.close().await;
    node.close().await;
    sent?;
    Ok(())
}

// Each flight in either direction pays the same latency, including feedback.
async fn delayed_link(
    mut from: tokio::io::DuplexStream,
    mut to: tokio::io::DuplexStream,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut bytes = vec![0; 64 * 1024];
    loop {
        let count = from.read(&mut bytes).await?;
        if count == 0 {
            return to.shutdown().await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        to.write_all(&bytes[..count]).await?;
    }
}

fn signed_history(count: u128) -> Result<(NetworkAnchor, SigningKey, ManagementRecords)> {
    use miocube_native::management_auth::ManagementRecord;

    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let provider = admin.verifying_key();
    let (anchor, genesis) = ManagementRecord::create(&root, provider)?;
    let mut records = vec![genesis.into_parts()];
    let mut previous = anchor.genesis;
    for index in 1..count {
        let header = Header::<ManagementExtension>::builder()
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: index.to_be_bytes(),
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        dependencies: vec![previous],
                        action: GroupAction::Promote {
                            member: GroupMember::Individual(provider),
                            access: Access::manage(),
                        },
                    },
                },
            )
            .encode();
        previous = Hash::digest(&header);
        records.push((header, None));
    }
    Ok((anchor, admin, records))
}

#[tokio::test]
async fn full_sync_resumes_after_last_save_failure_and_checks_equal_length_forks() -> Result<()> {
    use miocube_native::{
        daily_management::ManagementAction,
        management_auth::ManagementRecord,
        service_protocol::{MemberSync, MemberSyncMode},
    };
    use std::{io, sync::Arc};

    let (anchor, admin, records) = signed_history(129)?;
    let sync = MemberSync::new(
        ServiceBundle {
            management: records.clone(),
            services: vec![],
        },
        Default::default(),
        MemberSyncMode::Full,
    );
    let mut saved = Vec::new();
    for attempt in 0..3 {
        if attempt == 2 {
            // Keep the length but replace the last original with a different
            // valid successor of the same prefix. Both must survive.
            saved.pop();
            let base = ManagementAuth::replay_records(anchor, &saved)?;
            let other = ManagementRecord::author(
                &base,
                &admin,
                ManagementAction::AddMember(SigningKey::generate().verifying_key()),
                None,
            )?;
            saved.push(other.into_parts());
        }
        let base = Arc::new(ManagementAuth::replay_records(anchor, &saved)?);
        let (mut a, outgoing, a_input) = DataStream::local(65536);
        let (mut b, feedback, b_input) = DataStream::local(65536);
        let sending = async {
            sync.write_resuming(&mut a).await?;
            a.finish()
        };
        let receiving = async {
            let delta = MemberSync::read_delta(&mut b, base, |page| {
                if attempt == 0 && page.last() == records.last() {
                    return std::future::ready(Err(io::Error::other("last save interrupted")));
                }
                saved.extend(page);
                std::future::ready(Ok(()))
            })
            .await?;
            b.finish()?;
            Ok::<_, io::Error>(delta.auth)
        };
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                sending,
                receiving,
                delayed_link(outgoing, b_input),
                delayed_link(feedback, a_input)
            )
        })
        .await?;
        if attempt == 0 {
            assert_eq!(result.err().unwrap().to_string(), "last save interrupted");
            assert!(saved == records[..128]);
        } else {
            let (_, verified, _, _) = result?;
            let reopened = ManagementAuth::replay_records(anchor, &saved)?;
            assert_eq!(verified.revision(), reopened.revision());
            assert_eq!(saved.len(), records.len() + usize::from(attempt == 2));
            assert!(saved.ends_with(&records[128..]));
        }
    }
    Ok(())
}

#[tokio::test]
async fn full_sync_delivers_a_new_rule_across_4096_known_originals_in_one_deadline() -> Result<()> {
    use miocube_native::{
        service_policy::{RuleTarget, ServiceLedger},
        service_protocol::{MemberSync, MemberSyncMode},
    };
    use std::sync::Arc;

    let (anchor, admin, records) = signed_history(4096)?;
    let provider = admin.verifying_key();
    let local = Arc::new(ManagementAuth::replay_records(anchor, &records)?);
    let remote = Arc::new(ManagementAuth::replay_records(anchor, &records)?);
    let ledger = ServiceLedger::for_network(anchor);
    let edit = ledger.edit_rule(provider, Service::Files, None, RuleTarget::Guests, true)?;
    let rule = ledger.author(anchor, &local, &admin, edit)?;
    let request = MemberSync::new(
        ServiceBundle {
            management: records.clone(),
            services: vec![rule],
        },
        Default::default(),
        MemberSyncMode::Full,
    );
    let (mut a, outgoing, a_input) = DataStream::local(65536);
    let (mut b, feedback, b_input) = DataStream::local(65536);
    let initiate = async {
        request.write_resuming(&mut a).await?;
        let reply = MemberSync::read_delta(&mut a, local.clone(), |_| async {
            panic!("reply repeated a known original")
        })
        .await?;
        assert!(reply.matches_base(&local));
        assert_eq!(reply.sync.mode(), MemberSyncMode::Full);
        a.finish()
    };
    let respond = async {
        let delta = MemberSync::read_delta(&mut b, remote.clone(), |_| async {
            panic!("request repeated a known original")
        })
        .await?;
        assert!(delta.matches_base(&remote));
        assert_eq!(delta.sync.mode(), MemberSyncMode::Full);
        let saved = ServiceLedger::for_network(anchor)
            .merge(anchor, &delta.auth, &delta.sync.bundle.services)
            .map_err(std::io::Error::other)?;
        let reply = MemberSync::new(
            ServiceBundle {
                management: records,
                services: delta.sync.bundle.services,
            },
            Default::default(),
            MemberSyncMode::Full,
        );
        reply.write_resuming(&mut b).await?;
        b.finish()?;
        Ok::<_, std::io::Error>(saved)
    };
    let (_, saved, _, _) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            initiate,
            respond,
            delayed_link(outgoing, b_input),
            delayed_link(feedback, a_input)
        )
    })
    .await??;
    assert!(saved.rule(provider, Service::Files).rule.guests);
    Ok(())
}

#[tokio::test]
async fn member_sync_delivers_history_larger_than_one_encoded_page() {
    let root = tempfile::tempdir().unwrap();
    let config = local_direct_resource_config();
    let provider_path = root.path().join("provider");
    let provider =
        NativeClient::create_with_resources(&provider_path, Ipv4Addr::LOCALHOST, config.clone())
            .await
            .unwrap();
    let card = provider
        .export_recovery_card(Some("test-passphrase"))
        .await
        .unwrap();
    provider.acknowledge_recovery_saved().await.unwrap();
    let invitation = provider.issue_precode(now() + 300, Some(1)).await.unwrap();
    let consumer_path = root.path().join("consumer");
    let consumer =
        NativeClient::join_with_resources(&consumer_path, &invitation, Ipv4Addr::LOCALHOST, config)
            .await
            .unwrap();
    consumer.request_admission(&invitation).await.unwrap();
    provider.close().await.unwrap();

    let card = RecoveryCard::import_encrypted(&card, "test-passphrase").unwrap();
    let body = vec![255; 2_200_000];
    let expected = append_member_history(&provider_path, &card, &body, 31..33).await;
    let provider = NativeClient::open(&provider_path, Ipv4Addr::LOCALHOST)
        .await
        .unwrap();
    consumer.sync_services(provider.address()).await.unwrap();
    let status = consumer.status().await;
    for member in expected {
        assert!(status.node.members.iter().any(|(id, _)| *id == member));
    }
    consumer.close().await.unwrap();
    provider.close().await.unwrap();
    let received = records(&consumer_path, card.anchor()).await.unwrap();
    assert_eq!(
        received
            .iter()
            .filter(|(_, bytes)| bytes.as_deref() == Some(body.as_slice()))
            .count(),
        2
    );
}

#[tokio::test]
async fn large_originals_cross_member_sync_custody_and_remote_confirmation() -> Result<()> {
    use miocube_native::device_operation::DeviceAction;

    let root = tempfile::tempdir()?;
    let config = local_direct_resource_config();
    let source = root.path().join("source");
    let other = root.path().join("other");
    let issuer =
        NativeClient::create_with_resources(&source, Ipv4Addr::LOCALHOST, config.clone()).await?;
    let card = RecoveryCard::import_encrypted(
        &issuer.export_recovery_card(Some("test-passphrase")).await?,
        "test-passphrase",
    )?;
    issuer.acknowledge_recovery_saved().await?;
    let peer = joined(&issuer, &other, config).await?;
    let peer_id = peer.status().await.node.node_id;
    issuer.close().await?;
    let mut candidates = Vec::new();
    for (log, value) in [(41, 0), (42, 255)] {
        let body = vec![value; 4 * 1024 * 1024];
        candidates.extend(append_member_history(&source, &card, &body, log..log + 1).await);
    }
    let issuer = NativeClient::open(&source, Ipv4Addr::LOCALHOST).await?;
    peer.sync_services(issuer.address()).await?;
    peer.close().await?;
    let originals = records(&source, card.anchor()).await?;
    let received = records(&other, card.anchor()).await?;
    for value in [0, 255] {
        let body = vec![value; 4 * 1024 * 1024];
        let original = originals
            .iter()
            .find(|(_, bytes)| bytes.as_ref() == Some(&body))
            .unwrap();
        assert!(received.contains(original));
    }

    let peer = NativeClient::open(&other, Ipv4Addr::LOCALHOST).await?;
    let proposed = issuer.propose_credential_custody(peer_id).await?;
    let offer = serde_json::from_value(proposed["offer"]["id"].clone())?;
    issuer
        .transfer_credential_custody(offer, peer.address())
        .await?;
    let custody = peer.credential_custody().await?;
    assert_eq!(custody["holds_genesis"], false);
    assert_eq!(custody["offers"][0]["offer"], proposed["offer"]);
    assert_eq!(
        custody["offers"][0]["stage"],
        "awaiting_recipient_confirmation"
    );

    let proposal = peer
        .propose_device_operation(DeviceAction::AppointAdministrator, candidates[0])
        .await?;
    let operation = serde_json::from_value(proposal["operation"]["id"].clone())?;
    let pending = peer
        .request_device_confirmation(operation, issuer.address())
        .await?;
    assert_eq!(pending["stage"], "awaiting_confirmation");
    let saved = issuer.device_operations().await?;
    assert_eq!(saved["operations"][0]["operation"], proposal["operation"]);
    assert_eq!(saved["operations"][0]["stage"], "awaiting_confirmation");

    let archive = root.path().join("archive");
    let restored_path = root.path().join("restored");
    let password = "test-passphrase";
    peer.prepare_node_replacement(&archive, password).await?;
    let restored = NativeClient::restore_node_replacement_from(
        &archive,
        &restored_path,
        Ipv4Addr::LOCALHOST,
        password,
    )
    .await?;
    assert!(!restored.status().await.replacement_ready);
    let qualified = restored.complete_node_replacement(issuer.address()).await?;
    assert_eq!(qualified["ready"], true);
    assert_eq!(restored.status().await.node.node_id, peer_id);
    assert_eq!(
        restored.device_operations().await?["operations"][0]["operation"],
        proposal["operation"]
    );
    restored.close().await?;
    issuer.close().await?;
    Ok(())
}

async fn append_member_history(
    provider_path: &Path,
    card: &RecoveryCard,
    body: &[u8],
    logs: std::ops::Range<u8>,
) -> Vec<VerifyingKey> {
    let key = SigningKey::from_bytes(&card.credential().0);
    let mut node = NativeNetwork::open(provider_path).await.unwrap();
    let mut expected = Vec::new();
    for log in logs {
        let auth = ManagementAuth::replay_records(
            card.anchor(),
            &records(provider_path, card.anchor()).await.unwrap(),
        )
        .unwrap();
        let member = SigningKey::generate().verifying_key();
        expected.push(member);
        let header = Header::builder()
            .body(body)
            .build(
                &key,
                ManagementExtension {
                    version: 1,
                    log_id: [log; 16],
                    group: GroupsExtensionArgs {
                        group_id: card.anchor().root,
                        dependencies: auth.tips(),
                        action: GroupAction::Add {
                            member: GroupMember::Individual(member),
                            access: Access::read(),
                        },
                    },
                },
            )
            .encode();
        node.ingest_management_record(&header, Some(body))
            .await
            .unwrap();
    }
    node.close().await;
    expected
}

#[tokio::test]
async fn paged_guest_redeems_once_and_uses_its_service_after_reopen() -> Result<()> {
    use miocube_native::web::WebRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let root = tempfile::tempdir()?;
    let config = local_direct_resource_config();
    let path = root.path().join("issuer");
    let issuer =
        NativeClient::create_with_resources(&path, Ipv4Addr::LOCALHOST, config.clone()).await?;
    let card = RecoveryCard::import_encrypted(
        &issuer.export_recovery_card(Some("test-passphrase")).await?,
        "test-passphrase",
    )?;
    issuer.acknowledge_recovery_saved().await?;
    issuer.close().await?;
    let body = vec![0; 6 * 1024 * 1024];
    append_member_history(&path, &card, &body, 41..44).await;

    let issuer = NativeClient::open(&path, Ipv4Addr::LOCALHOST).await?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}", listener.local_addr()?);
    issuer.enable_web(vec![url.clone()], vec![]).await?;
    let prev_web = issuer.service_rule_status(Service::Web).await?.revision;
    issuer
        .set_service_rule(
            issuer.status().await.node.node_id,
            Service::Web,
            prev_web,
            ServiceRule {
                guests: true,
                ..Default::default()
            },
        )
        .await?;
    let invite = issuer
        .issue_service_guest(issuer.address(), Service::Web, now() + 300)
        .await?;
    let guest_path = root.path().join("guest");
    let guest =
        NativeClient::join_guest_with_resources(&guest_path, &invite, Ipv4Addr::LOCALHOST, config)
            .await?;
    let active = guest.redeem_guest().await?;
    assert_eq!(active["stage"], "GuestActive");
    let bound = std::fs::read(path.join("services.records"))?;
    guest.close().await?;
    assert_eq!(
        records(&guest_path, card.anchor())
            .await?
            .iter()
            .filter(|(_, value)| value.as_deref() == Some(body.as_slice()))
            .count(),
        3
    );
    let guest = NativeClient::open(&guest_path, Ipv4Addr::LOCALHOST).await?;
    assert_eq!(guest.guest_status().await?.unwrap(), active);
    assert_eq!(guest.redeem_guest().await?, active);
    assert_eq!(std::fs::read(path.join("services.records"))?, bound);
    let target = async {
        let (mut stream, _) = listener.accept().await?;
        let mut head = [0; 1024];
        assert!(stream.read(&mut head).await? > 0);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nguest")
            .await
    };
    let request = WebRequest {
        url,
        method: "GET".into(),
        headers: vec![],
        body: vec![],
    };
    let (served, reply) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(target, guest.request_web(issuer.address(), request))
    })
    .await?;
    served?;
    assert_eq!(reply?.body, b"guest");
    guest.close().await?;
    issuer.close().await?;
    Ok(())
}
