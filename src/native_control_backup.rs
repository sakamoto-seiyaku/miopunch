//! Native storage adapter for portable, original admission and completed
//! rotation metadata. Restore never makes an old precode redeemable again.
use std::path::Path;

use p2panda_core::{Hash, VerifyingKey};
use sqlx::{Row, sqlite::SqliteRow};
use zeroize::Zeroizing;

use crate::{
    management_store::ManagementStore,
    native_client::ClientError,
    native_network::NativeNetwork,
    node_control_backup::{
        AdmissionLedger, CompletionReceipt, JoinRequest, MaterialGeneration, NativeRotationState,
        PendingAdmissionReceipt, RetainedRotation, RetainedRotationAck, RetainedRotationMaterial,
        SavedApproval, SavedCode,
    },
};

fn blob<const N: usize>(row: &SqliteRow, name: &str) -> Result<[u8; N], ClientError> {
    Ok(row
        .try_get::<&[u8], _>(name)?
        .try_into()
        .map_err(|_| "invalid portable control field length")?)
}
fn optional_hash(row: &SqliteRow, name: &str) -> Result<Option<Hash>, ClientError> {
    row.try_get::<Option<Vec<u8>>, _>(name)?
        .map(|b| {
            Ok(Hash::from_bytes(
                b.try_into()
                    .map_err(|_| "invalid portable authorization hash")?,
            ))
        })
        .transpose()
}

pub(crate) async fn export(
    node: &NativeNetwork,
) -> Result<(AdmissionLedger, NativeRotationState), ClientError> {
    node.store.ensure_admissions_open().await?;
    node.store.prune_bounded_history().await?;
    let mut admission = AdmissionLedger::default();
    admission.own_request = node.join.map(|j| JoinRequest {
        contact: j.invitation.contact,
        request: j.request_id,
    });
    let rows = sqlx::query(
        "SELECT token,origin,expires,max_uses,used,stopped,revoked FROM precodes ORDER BY rowid",
    )
    .fetch_all(&node.store.pool)
    .await?;
    for row in rows {
        let token = Zeroizing::new(blob(&row, "token")?);
        admission.codes.push(SavedCode {
            token: *token,
            origin: Hash::from_bytes(blob(&row, "origin")?),
            expires: u64::try_from(row.try_get::<i64, _>("expires")?)?,
            limit: row
                .try_get::<Option<i64>, _>("max_uses")?
                .map(u64::try_from)
                .transpose()?,
            used: u64::try_from(row.try_get::<i64, _>("used")?)?,
            stopped: row.try_get::<i64, _>("stopped")? != 0,
            revoked: row.try_get::<i64, _>("revoked")? != 0,
        });
    }
    let redemptions=sqlx::query("SELECT token,applicant,request_id FROM precode_redemptions ORDER BY token,applicant,request_id").fetch_all(&node.store.pool).await?;
    let mut codes = std::collections::BTreeMap::new();
    for row in redemptions {
        let key = (
            blob::<32>(&row, "applicant")?,
            blob::<16>(&row, "request_id")?,
        );
        let token = Zeroizing::new(blob::<32>(&row, "token")?);
        if codes.insert(key, token).is_some() {
            return Err("request consumed more than one code".into());
        }
    }
    let rejected = sqlx::query(
        "SELECT applicant,request_id FROM admission_rejections ORDER BY applicant,request_id",
    )
    .fetch_all(&node.store.pool)
    .await?;
    let rejected = rejected
        .iter()
        .map(|r| Ok((blob::<32>(r, "applicant")?, blob::<16>(r, "request_id")?)))
        .collect::<Result<std::collections::BTreeSet<_>, ClientError>>()?;
    let rows = sqlx::query(
        "SELECT applicant,request_id,authorization,phase FROM admission_deliveries ORDER BY rowid",
    )
    .fetch_all(&node.store.pool)
    .await?;
    for row in rows {
        let applicant = blob::<32>(&row, "applicant")?;
        let request = blob::<16>(&row, "request_id")?;
        let phase = u8::try_from(row.try_get::<i64, _>("phase")?)?;
        admission.approvals.push(SavedApproval {
            applicant: VerifyingKey::from_bytes(&applicant)?,
            request,
            authorization: optional_hash(&row, "authorization")?,
            code: codes.remove(&(applicant, request)).map(|token| *token),
            complete: phase == 3,
            rejected: rejected.contains(&(applicant, request)),
            delivery_phase: Some(phase),
        });
    }
    if !codes.is_empty() {
        return Err("redemption has no original delivery".into());
    }
    // Row order is part of each retention budget. A completion may outlive
    // both the delivery and its code; never reconstruct it from either.
    let rows = sqlx::query(
        "SELECT applicant,request_id,authorization FROM admission_completion_receipts ORDER BY rowid",
    )
    .fetch_all(&node.store.pool)
    .await?;
    for row in rows {
        admission.completion_receipts.push(CompletionReceipt {
            applicant: VerifyingKey::from_bytes(&blob(&row, "applicant")?)?,
            request: blob(&row, "request_id")?,
            authorization: Hash::from_bytes(blob(&row, "authorization")?),
        });
    }
    let rows = sqlx::query(
        "SELECT request_id,generation FROM admission_material_generations ORDER BY rowid",
    )
    .fetch_all(&node.store.pool)
    .await?;
    for row in rows {
        admission.material_generations.push(MaterialGeneration {
            request: blob(&row, "request_id")?,
            generation: u64::try_from(row.try_get::<i64, _>("generation")?)?,
        });
    }
    admission.verify_shape()?;

    let mut rotation = NativeRotationState {
        high_water: node
            .store
            .rotation_high_water()
            .await?
            .max(node.scope.secret_generation()),
        ..Default::default()
    };
    let rows = sqlx::query(
        "SELECT generation,proposal,completion FROM admission_rotations ORDER BY generation",
    )
    .fetch_all(&node.store.pool)
    .await?;
    let mut retained_generations = std::collections::BTreeSet::new();
    for row in rows {
        let generation = u64::try_from(row.try_get::<i64, _>("generation")?)?;
        retained_generations.insert(generation);
        rotation.rotations.push(RetainedRotation {
            generation,
            proposal: row.try_get("proposal")?,
            completion: row
                .try_get::<Option<Vec<u8>>, _>("completion")?
                .ok_or("finish admission-secret rotation before portable replacement")?,
        });
    }
    let rows=sqlx::query("SELECT rotation,member,acknowledgement FROM admission_rotation_acks ORDER BY rotation,member").fetch_all(&node.store.pool).await?;
    for row in rows {
        rotation.acknowledgements.push(RetainedRotationAck {
            rotation: blob(&row, "rotation")?,
            member: blob(&row, "member")?,
            acknowledgement: row.try_get("acknowledgement")?,
        });
    }
    for entry in std::fs::read_dir(&node.directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(suffix) = name.strip_prefix("rotation.material.") {
            if suffix.len() == 16 {
                if let Ok(generation) = u64::from_str_radix(suffix, 16) {
                    if retained_generations.contains(&generation) {
                        rotation.materials.push(RetainedRotationMaterial {
                            generation,
                            bytes: std::fs::read(entry.path())?,
                        });
                    }
                }
            }
        }
    }
    rotation.materials.sort_by_key(|m| m.generation);
    for (receipt, contact) in node.store.pending_admission_receipts().await? {
        rotation.pending_receipts.push(PendingAdmissionReceipt {
            receipt: receipt.encode().to_vec(),
            contact,
        });
    }
    rotation.verify_cryptographic(node.anchor)?;
    Ok((admission, rotation))
}

pub(crate) async fn import(
    store: &ManagementStore,
    path: &Path,
    admission: &AdmissionLedger,
    rotation: &NativeRotationState,
) -> Result<(), ClientError> {
    admission.verify_shape()?;
    rotation.verify_cryptographic(store.anchor())?;
    let mut tx = store.pool.begin().await?;
    for code in &admission.codes {
        sqlx::query("INSERT INTO precodes (token,origin,expires,max_uses,used,stopped,revoked) VALUES (?,?,?,?,?,1,?)")
            .bind(code.token.as_slice()).bind(code.origin.as_bytes().as_slice()).bind(i64::try_from(code.expires)?)
            .bind(code.limit.map(i64::try_from).transpose()?).bind(i64::try_from(code.used)?).bind(i64::from(code.revoked)).execute(&mut *tx).await?;
    }
    for approval in &admission.approvals {
        let phase = approval.delivery_phase.ok_or("missing delivery phase")?;
        sqlx::query("INSERT INTO admission_deliveries (applicant,request_id,authorization,phase) VALUES (?,?,?,?)")
            .bind(approval.applicant.as_bytes().as_slice()).bind(approval.request.as_slice()).bind(approval.authorization.map(|id|id.as_bytes().to_vec())).bind(i64::from(phase)).execute(&mut *tx).await?;
        if let Some(token) = &approval.code {
            sqlx::query("INSERT INTO precode_redemptions VALUES (?,?,?)")
                .bind(token.as_slice())
                .bind(approval.applicant.as_bytes().as_slice())
                .bind(approval.request.as_slice())
                .execute(&mut *tx)
                .await?;
        }
        if approval.rejected {
            sqlx::query("INSERT INTO admission_rejections VALUES (?,?)")
                .bind(approval.applicant.as_bytes().as_slice())
                .bind(approval.request.as_slice())
                .execute(&mut *tx)
                .await?;
        }
    }
    for receipt in &admission.completion_receipts {
        sqlx::query("INSERT INTO admission_completion_receipts (applicant,request_id,authorization) VALUES (?,?,?)")
            .bind(receipt.applicant.as_bytes().as_slice())
            .bind(receipt.request.as_slice())
            .bind(receipt.authorization.as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
    }
    for row in &admission.material_generations {
        sqlx::query("INSERT INTO admission_material_generations VALUES (?,?)")
            .bind(row.request.as_slice())
            .bind(i64::try_from(row.generation)?)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO admission_rotation_high_water VALUES (1, ?)
         ON CONFLICT(singleton) DO UPDATE SET generation=max(generation, excluded.generation)",
    )
    .bind(i64::try_from(rotation.high_water)?)
    .execute(&mut *tx)
    .await?;
    for row in &rotation.rotations {
        sqlx::query("INSERT INTO admission_rotations VALUES (?,?,?)")
            .bind(i64::try_from(row.generation)?)
            .bind(&row.proposal)
            .bind(&row.completion)
            .execute(&mut *tx)
            .await?;
    }
    for row in &rotation.acknowledgements {
        sqlx::query("INSERT INTO admission_rotation_acks VALUES (?,?,?)")
            .bind(row.rotation.as_slice())
            .bind(row.member.as_slice())
            .bind(&row.acknowledgement)
            .execute(&mut *tx)
            .await?;
    }
    for entry in &rotation.pending_receipts {
        let contact = serde_json::to_string(&entry.contact)?;
        sqlx::query(
            "INSERT OR IGNORE INTO pending_admission_receipts (receipt, contact) VALUES (?, ?)",
        )
        .bind(entry.receipt.as_slice())
        .bind(contact)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for material in &rotation.materials {
        // create_new + mode(0600) sets privacy before any secret is written.
        crate::native_files::write_private(
            &path.join(format!("rotation.material.{:016x}", material.generation)),
            &material.bytes,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission_progress::AdmissionReceipt,
        admission_proof::{AdmissionScope, AdmissionSecret},
        admission_rotation_wire::{
            ACK_DOMAIN, Acknowledgement, COMMIT_DOMAIN, Completion, PROPOSAL_DOMAIN, Proposal,
            SavedRotation, Signed, decode, encode,
        },
        management_auth::NetworkAnchor,
    };
    use p2panda_core::SigningKey;

    fn signed_rotation_state(anchor: NetworkAnchor, root: &SigningKey) -> NativeRotationState {
        let member = SigningKey::generate();
        let secret = AdmissionSecret::generate();
        let scope = AdmissionScope::new(*anchor.root.as_bytes(), 1);
        let proposal = Proposal {
            network: *anchor.root.as_bytes(),
            genesis: *anchor.genesis.as_bytes(),
            id: [7u8; 16],
            initiator: *member.verifying_key().as_bytes(),
            previous_generation: 0,
            generation: 1,
            retained: vec![*member.verifying_key().as_bytes()],
            fingerprint: secret.fingerprint(&scope),
        };
        let signed_proposal = Signed::sign(PROPOSAL_DOMAIN, &proposal, root).unwrap();
        let saved = SavedRotation::new(signed_proposal.clone(), proposal.clone(), None).unwrap();
        let ack = Acknowledgement {
            proposal: saved.proposal_hash,
            member: *member.verifying_key().as_bytes(),
        };
        let signed_ack = Signed::sign(ACK_DOMAIN, &ack, &member).unwrap();
        let completion = Completion {
            proposal: saved.proposal_hash,
            retained: proposal.retained.clone(),
            acknowledgements: vec![signed_ack.clone()],
        };
        let signed_completion = Signed::sign(COMMIT_DOMAIN, &completion, root).unwrap();
        NativeRotationState {
            high_water: 2,
            rotations: vec![RetainedRotation {
                generation: 1,
                proposal: encode(&signed_proposal).unwrap(),
                completion: encode(&signed_completion).unwrap(),
            }],
            acknowledgements: vec![RetainedRotationAck {
                rotation: proposal.id,
                member: *member.verifying_key().as_bytes(),
                acknowledgement: encode(&signed_ack).unwrap(),
            }],
            materials: vec![RetainedRotationMaterial {
                generation: 1,
                bytes: secret.saved_bytes().to_vec(),
            }],
            pending_receipts: Vec::new(),
        }
    }

    #[tokio::test]
    async fn import_rejects_tampered_rotation_before_persisting_sqlite_or_material() {
        let dir = tempfile::tempdir().unwrap();
        let root = SigningKey::generate();
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(b"native-control-backup-tamper"),
        };
        let store = ManagementStore::open(dir.path().join("management.sqlite3"), anchor)
            .await
            .unwrap();
        let mut rotation = signed_rotation_state(anchor, &root);
        for invalid in [0, i64::MAX as u64 + 1] {
            rotation.high_water = invalid;
            assert!(
                import(&store, dir.path(), &AdmissionLedger::default(), &rotation)
                    .await
                    .is_err()
            );
            assert_eq!(store.rotation_high_water().await.unwrap(), 0);
            assert!(
                !dir.path()
                    .join("rotation.material.0000000000000001")
                    .exists()
            );
        }
        rotation.high_water = 2;
        let mut forged: Signed = decode(&rotation.rotations[0].completion).unwrap();
        forged.signature[0] ^= 0xff;
        rotation.rotations[0].completion = encode(&forged).unwrap();

        let err = import(&store, dir.path(), &AdmissionLedger::default(), &rotation).await;
        assert!(err.is_err());

        let rotation_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admission_rotations")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(rotation_rows, 0);
        assert!(
            !dir.path()
                .join("rotation.material.0000000000000001")
                .exists()
        );
        store.close().await;
    }

    #[tokio::test]
    async fn export_and_import_roundtrips_pending_admission_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let source_dir = dir.path().join("source");
        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&target_dir).unwrap();

        let node = NativeNetwork::create(&source_dir).await.unwrap();
        let receipt = AdmissionReceipt {
            genesis: node.anchor.genesis,
            request_id: [11u8; 16],
            authorization: Hash::digest(b"pending-receipt-auth"),
        };
        let peer_key = SigningKey::generate();
        let contact = iroh::EndpointAddr::new(
            iroh::EndpointId::from_bytes(peer_key.verifying_key().as_bytes()).unwrap(),
        );
        let contact_json = serde_json::to_string(&contact).unwrap();
        sqlx::query("INSERT INTO pending_admission_receipts (receipt, contact) VALUES (?, ?)")
            .bind(receipt.encode().as_slice())
            .bind(contact_json)
            .execute(&node.store.pool)
            .await
            .unwrap();

        let (admission, rotation) = export(&node).await.unwrap();
        assert_eq!(rotation.pending_receipts.len(), 1);
        assert_eq!(rotation.pending_receipts[0].receipt, receipt.encode());
        assert_eq!(rotation.pending_receipts[0].contact, contact);

        let target_store =
            ManagementStore::open(target_dir.join("management.sqlite3"), node.anchor)
                .await
                .unwrap();
        import(&target_store, &target_dir, &admission, &rotation)
            .await
            .unwrap();
        let imported = target_store.pending_admission_receipts().await.unwrap();
        assert!(imported == vec![(receipt, contact)]);

        target_store.close().await;
        node.close().await;
    }

    #[tokio::test]
    async fn import_rejects_orphan_rotation_material_without_writing_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = SigningKey::generate();
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(b"native-control-backup-orphan"),
        };
        let store = ManagementStore::open(dir.path().join("management.sqlite3"), anchor)
            .await
            .unwrap();
        let mut rotation = signed_rotation_state(anchor, &root);
        rotation.materials.push(RetainedRotationMaterial {
            generation: 2,
            bytes: AdmissionSecret::generate().saved_bytes().to_vec(),
        });

        let err = import(&store, dir.path(), &AdmissionLedger::default(), &rotation).await;
        assert!(err.is_err());

        let rotation_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admission_rotations")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(rotation_rows, 0);
        assert!(
            !dir.path()
                .join("rotation.material.0000000000000001")
                .exists()
        );
        assert!(
            !dir.path()
                .join("rotation.material.0000000000000002")
                .exists()
        );
        store.close().await;
    }

    #[tokio::test]
    async fn exhausted_portable_fence_rejects_allocation_without_staging_a_round() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node");
        let mut node = NativeNetwork::create(&path).await.unwrap();
        let rotation = NativeRotationState {
            high_water: i64::MAX as u64,
            ..Default::default()
        };
        import(&node.store, &path, &AdmissionLedger::default(), &rotation)
            .await
            .unwrap();
        let mut session = node.begin_management_session();
        let credential = node.saved_genesis_credential().unwrap();
        assert!(matches!(
            node.begin_admission_rotation(&mut session, credential)
                .await,
            Err(crate::admission_rotation::RotationError::Rejected)
        ));
        assert!(node.rotation_progress().await.unwrap().is_none());
        assert_eq!(export(&node).await.unwrap().1.high_water, i64::MAX as u64);
        node.close().await;
    }

    #[tokio::test]
    async fn export_filters_orphan_rotation_material_files() {
        let dir = tempfile::tempdir().unwrap();
        let source_dir = dir.path().join("source");
        let node = NativeNetwork::create(&source_dir).await.unwrap();

        let orphan_gen1 = source_dir.join("rotation.material.0000000000000001");
        crate::native_network::write_private(
            &orphan_gen1,
            AdmissionSecret::generate().saved_bytes(),
        )
        .unwrap();
        let (_admission, exported) = export(&node).await.unwrap();
        assert!(exported.rotations.is_empty());
        assert!(exported.materials.is_empty());
        std::fs::remove_file(&orphan_gen1).unwrap();

        let root = node.saved_genesis_credential().unwrap().root;
        let retained = signed_rotation_state(node.anchor, &root);
        import(
            &node.store,
            &source_dir,
            &AdmissionLedger::default(),
            &retained,
        )
        .await
        .unwrap();
        // A later insert failure must roll back the fence in the same transaction.
        let mut duplicate = retained.clone();
        duplicate.high_water = 7;
        assert!(
            import(
                &node.store,
                &source_dir,
                &AdmissionLedger::default(),
                &duplicate
            )
            .await
            .is_err()
        );
        assert_eq!(node.store.rotation_high_water().await.unwrap(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let material = source_dir.join("rotation.material.0000000000000001");
            let mode = std::fs::metadata(material).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        crate::native_network::write_private(
            &source_dir.join("rotation.material.0000000000000002"),
            AdmissionSecret::generate().saved_bytes(),
        )
        .unwrap();

        let (_admission, exported) = export(&node).await.unwrap();
        assert_eq!(exported.high_water, 2);
        assert_eq!(exported.rotations.len(), 1);
        assert_eq!(exported.rotations[0].generation, 1);
        assert_eq!(exported.materials.len(), 1);
        assert_eq!(exported.materials[0].generation, 1);
        assert_eq!(exported.materials[0].bytes, retained.materials[0].bytes);
        assert!(exported.verify_cryptographic(node.anchor).is_ok());

        node.close().await;
    }
}
