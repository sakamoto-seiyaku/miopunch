//! Coherent Browser/Native portable node replacement, real storage ownership
//! and authorization quarantine. Portable secrets are exported only in an encrypted envelope.
use super::*;
use crate::{
    node_backup::{
        NodeBackup, PortableContact, PortableNode, PortableSettings, PortableTransport,
        ReplacementPackage, ReplacementReceipt, RestoredNode, SourceRuntime,
    },
    node_control_backup::JoinRequest,
    service_protocol::ServiceBundle,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SourcePause {
    pub package: ReplacementPackage,
    settings: PortableSettings,
}

fn browser_configuration(settings: &PortableSettings) -> Result<Configuration, JsValue> {
    let mut config: Configuration = settings
        .browser
        .clone()
        .map(|mut browser| {
            crate::config_contract::retire_configuration_fields(&mut browser);
            serde_json::from_value(browser)
        })
        .transpose()
        .map_err(error)?
        .unwrap_or_default();
    if settings.source == SourceRuntime::Native || settings.browser.is_none() {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct NativeDenials {
            disabled: BTreeSet<(String, ResourceUse)>,
            disabled_uses: BTreeSet<ResourceUse>,
            member_data_relay_disabled: bool,
        }

        let denials: NativeDenials = settings
            .native
            .as_ref()
            .map(|native| serde_json::from_value(native.clone()))
            .transpose()
            .map_err(error)?
            .unwrap_or_default();
        // The native contact bundle lists the effective portable grants. Do
        // not let a stale browser replacement override them or revive a
        // globally disabled purpose.
        config.relays = settings
            .contact
            .for_target(crate::config_contract::MAX_BROWSER_RELAYS)
            .map_err(error)?
            .to_vec();
        config.disabled.clear();
        config.resource_permissions = ResourcePermissions {
            replacement: None,
            disabled: denials.disabled,
            disabled_uses: denials.disabled_uses,
        };
        config.member_data_relay_disabled = denials.member_data_relay_disabled;
        config.relay_replacement = true;
        config.path_selection = settings.path_selection.clone();
        if !settings.maintenance.is_null() {
            config.maintenance =
                serde_json::from_value(settings.maintenance.clone()).map_err(error)?;
        }
    }
    let transport = settings.transport.resolve(None, None).map_err(error)?;
    config.business_channel = transport.business_channel;
    config.congestion_control = transport.congestion_control.unwrap_or_default();
    config.maintenance.validate().map_err(error)?;
    Ok(config)
}

impl SavedNode {
    fn node_backup(&self, source: &SourcePause) -> Result<NodeBackup, JsValue> {
        let mut admission = self.admission.clone();
        admission.own_request = if self.recovery.is_some() {
            None
        } else {
            Some(JoinRequest {
                contact: self.invitation()?.contact,
                request: self.request,
            })
        };
        let backup = NodeBackup {
            package: source.package.clone(),
            node: PortableNode {
                key: self.key,
                network: self.invitation()?.anchor,
                history: crate::device_operation::PortableHistory {
                    records: self.records.to_vec(),
                    operations: (*self.operations).clone(),
                },
                pending_records: self.pending.clone(),
                authorization: self.authorization,
                generation: self.generation,
                secret: self.secret,
                device_naming: self.device_naming.clone(),
                genesis_seed: self.creator_seed,
                recovery_exported: self.recovery_exported,
                recovery_saved: self.recovery_saved,
                complete_invitation: self.complete_invitation.clone(),
                services: self.services.to_vec(),
                guest: self.guest.clone(),
                custody: self.custody.clone(),
                recovery: self.recovery.clone(),
                recoveries: self.served_recoveries.clone(),
                admission,
                native_rotation: self.portable_rotation()?,
                settings: source.settings.clone(),
            },
        };
        backup.verify().map_err(error)?;
        Ok(backup)
    }
    pub(super) fn from_node_backup(backup: &NodeBackup) -> Result<Self, JsValue> {
        backup.verify().map_err(error)?;
        let node = &backup.node;
        let mut admission = node.admission.clone();
        admission.stop_restored_codes();
        let contact = admission
            .own_request
            .as_ref()
            .map(|r| r.contact)
            .or_else(|| node.recovery.as_ref().map(|r| r.contact))
            .or_else(|| node.complete_invitation.as_ref().map(|i| i.address().id))
            .or_else(|| node.guest.as_ref().map(|g| g.issuer.id))
            .unwrap_or(
                iroh_base::EndpointId::from_bytes(node.identity().as_bytes()).map_err(error)?,
            );
        let mut invitation = node.network.root.as_bytes().to_vec();
        invitation.extend_from_slice(node.network.genesis.as_bytes());
        invitation.extend_from_slice(contact.as_bytes());
        let precode = node
            .complete_invitation
            .as_ref()
            .map(crate::client_invitation::ClientInvitation::precode_bytes)
            .transpose()
            .map_err(error)?
            .flatten()
            .map(|bytes| bytes[96..].try_into().unwrap());
        let saved = Self {
            revision: Arc::new(()),
            version: 1,
            key: node.key,
            invitation: Some(invitation),
            request: admission
                .own_request
                .as_ref()
                .map(|r| r.request)
                .unwrap_or_else(rand::random),
            records: node.history.records.clone().into(),
            admission_history: None,
            rotation_history: None,
            decision_pages: Vec::new(),
            authorization: node.authorization,
            generation: node.generation,
            secret: node.secret,
            device_naming: node.device_naming.clone(),
            resources: Some(browser_configuration(&node.settings)?),
            pending: node.pending_records.clone(),
            precode,
            admission,
            creator_seed: node.genesis_seed,
            recovery_exported: node.recovery_exported,
            recovery_saved: node.recovery_saved,
            manual_rejected: false,
            confirmed_admission: None,
            complete_invitation: node.complete_invitation.clone(),
            services: node.services.clone().into(),
            guest: node.guest.clone(),
            operations: node.history.operations.clone().into(),
            custody: node.custody.clone(),
            custody_check: None,
            recovery: node.recovery.clone(),
            served_recoveries: node.recoveries.clone(),
            replacement_source: None,
            restored: Some(RestoredNode::new(backup.package.clone())),
            portable_settings: Some(node.settings.clone()),
            native_rotation: node.native_rotation.clone(),
            rotation: rotation::RotationState::from_portable(
                &node.native_rotation,
                node.network,
                node.generation,
            )?,
            migration: None,
        };
        saved.verify()?;
        Ok(saved)
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Explicit secret-bearing export. Services and endpoint owners are joined
    /// before the coherent snapshot; the source is durably paused before return.
    pub async fn prepare_node_replacement(
        &mut self,
        passphrase: String,
    ) -> Result<String, JsValue> {
        miocube_core::encrypted_envelope::validate_passphrase(&passphrase).map_err(error)?;
        self.refresh_service_snapshot().await?;
        self.require_device_ready()?;
        self.saved.admissions_open()?;
        self.saved.require_migration_settled_for_replacement()?;
        let result = async {
            self.disable_files().await?;
            self.stop_runtime().await;
            self.refresh_service_snapshot().await?;
            self.saved.admissions_open()?;
            self.saved.require_migration_settled_for_replacement()?;
            let mut settings = self
                .saved
                .portable_settings
                .clone()
                .unwrap_or(PortableSettings {
                    source: SourceRuntime::Browser,
                    native: None,
                    browser: None,
                    contact: Default::default(),
                    transport: Default::default(),
                    path_selection: Default::default(),
                    maintenance: serde_json::Value::Null,
                });
            settings.source = SourceRuntime::Browser;
            let config = self.saved.resources.clone().ok_or_else(rejected)?;
            settings.browser = Some(serde_json::to_value(&config).map_err(error)?);
            settings.contact = PortableContact {
                relays: config
                    .allowed_relays()?
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            };
            settings.transport = PortableTransport {
                business_channel: config.business_channel.clone(),
                congestion_control: Some(config.congestion_control),
            };
            settings.path_selection = config.path_selection.clone();
            settings.maintenance = serde_json::to_value(&config.maintenance).map_err(error)?;
            let source = SourcePause {
                package: ReplacementPackage::new(
                    self.saved.identity(),
                    self.saved.invitation()?.anchor,
                ),
                settings,
            };
            let text = self
                .saved
                .node_backup(&source)?
                .export_encrypted(&passphrase)
                .map_err(error)?;
            let mut next = self.saved.clone();
            next.replacement_source = Some(source);
            self.commit(next).await?;
            Ok::<_, JsValue>(text)
        }
        .await;
        self.close().await;
        result
    }

    pub async fn retry_node_replacement_backup(passphrase: String) -> Result<String, JsValue> {
        miocube_core::encrypted_envelope::validate_passphrase(&passphrase).map_err(error)?;
        let lease = Lease(acquire_node().await?.as_f64().ok_or_else(rejected)? as u32);
        let result = async {
            let raw = read_node(lease.0).await?.as_string().ok_or_else(rejected)?;
            let saved: SavedNode = serde_json::from_str(&raw).map_err(error)?;
            saved.verify()?;
            let source = saved
                .replacement_source
                .as_ref()
                .ok_or_else(|| error("source is not paused for replacement"))?;
            saved
                .node_backup(source)?
                .export_encrypted(&passphrase)
                .map_err(error)
        }
        .await;
        let released = release_node_and_wait(lease.0).await;
        drop(lease);
        released?;
        result
    }

    pub async fn restore_node_replacement(
        configuration: String,
        backup: String,
        passphrase: String,
    ) -> Result<BrowserNetwork, JsValue> {
        miocube_core::encrypted_envelope::validate_passphrase(&passphrase).map_err(error)?;
        let backup = NodeBackup::import_encrypted(&backup, &passphrase).map_err(error)?;
        Self::start_onboarding(configuration, Startup::Restore(backup)).await
    }

    pub async fn complete_node_replacement(&mut self, contact: String) -> Result<String, JsValue> {
        self.refresh_service_snapshot().await?;
        let restored = self
            .saved
            .restored
            .clone()
            .ok_or_else(|| error("not a restored replacement"))?;
        if let Some(receipt) = restored.receipt {
            return Ok(serde_json::json!({"ready":matches!(self.saved.stage(),"Complete"|"GuestActive"),"receipt":receipt,"reused":true}).to_string());
        }
        if self.saved.guest.is_some() {
            self.redeem_guest().await?;
        } else {
            let connection = self
                .connect_target(
                    contact.parse().map_err(error)?,
                    crate::service_policy::POLICY_ALPN,
                )
                .await?;
            let _close = RequestConnection(Some(connection.clone()));
            let mut stream = crate::data_stream::DataStream::open(&connection)
                .await
                .map_err(error)?;
            self.saved
                .service_bundle()
                .write(&mut stream)
                .await
                .map_err(error)?;
            let incoming =
                ServiceBundle::read_verified(&mut stream, self.saved.invitation()?.anchor)
                    .await
                    .map_err(error)?;
            self.apply_exchange_history(&incoming).await?;
            stream.finish().map_err(error)?;
        }
        self.refresh_service_snapshot().await?;
        let auth = self.saved.verify()?.ok_or_else(rejected)?;
        if self.saved.guest.is_none()
            && !auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == self.saved.identity())
        {
            return Err(error("restored membership is no longer valid"));
        }
        let mut next = self.saved.clone();
        let state = next.restored.as_mut().ok_or_else(rejected)?;
        let receipt = ReplacementReceipt::sign(
            state.package.clone(),
            state.destination,
            auth.tips(),
            &SigningKey::from_bytes(&self.saved.key),
        )
        .map_err(error)?;
        state.receipt = Some(receipt.clone());
        self.commit(next).await?;
        self.admission.receipt_ready.notify_one();
        Ok(serde_json::json!({"ready":matches!(self.saved.stage(),"Complete"|"GuestActive"),"receipt":receipt,"reused":false,
            "scope":"verified and saved from this contact; no global latest-state or physical single-instance claim"}).to_string())
    }

    pub fn node_replacement_status(&self) -> Result<String, JsValue> {
        if self.lease.is_none() {
            return Err(error("this node host is stopped"));
        }
        let saved = self.gate.service_snapshot()?;
        Ok(serde_json::json!({"restoration":saved.restored,
            "ready":matches!(saved.stage(),"Complete"|"GuestActive"),
            "scope":"local state; a restored snapshot requires a current authorized peer before ordinary use"}).to_string())
    }

    /// A strict replacement of the paused snapshot removes its software-held
    /// identity/root/admission/code secrets. External copies remain independent.
    pub async fn finalize_node_replacement(receipt: String) -> Result<String, JsValue> {
        let receipt: ReplacementReceipt = serde_json::from_str(&receipt).map_err(error)?;
        let lease = Lease(acquire_node().await?.as_f64().ok_or_else(rejected)? as u32);
        let result = async {
            let raw = read_node(lease.0).await?;
            let snapshot = raw.as_string().ok_or_else(rejected)?;
            let value: serde_json::Value = serde_json::from_str(&snapshot).map_err(error)?;
            if value["miocube_replacement_retired"] == true {
                let prior: ReplacementReceipt =
                    serde_json::from_value(value["receipt"].clone()).map_err(error)?;
                receipt.retirement(&prior.package, Some(&prior)).map_err(error)?;
                return Ok(serde_json::json!({"source_retired":true,"already_finalized":true,"network_departure_published":false}).to_string());
            }
            let saved: SavedNode = serde_json::from_str(&snapshot).map_err(error)?;
            saved.verify()?;
            let source = saved
                .replacement_source
                .as_ref()
                .ok_or_else(|| error("source is not paused for replacement"))?;
            receipt.retirement(&source.package, None).map_err(error)?;
            let tombstone = serde_json::json!({
                "miocube_replacement_retired": true,
                "receipt": receipt
            })
            .to_string();
            save_node(lease.0, raw, tombstone).await?;
            Ok(serde_json::json!({"source_retired":true,"already_finalized":false,"network_departure_published":false}).to_string())
        }
        .await;
        let released = release_node_and_wait(lease.0).await;
        drop(lease);
        released?;
        result
    }

    pub async fn abort_node_replacement(
        package: String,
        target_not_activated: bool,
    ) -> Result<(), JsValue> {
        if !target_not_activated {
            return Err(error(
                "target activation must be ruled out before source resumption",
            ));
        }
        let id: Hash = package.parse().map_err(error)?;
        let lease = Lease(acquire_node().await?.as_f64().ok_or_else(rejected)? as u32);
        let result = async {
            let raw = read_node(lease.0).await?;
            let snapshot = raw.as_string().ok_or_else(rejected)?;
            let mut saved: SavedNode = serde_json::from_str(&snapshot).map_err(error)?;
            saved.verify()?;
            if saved
                .replacement_source
                .as_ref()
                .is_none_or(|s| s.package.id != id)
            {
                return Err(rejected());
            }
            saved.replacement_source = None;
            save_node(lease.0, raw, serde_json::to_string(&saved).map_err(error)?).await?;
            Ok(())
        }
        .await;
        let released = release_node_and_wait(lease.0).await;
        drop(lease);
        released?;
        result
    }
}
