//! Explicit product onboarding over the existing leased browser node. Legacy
//! `start`, raw invitations and management APIs retain their original contract.
use super::*;
use crate::client_invitation::{BootstrapContact, ClientInvitation};
use crate::invitation_pairing::{PAIRING_ALPN, PairingInfo};
use crate::management_auth::ManagementRecord;

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = encryptRecovery)]
    async fn encrypt_recovery(
        seed: js_sys::Uint8Array,
        genesis: js_sys::Uint8Array,
        passphrase: String,
    ) -> Result<String, JsValue>;
}

pub(super) struct RecoveryDelivery {
    node: VerifyingKey,
    anchor: NetworkAnchor,
    generation: u64,
    card: Hash,
}

impl RecoveryDelivery {
    fn check(&self, saved: &SavedNode) -> Result<(), JsValue> {
        if saved.identity() != self.node
            || saved.generation != self.generation
            || saved.invitation()?.anchor != self.anchor
            || saved.creator_seed.is_none()
        {
            return Err(error("recovery credential changed"));
        }
        Ok(())
    }
}

impl SavedNode {
    pub(super) fn create(&mut self) -> Result<(), JsValue> {
        if self.invitation.is_some() || !self.records.is_empty() {
            return Err(error("a network is already selected"));
        }
        let root = SigningKey::generate();
        let (anchor, create) = ManagementRecord::create(&root, self.identity()).map_err(error)?;
        let mut material = anchor.root.as_bytes().to_vec();
        material.extend_from_slice(anchor.genesis.as_bytes());
        material.extend_from_slice(self.identity().as_bytes());
        self.invitation = Some(material);
        self.records = vec![create.into_parts()].into();
        self.authorization = Some(anchor.genesis);
        self.secret = Some(rand::random());
        self.creator_seed = Some(*root.as_bytes());
        self.recovery_exported = false;
        self.recovery_saved = false;
        self.verify()?;
        Ok(())
    }

    pub(super) fn select_invitation(&mut self, full: ClientInvitation) -> Result<(), JsValue> {
        let material = full.material_bytes().map_err(error)?;
        let invitation = Invitation::decode(&material)?;
        if self.invitation.is_some() && self.invitation()?.anchor != invitation.anchor {
            return Err(error("another network is already selected"));
        }
        if self.creator_seed.is_some() {
            return Err(error("creator already belongs to this network"));
        }
        let precode = full.precode_bytes().map_err(error)?;
        if self.invitation.as_ref().is_some_and(|old| old != &material) && precode.is_none() {
            return Err(error(
                "changing an ordinary request requires a fresh explicit attempt",
            ));
        }
        self.set_invitation(full, material, precode.as_deref());
        self.verify()?;
        Ok(())
    }

    fn set_invitation(
        &mut self,
        full: ClientInvitation,
        material: [u8; 96],
        precode: Option<&[u8; 128]>,
    ) {
        let old_request = self.admission_request_id();
        self.invitation = Some(material.to_vec());
        self.precode = precode.map(|bytes| bytes[96..].try_into().unwrap());
        if old_request != self.admission_request_id() {
            self.reset_admission_progress();
        }
        self.complete_invitation = Some(full);
    }
}

// A missing password never selects the paper format. Only an explicit UI
// confirmation for a paper-card operation can do so.
pub(super) fn import_recovery_card(
    text: &str,
    passphrase: Option<&str>,
    paper_confirmed: Option<bool>,
) -> Result<crate::recovery_card::RecoveryCard, JsValue> {
    use crate::recovery_card::{PlaintextPaperConfirmation, RecoveryCard};

    if paper_confirmed == Some(true) {
        if passphrase.is_some() {
            return Err(error(
                "choose either an encrypted card or a confirmed paper card",
            ));
        }
        RecoveryCard::import_paper(text, PlaintextPaperConfirmation::Confirmed).map_err(error)
    } else {
        RecoveryCard::import_encrypted(text, passphrase.unwrap_or_default()).map_err(error)
    }
}

impl BrowserNetwork {
    async fn save_recovery_card_export(
        &self,
        export: impl FnOnce(crate::recovery_card::RecoveryCard) -> Result<String, JsValue>,
    ) -> Result<String, JsValue> {
        self.gate
            .update_saved(|saved| {
                let seed = saved
                    .creator_seed
                    .ok_or_else(|| error("no genesis credential"))?;
                let card = crate::recovery_card::RecoveryCard::new(
                    seed,
                    saved.invitation()?.anchor.genesis,
                );
                let text = export(card)?;
                saved.recovery_exported = true;
                Ok(text)
            })
            .await
    }
}

impl Configuration {
    pub(super) fn import_contact(&mut self, invitation: &ClientInvitation) -> Result<(), JsValue> {
        let contact = invitation.bootstrap();
        contact.validate().map_err(error)?;
        if !self.relay_replacement && self.resource_permissions.replacement.is_none() {
            // The complete invitation's typed descriptor can extend defaults;
            // relay addresses in the endpoint candidate list are only hints.
            for relay in &contact.relays {
                origin(relay)?;
                if !self.relays.contains(relay) {
                    self.relays.push(relay.clone());
                }
            }
        }
        Ok(())
    }
}

struct PairingPermission(BrowserGate);
impl Drop for PairingPermission {
    fn drop(&mut self) {
        self.0.clear_pairing_peer();
    }
}

fn can_consume_guest_service(service: crate::service_policy::Service) -> bool {
    use crate::service_policy::Service::*;
    match service {
        Files => files::capable(),
        TcpForward | UdpForward | Web | Terminal => true,
        Clipboard | DesktopInput | DesktopStream | Notifications => false,
    }
}

fn checked_guest_invitation(
    invitation: &str,
) -> Result<
    (
        crate::service_policy::GuestInvitation,
        crate::service_policy::GuestStatus,
    ),
    JsValue,
> {
    let invitation =
        crate::service_policy::GuestInvitation::decode(invitation.as_bytes()).map_err(error)?;
    let scope = invitation
        .consumer_scope(can_consume_guest_service)
        .map_err(error)?
        .ok_or_else(|| error("此浏览器无法使用受邀功能，请用支持该功能的设备打开原邀请。"))?;
    Ok((invitation, scope))
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// A new independently identified creator. The complete credential and
    /// signed original Create are committed together, before the endpoint opens.
    pub async fn create(configuration: String) -> Result<BrowserNetwork, JsValue> {
        Self::start_onboarding(configuration, Startup::Create).await
    }

    /// Full text/link/QR material is validated and its permitted contact
    /// facilities imported before the browser binds any transport.
    pub async fn join(
        configuration: String,
        invitation: String,
    ) -> Result<BrowserNetwork, JsValue> {
        let full = ClientInvitation::decode(invitation.as_bytes()).map_err(error)?;
        Self::start_onboarding(configuration, Startup::Join(full)).await
    }
    pub async fn join_guest(
        configuration: String,
        invitation: String,
    ) -> Result<BrowserNetwork, JsValue> {
        let (invitation, _) = checked_guest_invitation(&invitation)?;
        Self::start_onboarding(configuration, Startup::Guest(invitation)).await
    }

    /// Validate and classify an invitation without opening storage or contacting
    /// the issuer. Returns the same scope the new guest entry can present.
    pub fn preflight_guest(invitation: String) -> Result<String, JsValue> {
        let (_, scope) = checked_guest_invitation(&invitation)?;
        serde_json::to_string(&scope).map_err(error)
    }

    /// Pre-network receiver. Possessing a node ID or route is insufficient:
    /// delivery must prove the private scanned capability on this exact TLS C.
    pub async fn pair(configuration: String) -> Result<BrowserNetwork, JsValue> {
        Self::start_onboarding(configuration, Startup::Pairing).await
    }

    /// The packaged page uses a single-use same-origin worker. Do not hold
    /// the writer across Argon2; a concurrent edit invalidates the export.
    pub async fn export_recovery_in_worker(&self, passphrase: String) -> Result<String, JsValue> {
        let (saved, _) = self.gate.snapshot().await?;
        let seed = saved.creator_seed.as_ref().ok_or_else(rejected)?;
        let anchor = saved.invitation()?.anchor;
        let text = encrypt_recovery(
            js_sys::Uint8Array::from(seed.as_slice()),
            js_sys::Uint8Array::from(anchor.genesis.as_bytes().as_slice()),
            passphrase,
        )
        .await?;
        let delivery = RecoveryDelivery {
            node: saved.identity(),
            anchor,
            generation: saved.generation,
            card: Hash::digest(text.as_bytes()),
        };
        let current = self.gate.installed().await?;
        delivery.check(&current)?;
        if self.observation_stop.is_cancelled() || current.creator_seed != saved.creator_seed {
            return Err(error("recovery credential changed"));
        }
        self.recovery_delivery.replace(Some(delivery));
        Ok(text)
    }

    /// The download adapter calls this only after requesting the exact card.
    /// A generated ciphertext alone never enables the saved-file confirmation.
    pub async fn record_recovery_delivery(&self, card: String) -> Result<(), JsValue> {
        let delivery = self
            .recovery_delivery
            .borrow_mut()
            .take()
            .ok_or_else(rejected)?;
        if delivery.card != Hash::digest(card.as_bytes()) {
            return Err(error("recovery delivery does not match the generated card"));
        }
        let stop = self.observation_stop.clone();
        self.gate
            .update_saved_owned(move |current| {
                if stop.is_cancelled() {
                    return Err(error("browser node disconnected"));
                }
                delivery.check(current)?;
                current.recovery_exported = true;
                Ok(())
            })
            .await
    }

    pub fn encrypt_recovery_material(
        seed: &[u8],
        genesis: &[u8],
        passphrase: String,
    ) -> Result<String, JsValue> {
        let card = crate::recovery_card::RecoveryCard::new(
            seed.try_into().map_err(error)?,
            Hash::from_bytes(genesis.try_into().map_err(error)?),
        );
        card.export_encrypted(&passphrase).map_err(error)
    }

    /// Encrypted export does not confirm the user saved the recovery card.
    pub async fn export_recovery_card(&mut self, passphrase: String) -> Result<String, JsValue> {
        self.save_recovery_card_export(|card| card.export_encrypted(&passphrase).map_err(error))
            .await
    }

    /// The caller must explicitly confirm that the plaintext is for a paper card.
    pub async fn export_paper_recovery_card(
        &mut self,
        paper_confirmed: bool,
    ) -> Result<String, JsValue> {
        if !paper_confirmed {
            return Err(error("paper card export requires explicit confirmation"));
        }
        self.save_recovery_card_export(|card| {
            Ok(card
                .export_paper(crate::recovery_card::PlaintextPaperConfirmation::Confirmed)
                .to_string())
        })
        .await
    }

    pub fn inspect_recovery_card(
        text: String,
        passphrase: Option<String>,
        paper_confirmed: Option<bool>,
    ) -> Result<String, JsValue> {
        let anchor = import_recovery_card(&text, passphrase.as_deref(), paper_confirmed)?.anchor();
        Ok(serde_json::json!({"network":anchor.root.to_string(),"genesis":anchor.genesis.to_string()}).to_string())
    }

    /// Explicit user acknowledgment that the exported card was saved.
    pub async fn acknowledge_recovery_saved(&mut self) -> Result<(), JsValue> {
        self.gate
            .update_saved(|saved| {
                if saved.creator_seed.is_none() || !saved.recovery_exported {
                    return Err(error("export the recovery card first"));
                }
                saved.recovery_saved = true;
                Ok(())
            })
            .await?;
        self.refresh_service_snapshot().await
    }

    pub fn invitation(&self) -> Result<String, JsValue> {
        let saved = self.gate.service_snapshot()?;
        saved.administrator()?;
        self.invitation_text(saved.own_invitation()?, None)
    }

    pub async fn precode_invitation(
        &mut self,
        expires_unix_seconds: u64,
        max_uses: Option<u64>,
    ) -> Result<String, JsValue> {
        self.issue_precode_with(expires_unix_seconds, max_uses, |code| {
            self.invitation_text(code[..96].try_into().unwrap(), Some(code))
        })
        .await
    }

    /// Continue the saved full invitation. Authorization-only is useful for a
    /// host pausing before secret delivery; it never reports admission complete.
    pub async fn request_join(&mut self, authorization_only: bool) -> Result<String, JsValue> {
        if self.pairing.is_some() {
            return Err(error("finish pairing before requesting admission"));
        }
        self.refresh_service_snapshot().await?;
        if self.saved.stage() == "Removed" {
            return Err(error("membership ended; start a new rejoin attempt"));
        }
        let attempt = self.saved.admission_attempt();
        if self.saved.complete_invitation.is_none() && attempt.is_none() {
            return Err(error("no saved invitation selected"));
        }
        if self.saved.stage() == "Complete"
            && attempt.is_none_or(|attempt| attempt.progress == ApplicationProgress::Complete)
        {
            self.check_store().await?;
            return Ok("Complete".into());
        }
        let mut wire = self.saved.invitation.clone().ok_or_else(rejected)?;
        let stage = if let Some(token) = self.saved.precode {
            wire.extend_from_slice(&token);
            self.request_precode(hex::encode(wire)).await?
        } else {
            self.request_admission(hex::encode(wire)).await?
        };
        if self.delivery.is_some() {
            if authorization_only {
                self.delivery = None;
            } else {
                return self.complete_admission().await;
            }
        }
        Ok(stage)
    }

    /// Explicitly make a new ordinary request using the saved invitation.
    pub async fn new_manual_attempt(&mut self) -> Result<(), JsValue> {
        self.refresh_service_snapshot().await?;
        if self.saved.stage() == "Removed" && self.saved.precode.is_none() {
            let invitation = self
                .saved
                .complete_invitation
                .clone()
                .ok_or_else(rejected)?;
            return self.begin_rejoin_attempt(invitation).await;
        }
        if !self.saved.manual_rejected
            || self.saved.precode.is_some()
            || self.saved.authorization.is_some()
        {
            return Err(error("no declined manual request"));
        }
        self.delivery = None;
        let mut next = self.saved.clone();
        next.request = rand::random();
        next.manual_rejected = false;
        next.reset_admission_progress();
        self.commit(next).await
    }

    /// Start rejoining after a verified removal with an ordinary invitation
    /// or a fresh precode, keeping the existing device key and network.
    /// Newly imported contact facilities take effect on the next start.
    pub async fn new_rejoin_attempt(&mut self, invitation: String) -> Result<(), JsValue> {
        self.refresh_service_snapshot().await?;
        self.begin_rejoin_attempt(ClientInvitation::decode(invitation.as_bytes()).map_err(error)?)
            .await
    }

    async fn begin_rejoin_attempt(&mut self, invitation: ClientInvitation) -> Result<(), JsValue> {
        let current = self.saved.stage();
        if !matches!(current, "Removed" | "AwaitingApproval" | "Rejected")
            || !self
                .saved
                .verify()?
                .is_some_and(|auth| auth.known_removed(self.saved.identity()))
        {
            return Err(error("no ended membership to rejoin"));
        }
        let material = invitation.material_bytes().map_err(error)?;
        if Invitation::decode(&material)?.anchor != self.saved.invitation()?.anchor {
            return Err(error("invitation belongs to another network"));
        }
        let precode = invitation.precode_bytes().map_err(error)?;
        let same_code = precode.as_ref().map(|code| &code[96..])
            == self.saved.precode.as_ref().map(|code| code.as_slice());
        if current == "AwaitingApproval"
            && same_code
            && self.saved.invitation.as_deref() == Some(&material)
        {
            return Ok(());
        }
        if precode.is_some() && same_code {
            return Err(error("rejoining with a precode requires a new code"));
        }
        let mut next = self.saved.clone();
        let mut resources = next.resources.clone().ok_or_else(rejected)?;
        resources.import_contact(&invitation)?;
        next.resources = Some(resources);
        next.authorization = None;
        next.secret = None;
        next.request = rand::random();
        next.manual_rejected = false;
        next.set_invitation(invitation, material, precode.as_deref());
        next.reset_admission_progress();
        self.delivery = None;
        self.commit(next).await
    }

    /// Private pairing material for trusted transfer to the administrator.
    pub fn pairing_information(&self) -> Result<String, JsValue> {
        self.pairing
            .as_ref()
            .ok_or_else(|| error("not a pairing receiver"))?
            .text()
            .map_err(error)
    }

    pub fn pairing_status(&self) -> String {
        serde_json::json!({"invitation_saved":self.pairing.is_some() && self.saved.complete_invitation.is_some()}).to_string()
    }

    pub async fn receive_invitation(&mut self) -> Result<(), JsValue> {
        self.refresh_service_snapshot().await?;
        let info = self
            .pairing
            .clone()
            .ok_or_else(|| error("not a pairing receiver"))?;
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        let attempt = crate::connection_coordinator::AttemptContext::new(
            deadline,
            tokio_util::sync::CancellationToken::new(),
        );
        let accepting = self.incoming.receive(PAIRING_ALPN, &attempt).await?;
        let (_scope, connection, delivery) = n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                let connection = Arc::new(
                    accepting
                        .with_caller_deadline(deadline)
                        .into_control()
                        .await
                        .map_err(error)?,
                )
                .retain_control();
                let scope = RequestConnection(Some(connection.clone()));
                let delivery =
                    crate::invitation_pairing::receive(&connection, self.endpoint.id(), &info)
                        .await
                        .map_err(error)?;
                Ok::<_, JsValue>((scope, connection, delivery))
            },
        )
        .await
        .map_err(|_| error("invitation delivery caller deadline"))??;
        self.refresh_service_snapshot().await?;
        if let Some(saved) = &self.saved.complete_invitation {
            if saved.encode().map_err(error)? != delivery.bytes {
                return Err(error("paired invitation cannot be replaced"));
            }
        } else {
            let mut next = self.saved.clone();
            let mut resources = next.resources.clone().ok_or_else(rejected)?;
            resources.import_contact(&delivery.invitation)?;
            next.select_invitation(delivery.invitation.clone())?;
            next.resources = Some(resources);
            // Once the write starts, publish it locally even if SAVE can no
            // longer reach the peer within the original deadline.
            self.commit(next).await?;
        }
        n0_future::time::timeout(
            deadline.saturating_duration_since(n0_future::time::Instant::now()),
            async {
                delivery.acknowledge().await.map_err(error)?;
                connection.revocation_handle().closed().await;
                Ok(())
            },
        )
        .await
        .map_err(|_| error("invitation delivery caller deadline"))?
    }

    /// Rebind only after SAVE, using the same saved identity and imported
    /// facilities. Ordinary approval or precode redemption remains necessary.
    pub async fn finish_pairing(&mut self) -> Result<BrowserNetwork, JsValue> {
        if self.pairing.is_none() || self.saved.complete_invitation.is_none() {
            return Err(error("no paired invitation saved"));
        }
        self.close().await;
        Self::start("{}".into()).await
    }

    pub async fn deliver_invitation(
        &mut self,
        pairing: String,
        invitation: String,
    ) -> Result<(), JsValue> {
        self.check_store().await?;
        self.administrator()?;
        let info = PairingInfo::decode(pairing.as_bytes()).map_err(error)?;
        let full = ClientInvitation::decode(invitation.as_bytes()).map_err(error)?;
        if full.contact() != self.endpoint.id()
            || full.anchor().map_err(error)? != self.gate.service_snapshot()?.invitation()?.anchor
        {
            return Err(rejected());
        }
        let ordinary = full.precode_bytes().map_err(error)?.is_none();
        if ordinary {
            let session = info.session_id();
            if self
                .pairing_delivery
                .as_ref()
                .is_none_or(|(id, _)| *id != session)
            {
                let delivery = crate::invitation_pairing::PairingDelivery::new(&info, full.clone())
                    .map_err(error)?;
                self.pairing_delivery = Some((session, delivery));
            }
            self.pairing_delivery
                .as_ref()
                .unwrap()
                .1
                .invitation_for(&info, self.gate.service_snapshot()?.own_invitation()?)
                .map_err(error)?;
        }
        self.gate.select_pairing_peer(info.receiver());
        let _permission = PairingPermission(self.gate.clone());
        let deadline = n0_future::time::Instant::now() + self.caller_budget;
        n0_future::time::timeout(self.caller_budget, async {
            let connection = Arc::new(
                self.endpoint
                    .connect_control_with_opts(
                        info.address().clone(),
                        PAIRING_ALPN,
                        iroh::endpoint::ConnectOptions::new().with_caller_deadline(deadline),
                    )
                    .await
                    .map_err(error)?
                    .await
                    .map_err(error)?,
            )
            .retain_control();
            let _scope = RequestConnection(Some(connection.clone()));
            let saved = self.gate.installed().await?;
            saved.administrator()?;
            let material = saved.own_invitation()?;
            if full.material_bytes().map_err(error)? != material {
                return Err(rejected());
            }
            if ordinary {
                self.pairing_delivery
                    .as_ref()
                    .ok_or_else(rejected)?
                    .1
                    .send(&connection, &info, material)
                    .await
                    .map_err(error)
            } else {
                crate::invitation_pairing::deliver(&connection, self.endpoint.id(), &info, &full)
                    .await
                    .map_err(error)
            }
        })
        .await
        .map_err(|_| error("invitation delivery caller deadline"))??;
        if ordinary {
            self.pairing_delivery.take();
        }
        Ok(())
    }

    /// Public resource choices and route descriptors contain no credentials.
    pub fn resource_configuration(&self) -> Result<String, JsValue> {
        serde_json::to_string(&self.gate.service_snapshot()?.resources).map_err(error)
    }
}

impl BrowserNetwork {
    pub(super) fn contact(&self) -> (EndpointAddr, BootstrapContact) {
        let mut address = self.endpoint.addr();
        let saved = self.gate.service_snapshot().ok();
        let resources = saved.as_ref().and_then(|saved| saved.resources.as_ref());
        let relays = resources
            .as_ref()
            .and_then(|resources| resources.allowed_relays().ok())
            .unwrap_or_default();
        address.addrs.retain(|address| match address {
            iroh_base::TransportAddr::Relay(relay) => relays.contains(relay),
            _ => true,
        });
        (
            address,
            BootstrapContact {
                relays: relays.iter().map(ToString::to_string).collect(),
            },
        )
    }
    fn invitation_text(
        &self,
        material: [u8; 96],
        precode: Option<[u8; 128]>,
    ) -> Result<String, JsValue> {
        let (address, bootstrap) = self.contact();
        ClientInvitation::new(material, address, precode, bootstrap)
            .and_then(|invitation| invitation.text())
            .map_err(error)
    }
}
