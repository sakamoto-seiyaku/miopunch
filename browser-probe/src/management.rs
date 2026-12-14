//! Device-local sessions can sign only daily actions. Privileged decisions
//! require the separate, action-specific DeviceOperation journal.
use super::*;
use crate::management_action::ManagementAction;
use crate::management_auth::ManagementRecord;

pub(super) struct Session {
    id: String,
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn begin_management_session(&mut self) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        if self.lease.is_none() || saved.creator_seed.is_some() && !saved.recovery_saved {
            return Err(rejected());
        }
        let id = hex::encode(rand::random::<[u8; 16]>());
        self.management = Some(Session { id: id.clone() });
        Ok(id)
    }
    /// Legacy ABI: a general genesis elevation window is always rejected.
    pub fn elevate_genesis(
        &mut self,
        session: String,
        seed: String,
        genesis: String,
        window_ms: u32,
    ) -> Result<(), JsValue> {
        self.session(&session)?;
        let _ = (seed, genesis, window_ms);
        Err(error(
            "general genesis windows are retired; propose and confirm one device operation",
        ))
    }
    pub fn exit_genesis_elevation(&mut self, session: String) -> Result<(), JsValue> {
        self.session(&session)?;
        Ok(())
    }
    pub fn end_management_session(&mut self, session: String) -> Result<(), JsValue> {
        self.session(&session)?;
        self.management = None;
        Ok(())
    }
    pub async fn manage(
        &mut self,
        session: String,
        action: String,
        target: String,
    ) -> Result<String, JsValue> {
        let target: VerifyingKey = target.parse().map_err(error)?;
        let action = match action.as_str() {
            "add-member" => ManagementAction::AddMember(target),
            "remove-member" => ManagementAction::RemoveMember(target),
            "appoint-administrator" => ManagementAction::AppointAdministrator(target),
            "demote-administrator" => ManagementAction::DemoteAdministrator(target),
            _ => return Err(error("unknown management action")),
        };
        self.session(&session)?;
        self.require_device_ready()?;
        let record = self
            .gate
            .update_saved_owned(move |saved| {
                let auth = saved.verify()?.ok_or_else(rejected)?;
                saved.commit_daily_action(&auth, action)
            })
            .await?;
        Ok(record.to_string())
    }
    pub async fn leave(&mut self, session: String) -> Result<String, JsValue> {
        self.manage(
            session,
            "remove-member".into(),
            self.saved.identity().to_string(),
        )
        .await
    }
}
impl BrowserNetwork {
    fn session(&mut self, id: &str) -> Result<&mut Session, JsValue> {
        self.management
            .as_mut()
            .filter(|session| session.id == id)
            .ok_or_else(|| error("management session ended or replaced"))
    }
}

impl SavedNode {
    fn commit_daily_action(
        &mut self,
        auth: &ManagementAuth,
        action: ManagementAction,
    ) -> Result<Hash, JsValue> {
        let key = SigningKey::from_bytes(&self.key);
        if action == ManagementAction::RemoveMember(self.identity()) {
            if self.active_stage() != Some(MembershipStage::Ready) {
                return Err(rejected());
            }
            let mut next = self.clone();
            let approval = next
                .operations
                .record_daily_departure(auth, &key, self.records.to_vec())
                .map_err(error)?;
            let id = approval.record_id();
            *self = next.merge_records(vec![(approval.record, None)])?;
            return Ok(id);
        }
        let header = self.author_action(auth, &key, action)?;
        let id = Hash::digest(&header);
        *self = self.merge_records(vec![(header, None)])?;
        Ok(id)
    }

    pub(super) fn author_action(
        &self,
        auth: &ManagementAuth,
        author: &SigningKey,
        action: ManagementAction,
    ) -> Result<Vec<u8>, JsValue> {
        if matches!(action, ManagementAction::AddMember(_)) {
            self.admissions_open()?;
        }
        if action.requires_genesis(auth.target_access(action.target())) {
            return Err(error("this action requires its own genesis confirmation"));
        }
        if author.verifying_key() != self.identity() || auth.anchor() != self.invitation()?.anchor {
            return Err(rejected());
        }
        Ok(ManagementRecord::author(auth, author, action, None)
            .map_err(error)?
            .header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::fixtures;

    #[test]
    fn browser_creation_and_daily_signature_match_the_shared_inputs() {
        let admin = SigningKey::from_bytes(&[12; 32]);
        let mut saved = SavedNode::fresh(*admin.as_bytes());
        saved.create().unwrap();
        let root = SigningKey::from_bytes(&saved.creator_seed.unwrap());
        let anchor = saved.invitation().unwrap().anchor;
        let auth = saved.verify().unwrap().unwrap();
        let genesis = auth.header_by_hash(anchor.genesis).unwrap();
        let (expected, create) =
            fixtures::create(&root, saved.identity(), genesis.extensions.log_id, None);
        assert_eq!(anchor, expected);
        assert_eq!(saved.records[0], create.into_parts());

        let member = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let action = ManagementAction::AddMember(member);
        let raw = saved.author_action(&auth, &admin, action).unwrap();
        let next = saved.merge_records(vec![(raw.clone(), None)]).unwrap();
        let applied = next.verify().unwrap().unwrap();
        let id = Hash::digest(&raw);
        let log = applied.header_by_hash(id).unwrap().extensions.log_id;
        let expected = fixtures::author(&auth, &admin, action, None, log, None);
        assert_eq!(raw, expected.header());
        assert_eq!(applied.tips(), vec![id]);
        assert_eq!(auth.tips(), vec![anchor.genesis]);
        let privileged = ManagementAction::AppointAdministrator(member);
        assert!(next.author_action(&applied, &root, privileged).is_err());
    }

    #[test]
    fn self_remove_persists_leave_delivery_but_peer_remove_does_not() {
        let admin = SigningKey::generate();
        let member = SigningKey::generate();
        let mut network = SavedNode::fresh(*admin.as_bytes());
        network.create().unwrap();
        network.recovery_exported = true;
        network.recovery_saved = true;
        let auth = network.verify().unwrap().unwrap();
        let grant = network
            .commit_daily_action(&auth, ManagementAction::AddMember(member.verifying_key()))
            .unwrap();
        let auth = network.verify().unwrap().unwrap();
        assert!(
            network
                .commit_daily_action(&auth, ManagementAction::RemoveMember(admin.verifying_key()),)
                .is_err()
        );

        let mut local = SavedNode::fresh(*member.as_bytes());
        local.invitation = network.invitation.clone();
        local.authorization = Some(grant);
        local.secret = network.secret;
        local.records = network.records.clone();
        let before_leave = local.clone();
        assert_eq!(local.stage(), "Complete");
        let removed = local
            .commit_daily_action(
                &auth,
                ManagementAction::RemoveMember(member.verifying_key()),
            )
            .unwrap();
        let mut reopened: SavedNode =
            serde_json::from_str(&serde_json::to_string(&local).unwrap()).unwrap();
        let auth_after = reopened.verify().unwrap().unwrap();
        assert_eq!(reopened.stage(), "Removed");
        let pending = reopened
            .operations
            .pending_departure(reopened.identity(), &auth_after)
            .unwrap();
        let approval = pending.approval.as_ref().unwrap();
        assert_eq!(approval.record_id(), removed);
        let operation = approval.operation.id;
        reopened
            .operations
            .confirm_departure_delivery(
                member.verifying_key(),
                operation,
                removed,
                admin.verifying_key(),
            )
            .unwrap();
        assert!(
            reopened
                .operations
                .pending_departure(reopened.identity(), &auth_after)
                .is_none()
        );

        network
            .commit_daily_action(
                &auth,
                ManagementAction::RemoveMember(member.verifying_key()),
            )
            .unwrap();
        let passive = before_leave
            .merge_records(network.records.to_vec())
            .unwrap();
        let passively_removed = passive.verify().unwrap().unwrap();
        assert!(
            passive
                .operations
                .pending_departure(member.verifying_key(), &passively_removed)
                .is_none()
        );
        assert_eq!(passive.stage(), "Removed");
    }
}
