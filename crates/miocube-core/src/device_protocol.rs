//! Device management exchanges on admitted member and restricted control paths.
use std::{collections::HashSet, io};

use iroh::endpoint::ControlExchange;
use p2panda_core::{Hash, Header, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    admission_history_wire::{History, HistoryBinding, HistoryCheckpoint, receive_pages},
    control_protocol::AuthenticatedControl,
    data_stream::DataStream,
    device_operation::{DeviceAction, DeviceApproval, DeviceOperation, OperationEntry},
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
    service_protocol::{ManagementRecords, ServiceBundle, read_guest, write_guest},
};

pub const DEPARTURE_ALPN: &[u8] = b"miocube/device-departure/2";
pub const REMOVAL_ALPN: &[u8] = b"miocube/device-removal/2";

/// Carries one self-departure and only its signed causal predecessors.
pub struct DepartureDelivery {
    pub approval: DeviceApproval,
    dependencies: ManagementRecords,
}

impl DepartureDelivery {
    pub fn new(entry: &OperationEntry) -> io::Result<Self> {
        let approval = entry.approval.as_ref().ok_or_else(invalid_departure)?;
        Ok(Self {
            dependencies: causal_dependencies(&approval.record, &entry.receipt_history())?,
            approval: approval.clone(),
        })
    }

    // Validate the entire restricted upload before touching durable state.
    // None means this exact verified record is already durable.
    pub fn verify(
        &self,
        anchor: NetworkAnchor,
        current: &ManagementAuth,
        local: VerifyingKey,
        peer: VerifyingKey,
    ) -> io::Result<Option<ManagementRecords>> {
        let operation = &self.approval.operation;
        if operation.description.action != DeviceAction::Leave
            || operation.description.initiator != peer
            || local == peer
            || !current.nodes().iter().any(|(id, _)| *id == local)
        {
            return Err(invalid_departure());
        }
        self.approval.verify(operation, anchor)?;
        if causal_dependencies(&self.approval.record, &self.dependencies)?.len()
            != self.dependencies.len()
        {
            return Err(invalid_departure());
        }
        let causal =
            ManagementAuth::replay_records(anchor, &self.dependencies).map_err(io::Error::other)?;
        operation.check_current(anchor, &causal)?;
        let record = self.approval.record_id();
        if current.contains_operation(record) && !current.filtered_operation(record) {
            return Ok(None);
        }
        let mut preview = current.clone();
        for (header, body) in &self.dependencies {
            if !preview.contains_operation(Hash::digest(header)) {
                preview
                    .accept_record(header, body.as_deref())
                    .map_err(io::Error::other)?;
            }
        }
        if preview
            .authorization_origin_at(peer, &preview.tips(), false)
            .is_some_and(|origin| origin != operation.description.initiator_authorization)
        {
            return Err(invalid_departure());
        }
        preview
            .accept(&self.approval.record)
            .map_err(io::Error::other)?;
        if !self.approval.effect_current(&preview)
            || !preview.nodes().iter().any(|(id, _)| *id == local)
        {
            return Err(invalid_departure());
        }
        let mut management = self.dependencies.clone();
        management.push((self.approval.record.clone(), None));
        Ok(Some(management))
    }

    pub async fn send(&self, connection: &impl AuthenticatedControl) -> io::Result<Hash> {
        let exchange = connection.open_control_exchange().await?;
        let proof = History::paged(self.approval.record_id(), &self.dependencies)?;
        write_guest(&exchange, &self.approval).await?;
        proof.send(&exchange).await?;
        exchange.finish_send().await.map_err(io::Error::other)?;
        let receipt: Hash = read_guest(&exchange).await?;
        if receipt != self.approval.record_id() {
            return Err(invalid_departure());
        }
        Ok(receipt)
    }

    /// The checkpoint store must be isolated from applied management history.
    /// A page cursor is not the final receipt. Verify and commit before replying.
    pub async fn receive<Fut: Future<Output = io::Result<()>>>(
        exchange: &ControlExchange,
        anchor: NetworkAnchor,
        peer: VerifyingKey,
        previous: Option<HistoryCheckpoint>,
        persist: impl FnMut(HistoryCheckpoint) -> Fut,
    ) -> io::Result<Self> {
        let approval: DeviceApproval = read_guest(exchange).await?;
        approval.verify(&approval.operation, anchor)?;
        let description = &approval.operation.description;
        if description.action != DeviceAction::Leave || description.initiator != peer {
            return Err(invalid_departure());
        }
        let binding = HistoryBinding {
            anchor,
            provider: *peer.as_bytes(),
            request: description.nonce,
            generation: 0,
        };
        let (_, dependencies, _) = receive_pages(
            exchange,
            binding,
            Some(approval.record_id()),
            previous,
            persist,
        )
        .await?;
        Ok(Self {
            approval,
            dependencies,
        })
    }
}

fn causal_dependencies(
    decision: &[u8],
    records: &ManagementRecords,
) -> io::Result<ManagementRecords> {
    let decision = Header::<ManagementExtension>::decode(decision).map_err(io::Error::other)?;
    let mut needed: HashSet<_> = decision.extensions.group.dependencies.into_iter().collect();
    let mut dependencies = Vec::new();
    for (bytes, body) in records.iter().rev() {
        if needed.remove(&Hash::digest(bytes)) {
            let header = Header::<ManagementExtension>::decode(bytes).map_err(io::Error::other)?;
            needed.extend(header.extensions.group.dependencies);
            dependencies.push((bytes.clone(), body.clone()));
        }
    }
    if !needed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing decision dependencies",
        ));
    }
    dependencies.reverse();
    Ok(dependencies)
}

/// The requested membership grant belongs to the authenticated requester.
/// The reply contains exactly one decision and its signed causal predecessors.
pub struct RemovalNotice {
    decision: Vec<u8>,
    body: Option<Vec<u8>>,
    dependencies: ManagementRecords,
}

impl RemovalNotice {
    pub fn new(decision: Hash, records: &ManagementRecords) -> io::Result<Self> {
        let (decision, body) = records
            .iter()
            .find(|(header, _)| Hash::digest(header) == decision)
            .ok_or_else(invalid_removal)?;
        Ok(Self {
            decision: decision.clone(),
            body: body.clone(),
            dependencies: causal_dependencies(decision, records)?,
        })
    }

    pub fn verify(
        mut self,
        current: &ManagementAuth,
        grant: Hash,
        local: VerifyingKey,
        holder: VerifyingKey,
    ) -> io::Result<ManagementRecords> {
        if !current.membership_authorization_valid(grant, local)
            || current.known_removed(holder)
            || causal_dependencies(&self.decision, &self.dependencies)?.len()
                != self.dependencies.len()
        {
            return Err(invalid_removal());
        }
        let mut preview = current.clone();
        for (header, body) in &self.dependencies {
            if preview.contains_operation(Hash::digest(header)) {
                crate::management_auth::decode_complete(header, body.as_deref(), current.anchor())
                    .map_err(io::Error::other)?;
            } else {
                preview
                    .accept_record(header, body.as_deref())
                    .map_err(io::Error::other)?;
            }
        }
        let decision = preview
            .accept_record(&self.decision, self.body.as_deref())
            .map_err(io::Error::other)?;
        if !preview.removal_applies_to(decision, grant, local)
            || !preview.known_removed(local)
            || !preview.nodes().iter().any(|(id, _)| *id == holder)
        {
            return Err(invalid_removal());
        }
        self.dependencies.push((self.decision, self.body));
        Ok(self.dependencies)
    }

    /// The last binary original is the decision, including its optional body.
    pub async fn respond(exchange: &ControlExchange, notice: Option<Self>) -> io::Result<()> {
        let Some(mut notice) = notice else {
            return write_guest(exchange, &None::<Hash>).await;
        };
        let id = Hash::digest(&notice.decision);
        notice.dependencies.push((notice.decision, notice.body));
        let proof = History::paged(id, &notice.dependencies)?;
        write_guest(exchange, &Some(id)).await?;
        proof.send(exchange).await
    }

    pub async fn request<Fut: Future<Output = io::Result<()>>>(
        connection: &impl AuthenticatedControl,
        anchor: NetworkAnchor,
        grant: Hash,
        previous: Option<HistoryCheckpoint>,
        persist: impl FnMut(HistoryCheckpoint) -> Fut,
    ) -> io::Result<Option<Self>> {
        let exchange = connection.open_control_exchange().await?;
        write_guest(&exchange, &grant).await?;
        let Some(id) = read_guest::<Option<Hash>>(&exchange).await? else {
            exchange.finish_send().await.map_err(io::Error::other)?;
            return Ok(None);
        };
        let binding = HistoryBinding {
            anchor,
            provider: *connection.remote_id().as_bytes(),
            request: grant.as_bytes()[..16].try_into().unwrap(),
            generation: 1,
        };
        let (_, dependencies, _) =
            receive_pages(&exchange, binding, Some(id), previous, persist).await?;
        exchange.finish_send().await.map_err(io::Error::other)?;
        Self::from_proof(id, dependencies).map(Some)
    }

    fn from_proof(id: Hash, mut dependencies: ManagementRecords) -> io::Result<Self> {
        let (decision, body) = dependencies.pop().ok_or_else(invalid_removal)?;
        if Hash::digest(&decision) != id {
            return Err(invalid_removal());
        }
        Ok(Self {
            decision,
            body,
            dependencies,
        })
    }
}

fn invalid_removal() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid membership removal notice",
    )
}

fn invalid_departure() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid departure delivery",
    )
}

#[derive(Serialize, Deserialize)]
pub enum DeviceRequest {
    Confirm { operation: DeviceOperation },
}

#[derive(Serialize, Deserialize)]
pub struct DeviceReply {
    pub approval: Option<DeviceApproval>,
}

#[derive(Serialize, Deserialize)]
pub struct ResultRequest {
    pub operation: p2panda_core::Hash,
}
pub struct ResultReply {
    pub approval: Option<DeviceApproval>,
    pub history: ServiceBundle,
}

impl ResultReply {
    /// This restricted scope may outlive membership. Never send the current
    /// ledger or a different operation's evidence in place of the receipt.
    pub async fn respond(
        exchange: &ControlExchange,
        request: &ResultRequest,
        peer: VerifyingKey,
        entry: &OperationEntry,
    ) -> io::Result<()> {
        if entry.operation.id != request.operation || entry.operation.description.initiator != peer
        {
            return Err(invalid_result());
        }
        let Some(approval) = &entry.approval else {
            return write_guest(exchange, &None::<DeviceApproval>).await;
        };
        approval.verify(&entry.operation, entry.operation.description.network)?;
        let records = entry.receipt_history();
        let proof = History::paged(approval.record_id(), &records)?;
        write_guest(exchange, &entry.approval).await?;
        proof.send(exchange).await
    }

    pub async fn receive<Fut: Future<Output = io::Result<()>>>(
        exchange: &ControlExchange,
        expected: &DeviceOperation,
        peer: VerifyingKey,
        previous: Option<HistoryCheckpoint>,
        persist: impl FnMut(HistoryCheckpoint) -> Fut,
    ) -> io::Result<Self> {
        let approval: Option<DeviceApproval> = read_guest(exchange).await?;
        let management = if let Some(result) = &approval {
            let anchor = expected.description.network;
            result.verify(expected, anchor)?;
            let binding = HistoryBinding {
                anchor,
                provider: *peer.as_bytes(),
                request: expected.description.nonce,
                generation: 2,
            };
            let (_, history, _) = receive_pages(
                exchange,
                binding,
                Some(result.record_id()),
                previous,
                persist,
            )
            .await?;
            if !history.iter().any(|(header, _)| header == &result.record) {
                return Err(invalid_result());
            }
            history
        } else {
            Vec::new()
        };
        Ok(Self {
            approval,
            history: ServiceBundle {
                management,
                services: Vec::new(),
            },
        })
    }
}

fn invalid_result() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid device operation result",
    )
}

pub async fn write_message(stream: &mut DataStream, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > 64 * 1024 {
        return Err(io::Error::other("device message too large"));
    }
    stream.write_chunk(&bytes).await
}

pub async fn read_message<T: DeserializeOwned>(stream: &mut DataStream) -> io::Result<T> {
    Ok(serde_json::from_slice(&stream.read_chunk().await?)?)
}

/// The accompanying signed history uses one-way raw pages, each at most 16 MiB.
pub async fn write_exchange(
    stream: &mut DataStream,
    value: &impl Serialize,
    history: &ServiceBundle,
) -> io::Result<()> {
    write_message(stream, value).await?;
    history.write(stream).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::SigningKey;

    #[test]
    fn one_departure_with_a_full_page_of_predecessors_also_proves_removal() {
        use crate::{management_action::ManagementAction, management_auth::fixtures};
        let (anchor, mut records, root, admin) =
            crate::admission_history_wire::test_fixtures::signed_history();
        let holder = admin.verifying_key();
        let member = SigningKey::generate();
        let peer = member.verifying_key();
        while records.len() < 4095 {
            let previous = Hash::digest(&records.last().unwrap().0);
            let extension = ManagementExtension {
                version: 1,
                log_id: (records.len() as u128).to_be_bytes(),
                group: GroupsExtensionArgs {
                    group_id: anchor.root,
                    dependencies: vec![previous],
                    action: GroupAction::Promote {
                        member: GroupMember::Individual(holder),
                        access: Access::manage(),
                    },
                },
            };
            records.push((Header::builder().build(&root, extension).encode(), None));
        }
        let mut current = ManagementAuth::replay_records(anchor, &records).unwrap();
        let add = fixtures::author(
            &current,
            &admin,
            ManagementAction::AddMember(peer),
            None,
            [9; 16],
            None,
        );
        let grant = current.accept(add.header()).unwrap();
        records.push(add.into_parts());
        let op =
            DeviceOperation::propose(anchor, &current, peer, DeviceAction::Leave, peer).unwrap();
        let approval = op.approve(anchor, &current, &member).unwrap();
        let delivery = DepartureDelivery {
            approval,
            dependencies: records,
        };
        let proof = delivery
            .verify(anchor, &current, holder, peer)
            .unwrap()
            .unwrap();
        assert_eq!(proof.len(), 4097);
        let notice = RemovalNotice::new(delivery.approval.record_id(), &proof).unwrap();
        assert_eq!(notice.verify(&current, grant, peer, holder).unwrap(), proof);
        current.accept(&delivery.approval.record).unwrap();
        assert!(
            delivery
                .verify(anchor, &current, holder, peer)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn removal_notice_preserves_and_checks_the_complete_decision() {
        let root = SigningKey::generate();
        let holder = SigningKey::generate();
        let local = SigningKey::generate();
        let create = Header::<ManagementExtension>::builder()
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [1; 16],
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        action: GroupAction::Create {
                            initial_members: vec![
                                (
                                    GroupMember::Individual(root.verifying_key()),
                                    Access::manage(),
                                ),
                                (
                                    GroupMember::Individual(holder.verifying_key()),
                                    Access::manage(),
                                ),
                            ],
                        },
                        dependencies: vec![],
                    },
                },
            )
            .encode();
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&create),
        };
        let mut current = ManagementAuth::replay(anchor, &[create.clone()]).unwrap();
        let add = Header::<ManagementExtension>::builder()
            .build(
                &holder,
                ManagementExtension {
                    version: 1,
                    log_id: [2; 16],
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        action: GroupAction::Add {
                            member: GroupMember::Individual(local.verifying_key()),
                            access: Access::read(),
                        },
                        dependencies: current.tips(),
                    },
                },
            )
            .encode();
        let grant = current.accept(&add).unwrap();

        for body in [None, Some(b"original decision body".to_vec())] {
            let mut builder = Header::<ManagementExtension>::builder();
            if let Some(body) = &body {
                builder = builder.body(body);
            }
            let decision = builder
                .build(
                    &holder,
                    ManagementExtension {
                        version: 1,
                        log_id: [3; 16],
                        group: GroupsExtensionArgs {
                            group_id: anchor.root,
                            action: GroupAction::Remove {
                                member: GroupMember::Individual(local.verifying_key()),
                            },
                            dependencies: current.tips(),
                        },
                    },
                )
                .encode();
            let records = vec![
                (create.clone(), None),
                (add.clone(), None),
                (decision.clone(), body.clone()),
            ];
            let id = Hash::digest(&decision);
            let notice = RemovalNotice::new(id, &records).unwrap();
            let mut proof = notice.dependencies;
            proof.push((notice.decision, notice.body));
            let bytes = crate::management_record::encode_raw_records(&proof).unwrap();
            let originals = crate::management_record::decode_raw_records(&bytes).unwrap();
            let decoded = RemovalNotice::from_proof(id, originals).unwrap();
            let verified = decoded
                .verify(
                    &current,
                    grant,
                    local.verifying_key(),
                    holder.verifying_key(),
                )
                .unwrap();
            assert_eq!(verified, records);

            if body.is_some() {
                let mut notice = RemovalNotice::from_proof(id, proof.clone()).unwrap();
                notice.body = None;
                assert!(
                    notice
                        .verify(
                            &current,
                            grant,
                            local.verifying_key(),
                            holder.verifying_key()
                        )
                        .is_err()
                );

                let mut notice = RemovalNotice::from_proof(id, proof).unwrap();
                notice.body = Some(vec![1, 2, 3]);
                assert!(
                    notice
                        .verify(
                            &current,
                            grant,
                            local.verifying_key(),
                            holder.verifying_key()
                        )
                        .is_err()
                );
            }
        }
    }
}
