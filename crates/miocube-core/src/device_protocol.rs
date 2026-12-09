//! Device management exchanges on admitted member and restricted control paths.
use std::{collections::HashSet, io};

use p2panda_core::{Hash, Header, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    control_protocol::AuthenticatedControl,
    data_stream::DataStream,
    device_operation::{DeviceAction, DeviceApproval, DeviceOperation, OperationEntry},
    management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
    service_protocol::{ManagementRecords, ServiceBundle, read_guest, write_guest},
};

pub const DEPARTURE_ALPN: &[u8] = b"miopunch/device-departure/1";
pub const REMOVAL_ALPN: &[u8] = b"miopunch/device-removal/1";

/// Carries one self-departure and only its signed causal predecessors.
#[derive(Serialize, Deserialize)]
pub struct DepartureDelivery {
    pub approval: DeviceApproval,
    dependencies: ManagementRecords,
}

impl DepartureDelivery {
    pub fn new(entry: &OperationEntry) -> io::Result<Self> {
        let approval = entry.approval.as_ref().ok_or_else(invalid_departure)?;
        Ok(Self {
            dependencies: causal_dependencies(&approval.record, &entry.receipt_history)?,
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
            || self.dependencies.len() >= crate::service_policy::MAX_RECORDS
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
        write_guest(&exchange, self).await?;
        exchange.finish_send().await.map_err(io::Error::other)?;
        let receipt: Hash = read_guest(&exchange).await?;
        if receipt != self.approval.record_id() {
            return Err(invalid_departure());
        }
        Ok(receipt)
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
#[derive(Serialize, Deserialize)]
pub struct RemovalNotice {
    decision: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
        if self.dependencies.len() >= crate::service_policy::MAX_RECORDS
            || !current.membership_authorization_valid(grant, local)
            || current.known_removed(holder)
            || causal_dependencies(&self.decision, &self.dependencies)?.len()
                != self.dependencies.len()
        {
            return Err(invalid_removal());
        }
        let mut preview = current.clone();
        for (header, body) in &self.dependencies {
            if !preview.contains_operation(Hash::digest(header)) {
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

    pub async fn request(
        connection: &impl AuthenticatedControl,
        grant: Hash,
    ) -> io::Result<Option<Self>> {
        let exchange = connection.open_control_exchange().await?;
        write_guest(&exchange, &grant).await?;
        exchange.finish_send().await.map_err(io::Error::other)?;
        read_guest(&exchange).await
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
#[derive(Serialize, Deserialize)]
pub struct ResultReply {
    pub approval: Option<DeviceApproval>,
    pub history: ServiceBundle,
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

/// The accompanying signed history has its own existing 16MiB bound.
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
            let notice = RemovalNotice::new(Hash::digest(&decision), &records).unwrap();
            let serialized = serde_json::to_value(notice).unwrap();
            assert_eq!(serialized.get("body").is_some(), body.is_some());
            let decoded: RemovalNotice = serde_json::from_value(serialized.clone()).unwrap();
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
                let mut missing = serialized.clone();
                missing.as_object_mut().unwrap().remove("body");
                let notice: RemovalNotice = serde_json::from_value(missing).unwrap();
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

                let mut changed = serialized;
                changed["body"] = serde_json::json!([1, 2, 3]);
                let notice: RemovalNotice = serde_json::from_value(changed).unwrap();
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
