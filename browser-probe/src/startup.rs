//! Open and prepare one leased browser node before runtime assembly.
//! This module owns startup selection, validation and the first durable commit.
use super::*;

pub(super) struct PreparedNode {
    lease: Lease,
    raw: Option<String>,
    baseline: Option<(AppliedHistory, String)>,
    saved: SavedNode,
    configuration: Configuration,
    pairing_receiver: bool,
    restoring_identity: bool,
}

impl PreparedNode {
    pub(super) async fn load(configuration: String, startup: Startup) -> Result<Self, JsValue> {
        let input: ConfigurationInput = serde_json::from_str(&configuration).map_err(error)?;
        let selecting_member_identity = matches!(startup, Startup::Create | Startup::Join(_));
        let alias = input
            .device_alias
            .as_deref()
            .map(DeviceAlias::new)
            .transpose()
            .map_err(error)?;
        if alias.is_some() && !selecting_member_identity {
            return Err(error(
                "device_alias is only accepted when creating or joining a network",
            ));
        }
        let lease = Lease(acquire_node().await?.as_f64().ok_or_else(rejected)? as u32);
        let stored = read_node_parts(lease.0).await?;
        let (mut saved, raw) = if stored.is_null() {
            (SavedNode::fresh(SecretKey::generate().to_bytes()), None)
        } else if let Some(raw) = stored.as_string() {
            #[derive(Deserialize)]
            struct ReplacementMarker {
                #[serde(default)]
                miocube_replacement_retired: bool,
            }
            if serde_json::from_str::<ReplacementMarker>(&raw)
                .is_ok_and(|m| m.miocube_replacement_retired)
            {
                return Err(error(
                    "source retired after node replacement; use a separate device identity",
                ));
            }
            // SavedNode's resources decoder retires obsolete fields recursively.
            let saved: SavedNode = serde_json::from_str(&raw).map_err(|_| {
                error("browser materials corrupt; restore backup or explicitly clear and rejoin")
            })?;
            saved.check_snapshot_size(raw.len())?;
            (saved, Some(raw))
        } else {
            let (saved, version) = hydrate_history(&stored)?;
            (saved, Some(version))
        };
        if raw.is_some() {
            for node in
                std::iter::once(&saved).chain(saved.migration.iter().map(|m| m.inactive.as_ref()))
            {
                for checkpoint in &node.decision_pages {
                    if checkpoint.binding.anchor != node.invitation()?.anchor {
                        return Err(rejected());
                    }
                    checkpoint.prepare().map_err(error)?;
                }
                if let Some(checkpoint) = &node.admission_history {
                    checkpoint.prepare().map_err(error)?;
                }
            }
        }
        let baseline = if raw.is_some() {
            Some((saved.records.clone(), saved.metadata()?.0))
        } else {
            None
        };
        saved.verify()?;
        if !saved.pending.is_empty() && !saved.records.is_empty() {
            saved = saved.settle_pending()?;
        }
        saved.validate_rotation()?;
        saved.validate_migration()?;
        if !saved.device_naming.names.is_valid() {
            return Err(error("browser device display names are invalid"));
        }
        if saved.replacement_source.is_some() {
            return Err(error(
                "source paused for node replacement; explicitly finalize or abort the replacement",
            ));
        }
        let mut configuration = saved.resources.clone().unwrap_or_default();
        if let Some(path_selection) = input.path_selection {
            configuration.path_selection = path_selection;
        }
        if let Some(member_data) = input.member_data {
            member_data.validate()?;
            configuration.member_data = Some(member_data);
        }
        if let Some(member_data) = &configuration.member_data {
            member_data.validate()?;
        }
        if let Some(disabled) = input.member_data_relay_disabled {
            configuration.member_data_relay_disabled = disabled;
        }
        if let Some(enabled) = input.rtc_enabled {
            configuration.rtc_enabled = enabled;
        }
        if let Some(relays) = input.relays {
            configuration.relays = relays;
            configuration.relay_replacement = true;
        } else if !configuration.relay_replacement
            && let Some(invitation) = &saved.complete_invitation
        {
            // Previous releases also persisted address-only relay hints in
            // this inherited list. Rebuild grants from typed descriptors.
            configuration.relays = Configuration::default().relays;
            for relay in &invitation.bootstrap().relays {
                if !configuration.relays.contains(&relay.url) {
                    configuration.relays.push(relay.url.clone());
                }
            }
        }
        if let Some(disabled) = input.disabled {
            configuration.disabled = disabled;
        }
        if let Some(maintenance) = input.maintenance {
            configuration.maintenance = maintenance;
        }
        if let Some(permissions) = &input.resource_permissions {
            configuration.resource_permissions = permissions.clone();
        }
        let pairing_receiver = matches!(startup, Startup::Pairing);
        // A verified, selected network is usable locally regardless of its
        // admission history (including a creator awaiting card confirmation).
        let restoring_identity = matches!(startup, Startup::Restore(_))
            || matches!(startup, Startup::Existing)
                && raw.is_some()
                && (saved.invitation.is_some()
                    || saved.rotation.is_some()
                    || saved.migration.is_some());
        match startup {
            Startup::Recovery(card, contact) => saved.prepare_device_recovery(card, contact)?,
            Startup::Restore(backup) => {
                if saved.invitation.is_some() || !saved.records.is_empty() {
                    return Err(error("replacement requires empty target storage"));
                }
                let restored = SavedNode::from_node_backup(&backup)?;
                configuration = restored.resources.clone().ok_or_else(rejected)?;
                saved = restored.settle_pending()?;
            }
            Startup::Create => saved.create()?,
            Startup::Join(invitation) => {
                configuration.import_contact(&invitation)?;
                saved.select_invitation(invitation)?;
            }
            Startup::Guest(invitation) => {
                let ordinary = invitation.ordinary_contact().map_err(error)?;
                configuration.import_contact(&ordinary)?;
                saved.select_invitation(ordinary)?;
                saved.guest = Some(invitation);
            }
            Startup::Pairing if saved.invitation.is_some() => {
                return Err(error("a network is already selected"));
            }
            Startup::Existing | Startup::Pairing => {}
        }
        if let Some(controller) = input.congestion_control {
            configuration.congestion_control = controller;
        }
        if let Some(policy) = input.business_channel {
            configuration.business_channel = policy;
        }
        let key = SigningKey::from_bytes(&saved.key);
        let host_name = input.host_device_name.as_deref();
        if restoring_identity {
            saved
                .device_naming
                .refresh_system_name(&key, host_name)
                .map_err(error)?;
        } else {
            saved
                .device_naming
                .initialize_local(&key, host_name, alias.as_ref())
                .map_err(error)?;
        }
        if let Some(permissions) = input.resource_permissions {
            configuration.resource_permissions = permissions;
        }
        configuration
            .resource_permissions
            .validate()
            .map_err(error)?;
        configuration.maintenance.validate().map_err(error)?;
        crate::business_channel::ChannelContext::new(configuration.business_channel.clone())
            .map_err(error)?;
        #[cfg(feature = "rtc-probe")]
        if let Some(profile) = input.rtc_ice {
            configuration.rtc_ice = Some(profile);
        }
        Ok(Self {
            lease,
            raw,
            baseline,
            saved,
            configuration,
            pairing_receiver,
            restoring_identity,
        })
    }

    pub(super) fn configuration(&self) -> Configuration {
        self.configuration.clone()
    }
    pub(super) fn pairing_receiver(&self) -> bool {
        self.pairing_receiver
    }
    pub(super) fn requires_contact(&self) -> bool {
        !self.restoring_identity
    }
    pub(super) fn refresh_migration_resources(&mut self, configuration: &Configuration) {
        self.saved.refresh_migration_resources(configuration);
    }

    pub(super) async fn commit(
        self,
        configuration: Configuration,
    ) -> Result<(SavedNode, Arc<str>, Lease), JsValue> {
        let Self {
            lease,
            raw,
            baseline,
            mut saved,
            ..
        } = self;
        saved.resources = Some(configuration);
        if saved.invitation.is_some() {
            saved = saved.declare_files(false)?;
            saved = saved.declare_clipboard(false, false)?;
        }
        if let (Some(version), Some((records, metadata))) = (&raw, baseline)
            && records.same_version(&saved.records)
            && saved.metadata()?.0 == metadata
        {
            if !check_node(lease.0, version).await? {
                return Err(error("browser storage changed during startup"));
            }
            return Ok((saved, version.as_str().into(), lease));
        }
        let committed = serde_json::to_string(&saved).map_err(error)?;
        saved.check_snapshot_size(committed.len())?;
        let previous = raw.as_deref().map_or(JsValue::NULL, JsValue::from_str);
        save_node(lease.0, previous, committed.clone()).await?;
        Ok((saved, committed.into(), lease))
    }
}
