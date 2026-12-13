//! Only new operations enter the signer. Receipt and recovery of an existing
//! operation always use its complete original bytes, including unknown fields.
use super::*;
use crate::management_action::ManagementAction;

/// The serving replica's heads, captured before merging its history into a
/// possibly more advanced local view. A grant must still name this exact offer.
pub struct RecoveryOffer {
    anchor: NetworkAnchor,
    tips: Vec<Hash>,
}

impl ManagementAuth {
    pub fn anchor(&self) -> NetworkAnchor {
        self.anchor
    }

    pub fn recovery_offer(&self) -> RecoveryOffer {
        RecoveryOffer {
            anchor: self.anchor,
            tips: self.tips(),
        }
    }

    pub fn target_access(&self, target: VerifyingKey) -> Option<Access> {
        self.devices
            .get_or_init(|| self.devices_in(&self.state).collect())
            .get(&target)
            .cloned()
    }

    pub fn confirmation_fingerprint(&self, action: ManagementAction) -> Result<Hash, AuthError> {
        let target = action.target();
        let current = self.target_access(target);
        let grant = current.as_ref().and_then(|access| {
            self.authorization_origin_at(target, &self.tips(), *access == Access::manage())
        });
        let bytes = p2panda_core::cbor::encode_cbor(&(
            "miocube/genesis-management-confirmation/1",
            self.anchor,
            action.group_action(current.clone()),
            current,
            grant,
        ))
        .map_err(|_| AuthError::InvalidEnvelope)?;
        Ok(Hash::digest(bytes))
    }

    fn fresh_log(&self, author: VerifyingKey) -> [u8; 16] {
        loop {
            let id = rand::random();
            if !self.has_author_log_id(author, id) {
                return id;
            }
        }
    }
}

// The optional field is absent from ordinary and legacy signatures. Decode
// it separately so the public p2panda extension remains source-compatible.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SignedExtension {
    version: u8,
    log_id: [u8; 16],
    group: GroupsExtensionArgs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_frontier_cutoff: Option<ServiceFrontierCutoff>,
}

impl ManagementExtension {
    fn new(
        group_id: VerifyingKey,
        action: GroupAction<VerifyingKey>,
        dependencies: Vec<Hash>,
        log_id: [u8; 16],
    ) -> Self {
        Self {
            version: 1,
            log_id,
            group: GroupsExtensionArgs {
                group_id,
                action,
                dependencies,
            },
        }
    }

    pub(crate) fn service_cutoff(bytes: &[u8]) -> Result<Option<ServiceFrontierCutoff>, AuthError> {
        let cutoff = Header::<SignedExtension>::decode(bytes)?
            .extensions
            .service_frontier_cutoff;
        if cutoff.as_ref().is_some_and(|c| !c.valid()) {
            return Err(AuthError::InvalidEnvelope);
        }
        Ok(cutoff)
    }

    /// DeviceOperation supplies its already confirmed nonce and action here.
    pub fn sign_with_service_cutoff(
        self,
        key: &SigningKey,
        cutoff: Option<ServiceFrontierCutoff>,
    ) -> Result<Vec<u8>, AuthError> {
        self.sign(key, cutoff, None)
    }

    fn sign(
        self,
        key: &SigningKey,
        cutoff: Option<ServiceFrontierCutoff>,
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, AuthError> {
        if let Some(cutoff) = &cutoff
            && (!matches!(self.group.action, GroupAction::Demote { .. }) || !cutoff.valid())
        {
            return Err(AuthError::InvalidEnvelope);
        }
        // Every locally authored action opens a fresh log. Earlier operations
        // are linked by the signed group frontier, never a restored log tail.
        Ok(Header::builder()
            .seq_num(0)
            .backlink(None)
            .body(body.unwrap_or_default())
            .build(
                key,
                SignedExtension {
                    version: self.version,
                    log_id: self.log_id,
                    group: self.group,
                    service_frontier_cutoff: cutoff,
                },
            )
            .encode())
    }
}

impl ManagementRecord {
    /// Create a new network, never reconstruct an existing anchor.
    pub fn create(
        root: &SigningKey,
        first_admin: VerifyingKey,
    ) -> Result<(NetworkAnchor, Self), AuthError> {
        Self::create_original(root, first_admin, rand::random(), None)
    }

    fn create_original(
        root: &SigningKey,
        first_admin: VerifyingKey,
        log_id: [u8; 16],
        body: Option<&[u8]>,
    ) -> Result<(NetworkAnchor, Self), AuthError> {
        let group_id = root.verifying_key();
        if first_admin == group_id {
            return Err(AuthError::InvalidEnvelope);
        }
        let extension = ManagementExtension::new(
            group_id,
            GroupAction::Create {
                initial_members: vec![
                    (GroupMember::Individual(group_id), Access::manage()),
                    (GroupMember::Individual(first_admin), Access::manage()),
                ],
            },
            Vec::new(),
            log_id,
        );
        let record = Self::new(extension.sign(root, None, body)?, body);
        let anchor = NetworkAnchor {
            root: group_id,
            genesis: Hash::digest(record.header()),
        };
        let original = record.checked_original(&ManagementAuth::new(anchor))?;
        Ok((anchor, original))
    }

    /// The host owns consent and custody. The verified predecessor determines
    /// both the signed action (Add vs Promote) and the required signing role.
    pub fn author(
        auth: &ManagementAuth,
        key: &SigningKey,
        action: ManagementAction,
        cutoff: Option<ServiceFrontierCutoff>,
    ) -> Result<Self, AuthError> {
        Self::author_original(
            auth,
            key,
            action,
            cutoff,
            auth.fresh_log(key.verifying_key()),
            None,
        )
    }

    fn author_original(
        auth: &ManagementAuth,
        key: &SigningKey,
        action: ManagementAction,
        cutoff: Option<ServiceFrontierCutoff>,
        log_id: [u8; 16],
        body: Option<&[u8]>,
    ) -> Result<Self, AuthError> {
        let current = auth.target_access(action.target());
        if action.requires_genesis(current.clone()) != (key.verifying_key() == auth.anchor.root) {
            return Err(AuthError::InvalidEnvelope);
        }
        Self::sign_new(
            auth,
            key,
            action.group_action(current),
            auth.tips(),
            log_id,
            cutoff,
            body,
        )
    }

    /// Only for a new recovery. A resumed attempt must load its original
    /// grant by id instead of calling the signer again.
    pub fn recovery_grant(
        auth: &ManagementAuth,
        root: &SigningKey,
        target: VerifyingKey,
        offer: RecoveryOffer,
    ) -> Result<Self, AuthError> {
        Self::grant_original(auth, root, target, offer, auth.fresh_log(auth.anchor.root))
    }

    fn grant_original(
        auth: &ManagementAuth,
        root: &SigningKey,
        target: VerifyingKey,
        offer: RecoveryOffer,
        log_id: [u8; 16],
    ) -> Result<Self, AuthError> {
        if offer.anchor != auth.anchor || root.verifying_key() != auth.anchor.root {
            return Err(AuthError::InvalidEnvelope);
        }
        Self::sign_new(
            auth,
            root,
            GroupAction::Add {
                member: GroupMember::Individual(target),
                access: Access::manage(),
            },
            offer.tips,
            log_id,
            None,
            None,
        )
    }

    fn sign_new(
        auth: &ManagementAuth,
        key: &SigningKey,
        action: GroupAction<VerifyingKey>,
        dependencies: Vec<Hash>,
        log_id: [u8; 16],
        cutoff: Option<ServiceFrontierCutoff>,
        body: Option<&[u8]>,
    ) -> Result<Self, AuthError> {
        if dependencies.is_empty() {
            return Err(AuthError::MissingHistory);
        }
        if auth.has_author_log_id(key.verifying_key(), log_id) {
            return Err(AuthError::InvalidLog);
        }
        let extension = ManagementExtension::new(auth.anchor.root, action, dependencies, log_id);
        let record = Self::new(extension.sign(key, cutoff, body)?, body);
        record.checked_original(auth)
    }

    /// Project the original for LogSync. An incomplete attachment is still a
    /// transport concern here; only complete originals can enter a store.
    pub(crate) fn replica_operation(&self) -> Result<Operation<ManagementExtension>, HeaderError> {
        let header = match self.verified_header() {
            Some(header) => header.as_ref().clone(),
            None => Header::<ManagementExtension>::decode(self.header())?,
        };
        Ok(Operation {
            hash: header.hash(),
            header,
            body: self.body().map(Body::from_bytes),
        })
    }

    fn prepare(&self, auth: &ManagementAuth) -> Result<PreparedManagementRecord, AuthError> {
        let header = self.verify_complete(auth.anchor)?;
        auth.prepare_decoded_record(self.header(), header)
    }

    // Reuse the checked header, never the projected membership change. A
    // durable writer always applies against its own committed predecessor.
    fn checked_original(self, auth: &ManagementAuth) -> Result<Self, AuthError> {
        let verified = self.prepare(auth)?.header;
        self.with_verified_header(verified)
            .ok_or(AuthError::InvalidEnvelope)
    }

    pub fn preflight(&self, auth: &ManagementAuth) -> Result<Hash, AuthError> {
        Ok(self.prepare(auth)?.header.hash())
    }

    /// A retry must be the same still-effective grant. A new grant must match
    /// one of the frontiers actually offered to this recovering device.
    pub fn verify_recovery_grant(
        &self,
        auth: &ManagementAuth,
        target: VerifyingKey,
        offered_tips: &[Vec<Hash>],
        existing: Option<Hash>,
    ) -> Result<Hash, AuthError> {
        let header = self.verify_complete(auth.anchor)?;
        let id = header.hash();
        let extension = &header.extensions;
        if header.verifying_key != auth.anchor.root
            || header.seq_num != 0
            || header.backlink.is_some()
            || !matches!(
                &extension.group.action,
                GroupAction::Add { member: GroupMember::Individual(node), access }
                    if *node == target && *access == Access::manage()
            )
        {
            return Err(AuthError::InvalidEnvelope);
        }
        if let Some(previous) = existing {
            if previous != id || !auth.administrator_authorization_valid(id, target) {
                return Err(AuthError::InvalidEnvelope);
            }
        } else {
            if !offered_tips.contains(&extension.group.dependencies) {
                return Err(AuthError::InvalidCausality);
            }
            auth.prepare_decoded_record(self.header(), header)?;
        }
        Ok(id)
    }
}

/// A complete original verified for one network, not an authorization decision.
/// Keep the typed header paired with the exact bytes until the store commits.
pub struct VerifiedOriginal {
    record: ManagementRecord,
    header: Header<ManagementExtension>,
}

impl VerifiedOriginal {
    pub fn verify(record: ManagementRecord, anchor: NetworkAnchor) -> Result<Self, AuthError> {
        let header = record.verify_complete(anchor)?;
        Ok(Self { record, header })
    }

    pub fn id(&self) -> Hash {
        self.header.hash()
    }

    pub fn into_record(self) -> ManagementRecord {
        self.record
    }

    pub fn into_parts(self) -> (ManagementRecord, Header<ManagementExtension>) {
        (self.record, self.header)
    }
}

/// Fixed signing inputs for platform tests, using the production preflight.
#[cfg(any(test, feature = "miocube-test-hooks"))]
#[doc(hidden)]
pub mod fixtures {
    use super::*;

    pub fn create(
        root: &SigningKey,
        admin: VerifyingKey,
        log_id: [u8; 16],
        body: Option<&[u8]>,
    ) -> (NetworkAnchor, ManagementRecord) {
        ManagementRecord::create_original(root, admin, log_id, body).unwrap()
    }

    pub fn author(
        auth: &ManagementAuth,
        key: &SigningKey,
        action: ManagementAction,
        cutoff: Option<ServiceFrontierCutoff>,
        log_id: [u8; 16],
        body: Option<&[u8]>,
    ) -> ManagementRecord {
        ManagementRecord::author_original(auth, key, action, cutoff, log_id, body).unwrap()
    }

    pub fn replay(anchor: NetworkAnchor, records: &[ManagementRecord]) -> ManagementAuth {
        let mut auth = ManagementAuth::new(anchor);
        for record in records {
            auth.accept_record(record.header(), record.body()).unwrap();
        }
        auth
    }

    /// The removal and demotion share a predecessor. The recovery grant
    /// names both heads, including the causally filtered removal.
    pub fn fixed_history() -> (NetworkAnchor, Vec<ManagementRecord>) {
        use ManagementAction::{AddMember, DemoteAdministrator, RemoveMember};

        let root = SigningKey::from_bytes(&[11; 32]);
        let admin = SigningKey::from_bytes(&[12; 32]);
        let member = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let recovered = SigningKey::from_bytes(&[14; 32]).verifying_key();
        let (anchor, genesis) = create(&root, admin.verifying_key(), [1; 16], None);
        let mut auth = ManagementAuth::new(anchor);
        auth.accept(genesis.header()).unwrap();
        let add = author(
            &auth,
            &admin,
            AddMember(member),
            None,
            [2; 16],
            Some(b"approval evidence"),
        );
        auth.accept_record(add.header(), add.body()).unwrap();
        let removal = author(&auth, &admin, RemoveMember(member), None, [3; 16], None);
        let demotion = author(
            &auth,
            &root,
            DemoteAdministrator(admin.verifying_key()),
            ServiceFrontierCutoff::from_heads([Hash::digest(b"observed service")]),
            [4; 16],
            None,
        );
        auth.accept(removal.header()).unwrap();
        auth.accept(demotion.header()).unwrap();
        let grant = ManagementRecord::grant_original(
            &auth,
            &root,
            recovered,
            auth.recovery_offer(),
            [5; 16],
        )
        .unwrap();
        (anchor, vec![genesis, add, removal, demotion, grant])
    }
}
