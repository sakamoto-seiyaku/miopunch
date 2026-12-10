//! Open and prepare one leased browser node before runtime assembly.
//! This module owns startup selection, validation and the first durable commit.
use super::*;

pub(super) struct PreparedNode {
    lease: Lease,
    raw: JsValue,
    saved: SavedNode,
    configuration: Configuration,
    pairing_receiver: bool,
    reopening_application: Option<AdmissionAttempt>,
}

impl PreparedNode {
    pub(super) async fn load(
        configuration: String,
        caller_override: Option<Duration>,
        startup: Startup,
    ) -> Result<Self, JsValue> {
        let input: ConfigurationInput = serde_json::from_str(&configuration).map_err(error)?;
        let lease = Lease(acquire_node().await?.as_f64().ok_or_else(rejected)? as u32);
        let raw = read_node(lease.0).await?;
        let mut saved: SavedNode = if let Some(raw) = raw.as_string() {
            #[derive(Deserialize)]
            struct ReplacementMarker {
                #[serde(default)]
                miopunch_replacement_retired: bool,
            }
            if serde_json::from_str::<ReplacementMarker>(&raw)
                .is_ok_and(|m| m.miopunch_replacement_retired)
            {
                return Err(error(
                    "source retired after node replacement; use a separate device identity",
                ));
            }
            let mut stored: serde_json::Value = serde_json::from_str(&raw).map_err(|_| {
                error("browser materials corrupt; restore backup or explicitly clear and rejoin")
            })?;
            crate::config_contract::retire_saved_channel_fields(&mut stored);
            let saved: SavedNode = serde_json::from_value(stored).map_err(|_| {
                error("browser materials corrupt; restore backup or explicitly clear and rejoin")
            })?;
            saved.check_snapshot_size(raw.len())?;
            for node in
                std::iter::once(&saved).chain(saved.migration.iter().map(|m| m.inactive.as_ref()))
            {
                if let Some(checkpoint) = &node.admission_history {
                    checkpoint.prepare().map_err(error)?;
                }
            }
            saved
        } else {
            SavedNode::fresh(SecretKey::generate().to_bytes())
        };
        saved.verify()?;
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
        if let Some(congestion_control) = input.congestion_control {
            configuration.congestion_control = congestion_control;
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
                if !configuration.relays.contains(relay) {
                    configuration.relays.push(relay.clone());
                }
            }
        }
        if let Some(disabled) = input.disabled {
            configuration.disabled = disabled;
        }
        if let Some(mqtt) = input.mqtt {
            configuration.mqtt = mqtt;
            configuration.mqtt_replacement = true;
        }
        if let Some(irc) = input.irc {
            configuration.irc = irc;
            configuration.irc_replacement = true;
        }
        if let Some(routes) = input.contact_routes {
            configuration.contact_routes = routes;
        }
        if let Some(maintenance) = input.maintenance {
            configuration.maintenance = maintenance;
        }
        if let Some(permissions) = &input.resource_permissions {
            configuration.resource_permissions = permissions.clone();
        }
        let pairing_receiver = matches!(startup, Startup::Pairing);
        let reopening_application =
            if matches!(&startup, Startup::Existing) && caller_override.is_none() {
                saved.admission_attempt()
            } else {
                None
            };
        match startup {
            Startup::Recovery(card, contact) => saved.prepare_device_recovery(card, contact)?,
            Startup::Restore(backup) => {
                if saved.invitation.is_some() || !saved.records.is_empty() {
                    return Err(error("replacement requires empty target storage"));
                }
                let restored = SavedNode::from_node_backup(&backup)?;
                configuration = restored.resources.clone().ok_or_else(rejected)?;
                saved = restored;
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
        if let Some(policy) = input.business_channel {
            configuration.business_channel = policy;
        }
        if let Some(name) = input.host_device_name {
            saved
                .device_naming
                .names
                .seed_local(&SigningKey::from_bytes(&saved.key), &name);
        }
        if let Some(permissions) = input.resource_permissions {
            configuration.resource_permissions = permissions;
        }
        configuration.resource_permissions.validate().map_err(error)?;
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
            saved,
            configuration,
            pairing_receiver,
            reopening_application,
        })
    }

    pub(super) fn configuration(&self) -> Configuration {
        self.configuration.clone()
    }
    pub(super) fn pairing_receiver(&self) -> bool {
        self.pairing_receiver
    }
    pub(super) fn reopening_application(&self) -> Option<AdmissionAttempt> {
        self.reopening_application
    }
    pub(super) fn migration_resources(
        &mut self,
        configuration: &Configuration,
    ) -> Option<Configuration> {
        self.saved.reopen_migration_resources(configuration)
    }

    pub(super) async fn commit(
        self,
        configuration: Configuration,
    ) -> Result<(SavedNode, Arc<str>, Lease), JsValue> {
        let Self {
            lease,
            raw,
            mut saved,
            ..
        } = self;
        saved.resources = Some(configuration);
        if saved.invitation.is_some() {
            saved = saved.declare_files(false)?;
            saved = saved.declare_clipboard(false, false)?;
        }
        let committed = serde_json::to_string(&saved).map_err(error)?;
        let previous = raw
            .as_string()
            .map_or(JsValue::NULL, |raw| JsValue::from_str(&raw));
        if raw.as_string().as_deref() != Some(&committed) {
            save_node(lease.0, previous, committed.clone()).await?;
        }
        Ok((saved, committed.into(), lease))
    }
}
