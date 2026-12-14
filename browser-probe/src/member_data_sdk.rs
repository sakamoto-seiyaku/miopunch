//! Saved MID1 startup permission and SDK ownership. The carrier is installed
//! before Endpoint bind, then attached only to an actual admitted outer M.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct MemberDataConfiguration {
    pub(super) via: String,
    #[serde(default)]
    pub(super) forward_data: bool,
    #[serde(default)]
    pub(super) disabled: bool,
}
impl MemberDataConfiguration {
    pub(super) fn validate(&self) -> Result<(), JsValue> {
        self.via.parse::<iroh::EndpointId>().map_err(error)?;
        Ok(())
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    /// Whether this browser uses member data relay for its ordinary sessions.
    pub fn member_data_relay_enabled(&self) -> bool {
        self.member_relay.enabled()
    }

    /// Save the local preference and apply it to this running endpoint.
    pub async fn set_member_data_relay_enabled(&mut self, enabled: bool) -> Result<(), JsValue> {
        self.gate
            .update_saved(|saved| {
                let resources = saved.resources.as_mut().ok_or_else(rejected)?;
                if enabled
                    && !resources
                        .resource_permissions
                        .enabled(ResourceUse::DataRelay)
                {
                    return Err(error(
                        "data relay is disabled by the resource permission policy",
                    ));
                }
                resources.member_data_relay_disabled = !enabled;
                Ok(())
            })
            .await?;
        if !enabled {
            if let Some(mut lease) = self.member_data_lease.take() {
                let _ = lease.close().await;
            }
        }
        self.refresh_service_snapshot().await
    }

    /// Attach this node's startup-installed data client to an admitted outer
    /// member M from this same SDK node. Expiry never closes that outer M.
    pub async fn attach_member_data(
        &mut self,
        outer: &BrowserMemberConnection,
        lifetime_ms: u32,
        caller_ms: u32,
    ) -> Result<String, JsValue> {
        if self.member_data_lease.is_some() {
            return Err(error("MID1 already attached"));
        }
        if lifetime_ms == 0
            || lifetime_ms > 300000
            || caller_ms == 0
            || Duration::from_millis(caller_ms.into()) > self.caller_budget
            || self.endpoint.id() != outer.endpoint.id()
            || !self.gate.same_node(&outer.gate)
        {
            return Err(error("invalid MID1 attach scope or budget"));
        }
        let transport = self
            .member_data_transport
            .as_ref()
            .ok_or_else(|| error("MID1 not installed by saved startup configuration"))?
            .clone();
        let attempt = crate::connection_coordinator::AttemptContext::new(
            n0_future::time::Instant::now() + Duration::from_millis(caller_ms.into()),
            tokio_util::sync::CancellationToken::new(),
        );
        let permission = n0_future::time::timeout(
            attempt
                .deadline
                .saturating_duration_since(n0_future::time::Instant::now()),
            async {
                outer.qualified_snapshot().await?;
                self.gate.member_data_permission(&outer.connection).await
            },
        )
        .await
        .map_err(|_| error("MID1 attach caller deadline during qualification"))??;
        let gate = self.gate.clone();
        let lease = transport
            .attach(
                &outer.connection,
                permission,
                Duration::from_millis(lifetime_ms.into()),
                &attempt,
                move || gate.on_member_data_retired(),
            )
            .await
            .map_err(error)?;
        self.member_data_lease = Some(lease);
        self.member_data_address()
    }
    /// Existing 48-byte MID1 address: forwarding node identity + fresh route.
    /// Exchange this dynamic hint through an authorized contact mechanism.
    pub fn member_data_address(&self) -> Result<String, JsValue> {
        let address = self
            .member_data_transport
            .as_ref()
            .ok_or_else(rejected)?
            .address()
            .map_err(error)?;
        Ok(serde_json::json!({"transportId":address.id(),"dynamicRoute":hex::encode(address.data())}).to_string())
    }
    pub fn member_data_diagnostics(&self) -> String {
        let mut report = self
            .member_data_transport
            .as_ref()
            .map(|transport| transport.report())
            .unwrap_or_else(
                || serde_json::json!({"installed":false,"activeTasks":0,"ready":false}),
            );
        report["savedPathSelectionPolicy"] = serde_json::json!(
            self.saved
                .resources
                .as_ref()
                .map(|resources| &resources.path_selection)
        );
        report.to_string()
    }
    /// Normal member/1 coordinator dial, using the actual remote MID1 token.
    /// The hint does not skip target membership proof or release checks.
    pub fn member_data_connection_attempt(
        &self,
        target: String,
        dynamic_route: String,
        caller_ms: u32,
    ) -> Result<BrowserMemberAttempt, JsValue> {
        if caller_ms == 0 || Duration::from_millis(caller_ms.into()) > self.caller_budget {
            return Err(error(
                "member caller budget must fit the original browser budget",
            ));
        }
        let target: iroh::EndpointId = target.parse().map_err(error)?;
        let saved = self.gate.service_snapshot()?;
        if self.lease.is_none() || !BrowserGate::permits(&saved, target, BUSINESS_ALPN) {
            return Err(rejected());
        }
        if dynamic_route.len() != 96 {
            return Err(error("invalid MID1 route length"));
        }
        let bytes = hex::decode(dynamic_route).map_err(error)?;
        let route =
            iroh_base::CustomAddr::from_parts(crate::member_data::DATA_TRANSPORT_ID, &bytes);
        if !self
            .member_data_transport
            .as_ref()
            .is_some_and(|transport| transport.permits_address(&route))
        {
            return Err(error(
                "MID1 route does not match the current forwarding member",
            ));
        }
        Ok(BrowserMemberAttempt {
            endpoint: self.endpoint.clone(),
            gate: self.gate.clone(),
            address: EndpointAddr::new(target).with_addrs([iroh::TransportAddr::Custom(route)]),
            deadline: n0_future::time::Instant::now() + Duration::from_millis(caller_ms.into()),
            cancel: tokio_util::sync::CancellationToken::new(),
            started: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "rtc-probe")]
            rtc_transport: self.rtc_transport.clone(),
        })
    }
    /// Disable is durable and terminal for this generation; only MID1 retires.
    /// A later explicit enabled startup creates a fresh token, never revives it.
    pub async fn disable_member_data(&mut self) -> Result<String, JsValue> {
        self.gate
            .update_saved(|saved| {
                let entry = saved
                    .resources
                    .as_mut()
                    .and_then(|resources| resources.member_data.as_mut())
                    .ok_or_else(rejected)?;
                entry.disabled = true;
                Ok(())
            })
            .await?;
        self.refresh_service_snapshot().await?;
        if let Some(mut lease) = self.member_data_lease.take() {
            let _ = lease.close().await;
        }
        Ok(self.member_data_diagnostics())
    }
}
