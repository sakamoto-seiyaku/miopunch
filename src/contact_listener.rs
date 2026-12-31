//! Ordered priority side-channel contact listener and initiator staggered dial helper.
//!
//! Consumes the user's ordered `Vec<SignalingRule>` and `Vec<CustomNodeSpec>` table:
//! - **Responder residency**: extracts enabled `Mqtt` / `Irc` side-channel rules in exact
//!   priority order and keeps **at most one active side-channel listener resident** on the
//!   highest-priority healthy broker. On connect, subscribe/join, or keepalive failure,
//!   records exponential circuit-breaker cooldown (`DiscoveryBackoff`: `5s -> 15s -> 60s`,
//!   max `300s`) and immediately fails over to the next enabled side-channel rule. Once a
//!   higher-priority broker's cooldown expires, cleanly probes and fails back if healthy.
//!   Supports live `update_rules(Vec<SignalingRule>, Vec<CustomNodeSpec>)` hot-updates.
//! - **Initiator staggered dial**: [`send_ordered_side_channel_contact`] and
//!   [`dial_ordered_side_channel_reply`] try enabled side-channel rules in exact user
//!   priority order, skipping brokers currently in local circuit-breaker cooldown unless
//!   all enabled side-channels are in cooldown.

use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use miocube_core::{irc_datagram::Profile as IrcProfile, mqtt_datagram::SideChannelKey};
use miocube_types::{
    NodeId,
    host_ipc::LocalApiSecret,
    network_policy::{CustomNodeCapability, CustomNodeSpec, SignalingRule, SignalingTransportKind},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    irc_transport::{
        IrcBrokerConfig, IrcContactSession, publish_and_await_irc_reply, publish_irc_contact,
    },
    mqtt_discovery::{
        ContactPayload, DiscoveryBackoff, MqttBrokerConfig, MqttContactSession,
        publish_and_await_mqtt_reply, publish_mqtt_contact,
    },
};

const INCOMING_QUEUE_CAPACITY: usize = 64;
const COMMAND_QUEUE_CAPACITY: usize = 32;

/// Backup side-channel transport kind supported by [`OrderedContactListener`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideChannelKind {
    Mqtt,
    Irc,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct BrokerKey {
    kind: SideChannelKind,
    canonical_url: String,
}

fn canonicalize_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// One enabled MQTT or IRC side-channel entry resolved from `Vec<SignalingRule>` + `Vec<CustomNodeSpec>`.
#[derive(Clone, Eq, PartialEq)]
pub struct ResolvedSideChannelRule {
    pub index: usize,
    pub kind: SideChannelKind,
    pub url: String,
    pub auth_token: Option<LocalApiSecret>,
}

impl std::fmt::Debug for ResolvedSideChannelRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedSideChannelRule")
            .field("index", &self.index)
            .field("kind", &self.kind)
            .field("url", &self.url)
            .field("has_auth_token", &self.auth_token.is_some())
            .finish()
    }
}

impl ResolvedSideChannelRule {
    fn broker_key(&self) -> BrokerKey {
        BrokerKey {
            kind: self.kind,
            canonical_url: canonicalize_url(&self.url),
        }
    }

    fn same_endpoint_and_auth(&self, other: &Self) -> bool {
        self.kind == other.kind
            && canonicalize_url(&self.url) == canonicalize_url(&other.url)
            && self.auth_token == other.auth_token
    }
}

/// Extract enabled `Mqtt` and `Irc` side-channel rules in exact user priority order,
/// attaching any matching `auth_token` from `custom_nodes` and deduplicating repeated URLs.
pub fn resolve_side_channel_rules(
    rules: &[SignalingRule],
    custom_nodes: &[CustomNodeSpec],
) -> Vec<ResolvedSideChannelRule> {
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        if !rule.enabled {
            continue;
        }
        let kind = match rule.kind {
            SignalingTransportKind::Mqtt => SideChannelKind::Mqtt,
            SignalingTransportKind::Irc => SideChannelKind::Irc,
            SignalingTransportKind::IrohRelay | SignalingTransportKind::MemberRelay => continue,
        };
        let Some(raw_url) = rule.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
            continue;
        };
        let canonical = canonicalize_url(raw_url);
        let key = BrokerKey {
            kind,
            canonical_url: canonical.clone(),
        };
        if !seen.insert(key) {
            continue;
        }
        let auth_token = custom_nodes.iter().find_map(|node| {
            let url_matches = canonicalize_url(&node.url) == canonical;
            let cap_matches = node.capabilities.is_empty()
                || node.capabilities.contains(&CustomNodeCapability::Signaling);
            (url_matches && cap_matches)
                .then_some(node.auth_token.clone())
                .flatten()
        });
        resolved.push(ResolvedSideChannelRule {
            index,
            kind,
            url: raw_url.to_owned(),
            auth_token,
        });
    }
    resolved
}

/// Lifecycle phase of [`OrderedContactListener`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactListenerPhase {
    Idle,
    Connecting,
    Resident,
    FailingOver,
    CoolingDown,
    Stopped,
}

/// Currently active resident side-channel broker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveSideChannel {
    pub kind: SideChannelKind,
    pub url: String,
    pub rule_index: usize,
}

/// Snapshot of one broker's circuit-breaker cooldown state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BrokerCooldownSnapshot {
    pub kind: SideChannelKind,
    pub url: String,
    pub failures: u32,
    pub cooldown_remaining_ms: u64,
}

/// Observable status of [`OrderedContactListener`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContactListenerStatus {
    pub phase: ContactListenerPhase,
    pub active_rule: Option<ActiveSideChannel>,
    pub rules_count: usize,
    pub failovers: u64,
    pub failbacks: u64,
    pub received_contacts: u64,
    pub last_error: Option<String>,
    pub broker_cooldowns: Vec<BrokerCooldownSnapshot>,
}

impl Default for ContactListenerStatus {
    fn default() -> Self {
        Self {
            phase: ContactListenerPhase::Idle,
            active_rule: None,
            rules_count: 0,
            failovers: 0,
            failbacks: 0,
            received_contacts: 0,
            last_error: None,
            broker_cooldowns: Vec::new(),
        }
    }
}

/// Decrypted contact payload received by [`OrderedContactListener`].
#[derive(Clone, Debug)]
pub struct IncomingSideChannelContact {
    pub payload: ContactPayload,
    pub via_kind: SideChannelKind,
    pub via_url: String,
    pub received_at: Instant,
}

/// Configuration for [`OrderedContactListener`].
#[derive(Clone)]
pub struct ContactListenerConfig {
    /// Exponential circuit-breaker schedule (default: `5s -> 15s -> 60s -> 180s -> 300s`).
    pub backoff_schedule: Vec<Duration>,
    pub keep_alive: Duration,
    pub connect_timeout: Duration,
    pub probe_timeout: Duration,
    pub irc_profile: IrcProfile,
    /// Optional per-node target blinding for MQTT contact topics (`None` = network-wide contact topic).
    pub target_node: Option<NodeId>,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
    /// Whether the listener may hold an active resident broker connection.
    /// When `false`, the listener stays in [`ContactListenerPhase::Idle`] with
    /// zero TCP connections until promoted via `set_residency_enabled(true)`.
    pub residency_enabled: bool,
}

impl Default for ContactListenerConfig {
    fn default() -> Self {
        Self {
            backoff_schedule: DiscoveryBackoff::default_schedule(),
            keep_alive: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(5),
            irc_profile: IrcProfile::default(),
            target_node: None,
            tls_config: None,
            residency_enabled: true,
        }
    }
}

impl std::fmt::Debug for ContactListenerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContactListenerConfig")
            .field("backoff_schedule", &self.backoff_schedule)
            .field("keep_alive", &self.keep_alive)
            .field("connect_timeout", &self.connect_timeout)
            .field("probe_timeout", &self.probe_timeout)
            .field("target_node", &self.target_node)
            .field("residency_enabled", &self.residency_enabled)
            .finish()
    }
}

enum ListenerCommand {
    UpdateRules {
        rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
        ack: oneshot::Sender<()>,
    },
    SetResidencyEnabled {
        enabled: bool,
        ack: oneshot::Sender<()>,
    },
    PublishReply {
        payload: ContactPayload,
        ack: oneshot::Sender<io::Result<()>>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

enum ActiveSession {
    Mqtt(MqttContactSession),
    Irc(IrcContactSession),
}

impl ActiveSession {
    async fn connect(
        rule: &ResolvedSideChannelRule,
        key: &SideChannelKey,
        cfg: &ContactListenerConfig,
        timeout: Duration,
    ) -> io::Result<Self> {
        match rule.kind {
            SideChannelKind::Mqtt => {
                let broker_cfg = MqttBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    keep_alive: cfg.keep_alive,
                    connect_timeout: timeout,
                    tls_config: cfg.tls_config.clone(),
                };
                let session = MqttContactSession::connect(&broker_cfg, key, cfg.target_node).await?;
                Ok(Self::Mqtt(session))
            }
            SideChannelKind::Irc => {
                let broker_cfg = IrcBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    profile: cfg.irc_profile.clone(),
                    keep_alive: cfg.keep_alive,
                    connect_timeout: timeout,
                    tls_config: cfg.tls_config.clone(),
                };
                let session = IrcContactSession::connect(&broker_cfg, key).await?;
                Ok(Self::Irc(session))
            }
        }
    }

    async fn recv_next(&mut self, rule: &ResolvedSideChannelRule) -> io::Result<IncomingSideChannelContact> {
        match self {
            Self::Mqtt(s) => {
                let received = s.recv_next().await?;
                Ok(IncomingSideChannelContact {
                    payload: received.payload,
                    via_kind: SideChannelKind::Mqtt,
                    via_url: rule.url.clone(),
                    received_at: received.received_at,
                })
            }
            Self::Irc(s) => {
                let received = s.recv_next().await?;
                Ok(IncomingSideChannelContact {
                    payload: received.payload,
                    via_kind: SideChannelKind::Irc,
                    via_url: rule.url.clone(),
                    received_at: received.received_at,
                })
            }
        }
    }

    async fn publish(&mut self, payload: &ContactPayload) -> io::Result<()> {
        match self {
            Self::Mqtt(s) => s.publish(payload).await,
            Self::Irc(s) => s.publish(payload).await,
        }
    }

    async fn close(&mut self) {
        match self {
            Self::Mqtt(s) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), s.close()).await;
            }
            Self::Irc(s) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), s.close()).await;
            }
        }
    }
}

/// Cloneable control handle for hot-updating, publishing replies on, or stopping
/// a running [`OrderedContactListener`] without holding its incoming receiver.
#[derive(Clone)]
pub struct ContactListenerControl {
    cmd_tx: mpsc::Sender<ListenerCommand>,
    status_rx: watch::Receiver<ContactListenerStatus>,
}

impl ContactListenerControl {
    pub async fn update_rules(
        &self,
        rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
    ) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::UpdateRules {
                rules,
                custom_nodes,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))
    }

    pub async fn set_residency_enabled(&self, enabled: bool) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::SetResidencyEnabled {
                enabled,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))
    }

    pub async fn publish_on_active(&self, payload: ContactPayload) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::PublishReply {
                payload,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?
    }

    pub fn status(&self) -> ContactListenerStatus {
        self.status_rx.borrow().clone()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<ContactListenerStatus> {
        self.status_rx.clone()
    }

    pub async fn shutdown(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ListenerCommand::Shutdown { ack: ack_tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), ack_rx).await;
        }
    }
}

/// Control handle for a running [`OrderedContactListener`].
pub struct ContactListenerHandle {
    cmd_tx: mpsc::Sender<ListenerCommand>,
    incoming_rx: mpsc::Receiver<IncomingSideChannelContact>,
    status_rx: watch::Receiver<ContactListenerStatus>,
}

impl ContactListenerHandle {
    pub fn split(
        self,
    ) -> (
        ContactListenerControl,
        mpsc::Receiver<IncomingSideChannelContact>,
    ) {
        (
            ContactListenerControl {
                cmd_tx: self.cmd_tx,
                status_rx: self.status_rx,
            },
            self.incoming_rx,
        )
    }
    /// Spawn a new ordered side-channel responder listener.
    pub fn spawn(
        rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
        key: SideChannelKey,
        config: ContactListenerConfig,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_QUEUE_CAPACITY);
        let (status_tx, status_rx) = watch::channel(ContactListenerStatus::default());

        let residency_enabled = config.residency_enabled;
        let actor = ListenerActor {
            rules: resolve_side_channel_rules(&rules, &custom_nodes),
            residency_enabled,
            key,
            config,
            backoffs: HashMap::new(),
            active: None,
            failovers: 0,
            failbacks: 0,
            received_contacts: 0,
            last_error: None,
            incoming_tx,
            status_tx,
        };
        tokio::spawn(actor.run(cmd_rx));

        Self {
            cmd_tx,
            incoming_rx,
            status_rx,
        }
    }

    /// Hot-update the user's signaling priority table and custom node specifications.
    pub async fn update_rules(
        &self,
        rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
    ) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::UpdateRules {
                rules,
                custom_nodes,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))
    }

    /// Publish an encrypted contact reply directly through the currently active resident session.
    pub async fn publish_on_active(&self, payload: ContactPayload) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::PublishReply {
                payload,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?
    }

    /// Receive the next decrypted incoming contact message.
    pub async fn recv(&mut self) -> Option<IncomingSideChannelContact> {
        self.incoming_rx.recv().await
    }

    pub fn status(&self) -> ContactListenerStatus {
        self.status_rx.borrow().clone()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<ContactListenerStatus> {
        self.status_rx.clone()
    }

    /// Enable or pause resident broker connections. Pausing cleanly closes any
    /// active session and returns to [`ContactListenerPhase::Idle`] with zero TCP connections.
    pub async fn set_residency_enabled(&self, enabled: bool) -> io::Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::SetResidencyEnabled {
                enabled,
                ack: ack_tx,
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))?;
        ack_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "contact listener stopped"))
    }

    /// Cleanly stop the listener and close any resident broker connection.
    pub async fn shutdown(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ListenerCommand::Shutdown { ack: ack_tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), ack_rx).await;
        }
    }
}

/// Entry-point alias for spawning an ordered backup side-channel listener.
pub struct OrderedContactListener;

impl OrderedContactListener {
    pub fn spawn(
        rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
        key: SideChannelKey,
        config: ContactListenerConfig,
    ) -> ContactListenerHandle {
        ContactListenerHandle::spawn(rules, custom_nodes, key, config)
    }
}

struct ActiveResident {
    rule: ResolvedSideChannelRule,
    priority_pos: usize,
    session: ActiveSession,
}

struct ListenerActor {
    rules: Vec<ResolvedSideChannelRule>,
    residency_enabled: bool,
    key: SideChannelKey,
    config: ContactListenerConfig,
    backoffs: HashMap<BrokerKey, DiscoveryBackoff>,
    active: Option<ActiveResident>,
    failovers: u64,
    failbacks: u64,
    received_contacts: u64,
    last_error: Option<String>,
    incoming_tx: mpsc::Sender<IncomingSideChannelContact>,
    status_tx: watch::Sender<ContactListenerStatus>,
}

impl ListenerActor {
    fn publish_status(&self, phase: ContactListenerPhase) {
        let now = Instant::now();
        let broker_cooldowns = self
            .rules
            .iter()
            .filter_map(|rule| {
                let backoff = self.backoffs.get(&rule.broker_key())?;
                let rem = backoff.cooldown_remaining(now)?;
                Some(BrokerCooldownSnapshot {
                    kind: rule.kind,
                    url: rule.url.clone(),
                    failures: backoff.failures(),
                    cooldown_remaining_ms: rem.as_millis() as u64,
                })
            })
            .collect();
        let active_rule = self.active.as_ref().map(|a| ActiveSideChannel {
            kind: a.rule.kind,
            url: a.rule.url.clone(),
            rule_index: a.rule.index,
        });
        let _ = self.status_tx.send(ContactListenerStatus {
            phase,
            active_rule,
            rules_count: self.rules.len(),
            failovers: self.failovers,
            failbacks: self.failbacks,
            received_contacts: self.received_contacts,
            last_error: self.last_error.clone(),
            broker_cooldowns,
        });
    }

    fn is_in_cooldown(&self, rule: &ResolvedSideChannelRule, now: Instant) -> bool {
        self.backoffs
            .get(&rule.broker_key())
            .is_some_and(|b| b.is_in_cooldown(now))
    }

    fn record_failure(&mut self, rule: &ResolvedSideChannelRule, err: &io::Error) {
        let key = rule.broker_key();
        let schedule = self.config.backoff_schedule.clone();
        self.backoffs
            .entry(key)
            .or_insert_with(|| DiscoveryBackoff::with_schedule(schedule))
            .record_failure(Instant::now());
        self.last_error = Some(format!("{:?} {}: {err}", rule.kind, rule.url));
    }

    fn record_success(&mut self, rule: &ResolvedSideChannelRule) {
        if let Some(backoff) = self.backoffs.get_mut(&rule.broker_key()) {
            backoff.record_success();
        }
    }

    /// Find the highest-priority enabled rule not currently in cooldown.
    fn next_ready_rule(&self, now: Instant) -> Option<(usize, ResolvedSideChannelRule)> {
        self.rules
            .iter()
            .enumerate()
            .find(|(_, rule)| !self.is_in_cooldown(rule, now))
            .map(|(pos, rule)| (pos, rule.clone()))
    }

    /// Earliest instant when any rule in `0..limit` leaves cooldown.
    fn earliest_cooldown_expiry(&self, limit: usize, now: Instant) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for rule in self.rules.iter().take(limit) {
            if let Some(backoff) = self.backoffs.get(&rule.broker_key()) {
                if !backoff.is_in_cooldown(now) {
                    return Some(now);
                }
                if let Some(until) = backoff.next_retry_at() {
                    earliest = Some(earliest.map_or(until, |e| e.min(until)));
                }
            } else {
                return Some(now);
            }
        }
        earliest
    }

    async fn drop_active(&mut self) {
        if let Some(mut resident) = self.active.take() {
            resident.session.close().await;
        }
    }

    async fn apply_rules_update(
        &mut self,
        new_rules: Vec<SignalingRule>,
        custom_nodes: Vec<CustomNodeSpec>,
    ) {
        self.rules = resolve_side_channel_rules(&new_rules, &custom_nodes);
        if !self.residency_enabled || self.rules.is_empty() {
            self.drop_active().await;
            self.publish_status(ContactListenerPhase::Idle);
            return;
        }

        let now = Instant::now();
        let preferred = self.next_ready_rule(now);
        let keep_current = match (&self.active, &preferred) {
            (Some(active), Some((_, target))) => active.rule.same_endpoint_and_auth(target),
            _ => false,
        };
        if keep_current {
            if let (Some(active), Some((new_pos, new_rule))) = (&mut self.active, preferred) {
                active.priority_pos = new_pos;
                active.rule = new_rule;
            }
            self.publish_status(ContactListenerPhase::Resident);
        } else {
            self.drop_active().await;
            self.publish_status(ContactListenerPhase::Connecting);
        }
    }

    async fn handle_command(&mut self, cmd: ListenerCommand) -> bool {
        match cmd {
            ListenerCommand::Shutdown { ack } => {
                self.drop_active().await;
                self.publish_status(ContactListenerPhase::Stopped);
                let _ = ack.send(());
                false
            }
            ListenerCommand::UpdateRules {
                rules,
                custom_nodes,
                ack,
            } => {
                self.apply_rules_update(rules, custom_nodes).await;
                let _ = ack.send(());
                true
            }
            ListenerCommand::SetResidencyEnabled { enabled, ack } => {
                if !enabled {
                    self.residency_enabled = false;
                    self.drop_active().await;
                    self.publish_status(ContactListenerPhase::Idle);
                } else if !self.residency_enabled {
                    self.residency_enabled = true;
                    if self.rules.is_empty() {
                        self.publish_status(ContactListenerPhase::Idle);
                    } else if self.active.is_none() {
                        self.backoffs.clear();
                        self.publish_status(ContactListenerPhase::Connecting);
                    }
                }
                let _ = ack.send(());
                true
            }
            ListenerCommand::PublishReply { payload, ack } => {
                let res = match &mut self.active {
                    Some(resident) => resident.session.publish(&payload).await,
                    None => Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "no active resident side-channel session",
                    )),
                };
                let _ = ack.send(res);
                true
            }
        }
    }

    /// Try to establish residency on the highest-priority ready broker.
    /// Returns `false` if Shutdown was received during connect.
    async fn establish_residency(&mut self, cmd_rx: &mut mpsc::Receiver<ListenerCommand>) -> bool {
        loop {
            if !self.residency_enabled || self.rules.is_empty() {
                self.publish_status(ContactListenerPhase::Idle);
                return true;
            }
            let now = Instant::now();
            let Some((pos, rule)) = self.next_ready_rule(now) else {
                return true; // All brokers are in cooldown; outer loop sleeps until earliest expiry.
            };
            self.publish_status(if pos > 0 {
                ContactListenerPhase::FailingOver
            } else {
                ContactListenerPhase::Connecting
            });

            enum ConnectStep {
                Command(Option<ListenerCommand>),
                Connected(io::Result<ActiveSession>),
            }

            let step = {
                let connect_fut = ActiveSession::connect(
                    &rule,
                    &self.key,
                    &self.config,
                    self.config.connect_timeout,
                );
                tokio::pin!(connect_fut);
                tokio::select! {
                    biased;
                    maybe_cmd = cmd_rx.recv() => ConnectStep::Command(maybe_cmd),
                    res = &mut connect_fut => ConnectStep::Connected(res),
                }
            };

            let connect_result = match step {
                ConnectStep::Command(None) => {
                    self.drop_active().await;
                    self.publish_status(ContactListenerPhase::Stopped);
                    return false;
                }
                ConnectStep::Command(Some(cmd)) => {
                    if !self.handle_command(cmd).await {
                        return false;
                    }
                    continue;
                }
                ConnectStep::Connected(res) => res,
            };

            match connect_result {
                Ok(session) => {
                    self.record_success(&rule);
                    self.active = Some(ActiveResident {
                        rule,
                        priority_pos: pos,
                        session,
                    });
                    self.publish_status(ContactListenerPhase::Resident);
                    return true;
                }
                Err(err) => {
                    self.record_failure(&rule, &err);
                    if self.rules.len() > 1 {
                        self.failovers = self.failovers.saturating_add(1);
                    }
                    // Immediately try next enabled rule in priority order without sleeping!
                }
            }
        }
    }

    /// Probe higher-priority rules (`0..active.priority_pos`) whose cooldown expired.
    /// If one succeeds, cleanly closes the lower-priority session and fails back!
    async fn attempt_failback(&mut self, cmd_rx: &mut mpsc::Receiver<ListenerCommand>) -> bool {
        let Some(current_pos) = self.active.as_ref().map(|a| a.priority_pos) else {
            return true;
        };
        if current_pos == 0 {
            return true;
        }
        let now = Instant::now();
        let candidates: Vec<(usize, ResolvedSideChannelRule)> = self
            .rules
            .iter()
            .take(current_pos)
            .enumerate()
            .filter(|(_, rule)| !self.is_in_cooldown(rule, now))
            .map(|(idx, rule)| (idx, rule.clone()))
            .collect();

        for (pos, rule) in candidates {
            enum ProbeStep {
                Command(Option<ListenerCommand>),
                Probed(io::Result<ActiveSession>),
            }

            let step = {
                let probe_fut = ActiveSession::connect(
                    &rule,
                    &self.key,
                    &self.config,
                    self.config.probe_timeout,
                );
                tokio::pin!(probe_fut);
                tokio::select! {
                    biased;
                    maybe_cmd = cmd_rx.recv() => ProbeStep::Command(maybe_cmd),
                    res = &mut probe_fut => ProbeStep::Probed(res),
                }
            };

            let probe_res = match step {
                ProbeStep::Command(None) => {
                    self.drop_active().await;
                    self.publish_status(ContactListenerPhase::Stopped);
                    return false;
                }
                ProbeStep::Command(Some(cmd)) => {
                    return self.handle_command(cmd).await;
                }
                ProbeStep::Probed(res) => res,
            };

            match probe_res {
                Ok(new_session) => {
                    self.record_success(&rule);
                    self.drop_active().await;
                    self.active = Some(ActiveResident {
                        rule,
                        priority_pos: pos,
                        session: new_session,
                    });
                    self.failbacks = self.failbacks.saturating_add(1);
                    self.publish_status(ContactListenerPhase::Resident);
                    return true;
                }
                Err(err) => {
                    self.record_failure(&rule, &err);
                    self.publish_status(ContactListenerPhase::Resident);
                }
            }
        }
        true
    }

    async fn run(mut self, mut cmd_rx: mpsc::Receiver<ListenerCommand>) {
        loop {
            if !self.residency_enabled || self.rules.is_empty() {
                self.drop_active().await;
                self.publish_status(ContactListenerPhase::Idle);
                let Some(cmd) = cmd_rx.recv().await else {
                    self.publish_status(ContactListenerPhase::Stopped);
                    return;
                };
                if !self.handle_command(cmd).await {
                    return;
                }
                continue;
            }

            if self.active.is_none() {
                if !self.establish_residency(&mut cmd_rx).await {
                    return;
                }
                if self.active.is_none() {
                    // All rules are currently in circuit-breaker cooldown; wait for earliest expiry or command.
                    self.publish_status(ContactListenerPhase::CoolingDown);
                    let now = Instant::now();
                    let wake_at = self
                        .earliest_cooldown_expiry(self.rules.len(), now)
                        .unwrap_or(now + Duration::from_secs(1));
                    let delay = wake_at.saturating_duration_since(now);
                    tokio::select! {
                        biased;
                        maybe_cmd = cmd_rx.recv() => {
                            let Some(cmd) = maybe_cmd else {
                                self.publish_status(ContactListenerPhase::Stopped);
                                return;
                            };
                            if !self.handle_command(cmd).await {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
            }

            // Steady state: at most 1 active resident session.
            let current_pos = self.active.as_ref().map(|a| a.priority_pos).unwrap_or(0);
            let failback_delay = if current_pos > 0 {
                let now = Instant::now();
                self.earliest_cooldown_expiry(current_pos, now)
                    .map(|at| at.saturating_duration_since(now))
            } else {
                None
            };

            enum ResidentEvent {
                Command(Option<ListenerCommand>),
                Incoming(io::Result<IncomingSideChannelContact>),
                FailbackDue,
            }

            let Some(resident) = self.active.as_mut() else {
                continue;
            };
            let event = {
                let rule_snapshot = resident.rule.clone();
                if let Some(delay) = failback_delay {
                    tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => ResidentEvent::Command(cmd),
                        _ = tokio::time::sleep(delay) => ResidentEvent::FailbackDue,
                        res = resident.session.recv_next(&rule_snapshot) => ResidentEvent::Incoming(res),
                    }
                } else {
                    tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => ResidentEvent::Command(cmd),
                        res = resident.session.recv_next(&rule_snapshot) => ResidentEvent::Incoming(res),
                    }
                }
            };

            match event {
                ResidentEvent::Command(None) => {
                    self.drop_active().await;
                    self.publish_status(ContactListenerPhase::Stopped);
                    return;
                }
                ResidentEvent::Command(Some(cmd)) => {
                    if !self.handle_command(cmd).await {
                        return;
                    }
                }
                ResidentEvent::FailbackDue => {
                    if !self.attempt_failback(&mut cmd_rx).await {
                        return;
                    }
                }
                ResidentEvent::Incoming(Ok(contact)) => {
                    self.received_contacts = self.received_contacts.saturating_add(1);
                    let _ = self.incoming_tx.try_send(contact);
                    self.publish_status(ContactListenerPhase::Resident);
                }
                ResidentEvent::Incoming(Err(err)) => {
                    if let Some(mut failed) = self.active.take() {
                        failed.session.close().await;
                        self.record_failure(&failed.rule, &err);
                        self.failovers = self.failovers.saturating_add(1);
                        self.publish_status(ContactListenerPhase::FailingOver);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Initiator staggered dial helper with local circuit-breaker cooldown
// ---------------------------------------------------------------------------

/// Shared thread-safe circuit-breaker table for initiator side-channel dials.
#[derive(Clone, Debug)]
pub struct SideChannelCircuitBreaker {
    schedule: Vec<Duration>,
    brokers: Arc<Mutex<HashMap<BrokerKey, DiscoveryBackoff>>>,
}

impl Default for SideChannelCircuitBreaker {
    fn default() -> Self {
        Self::new()
    }
}

impl SideChannelCircuitBreaker {
    pub fn new() -> Self {
        Self::with_schedule(DiscoveryBackoff::default_schedule())
    }

    pub fn with_schedule(schedule: Vec<Duration>) -> Self {
        Self {
            schedule,
            brokers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn record_failure(&self, kind: SideChannelKind, url: &str) -> Duration {
        let key = BrokerKey {
            kind,
            canonical_url: canonicalize_url(url),
        };
        let mut guard = self.brokers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(key)
            .or_insert_with(|| DiscoveryBackoff::with_schedule(self.schedule.clone()))
            .record_failure(Instant::now())
    }

    pub fn record_success(&self, kind: SideChannelKind, url: &str) {
        let key = BrokerKey {
            kind,
            canonical_url: canonicalize_url(url),
        };
        if let Some(entry) = self
            .brokers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
        {
            entry.record_success();
        }
    }

    pub fn is_in_cooldown(&self, kind: SideChannelKind, url: &str) -> bool {
        let key = BrokerKey {
            kind,
            canonical_url: canonicalize_url(url),
        };
        self.brokers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .is_some_and(|b| b.is_in_cooldown(Instant::now()))
    }
}

/// Configuration for initiator side-channel contact dials.
#[derive(Clone)]
pub struct SideChannelDialConfig {
    pub keep_alive: Duration,
    pub connect_timeout: Duration,
    pub irc_profile: IrcProfile,
    pub tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl Default for SideChannelDialConfig {
    fn default() -> Self {
        Self {
            keep_alive: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(5),
            irc_profile: IrcProfile::default(),
            tls_config: None,
        }
    }
}

/// Result of a successful ordered side-channel contact transmission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SideChannelSendOutcome {
    pub kind: SideChannelKind,
    pub url: String,
    pub rule_index: usize,
    pub attempts: usize,
}

fn select_dial_candidates(
    resolved: &[ResolvedSideChannelRule],
    breaker: &SideChannelCircuitBreaker,
) -> Vec<ResolvedSideChannelRule> {
    let ready: Vec<_> = resolved
        .iter()
        .filter(|rule| !breaker.is_in_cooldown(rule.kind, &rule.url))
        .cloned()
        .collect();
    if !ready.is_empty() {
        ready
    } else {
        // When every enabled side-channel broker is in cooldown, fall back to
        // trying all enabled rules in priority order rather than deadlocking.
        resolved.to_vec()
    }
}

/// Initiator staggered dial helper: sends an encrypted [`ContactPayload`] over
/// enabled `Mqtt` / `Irc` rules in exact user priority order, skipping brokers
/// currently in local circuit-breaker cooldown unless all are in cooldown.
pub async fn send_ordered_side_channel_contact(
    rules: &[SignalingRule],
    custom_nodes: &[CustomNodeSpec],
    key: &SideChannelKey,
    target_node: Option<NodeId>,
    payload: &ContactPayload,
    breaker: &SideChannelCircuitBreaker,
    config: &SideChannelDialConfig,
) -> io::Result<SideChannelSendOutcome> {
    let resolved = resolve_side_channel_rules(rules, custom_nodes);
    if resolved.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no enabled MQTT or IRC side-channel signaling rules",
        ));
    }
    let candidates = select_dial_candidates(&resolved, breaker);
    let mut last_err = None;
    for (idx, rule) in candidates.iter().enumerate() {
        let attempt = match rule.kind {
            SideChannelKind::Mqtt => {
                let broker_cfg = MqttBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    keep_alive: config.keep_alive,
                    connect_timeout: config.connect_timeout,
                    tls_config: config.tls_config.clone(),
                };
                publish_mqtt_contact(&broker_cfg, key, target_node, payload).await
            }
            SideChannelKind::Irc => {
                let broker_cfg = IrcBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    profile: config.irc_profile.clone(),
                    keep_alive: config.keep_alive,
                    connect_timeout: config.connect_timeout,
                    tls_config: config.tls_config.clone(),
                };
                publish_irc_contact(&broker_cfg, key, payload).await
            }
        };
        match attempt {
            Ok(()) => {
                breaker.record_success(rule.kind, &rule.url);
                return Ok(SideChannelSendOutcome {
                    kind: rule.kind,
                    url: rule.url.clone(),
                    rule_index: rule.index,
                    attempts: idx + 1,
                });
            }
            Err(err) => {
                breaker.record_failure(rule.kind, &rule.url);
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "all side-channel signaling attempts failed",
        )
    }))
}

/// Initiator staggered dial helper that publishes an encrypted query and awaits
/// a matching encrypted reply, following exact rule priority and circuit-breaker cooldowns.
pub async fn dial_ordered_side_channel_reply(
    rules: &[SignalingRule],
    custom_nodes: &[CustomNodeSpec],
    key: &SideChannelKey,
    target_node: Option<NodeId>,
    query: &ContactPayload,
    reply_timeout: Duration,
    breaker: &SideChannelCircuitBreaker,
    config: &SideChannelDialConfig,
) -> io::Result<(ContactPayload, SideChannelSendOutcome)> {
    let resolved = resolve_side_channel_rules(rules, custom_nodes);
    if resolved.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no enabled MQTT or IRC side-channel signaling rules",
        ));
    }
    let candidates = select_dial_candidates(&resolved, breaker);
    let mut last_err = None;
    for (idx, rule) in candidates.iter().enumerate() {
        let attempt = match rule.kind {
            SideChannelKind::Mqtt => {
                let broker_cfg = MqttBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    keep_alive: config.keep_alive,
                    connect_timeout: config.connect_timeout,
                    tls_config: config.tls_config.clone(),
                };
                publish_and_await_mqtt_reply(&broker_cfg, key, target_node, query, reply_timeout)
                    .await
            }
            SideChannelKind::Irc => {
                let broker_cfg = IrcBrokerConfig {
                    url: rule.url.clone(),
                    auth_token: rule.auth_token.clone(),
                    profile: config.irc_profile.clone(),
                    keep_alive: config.keep_alive,
                    connect_timeout: config.connect_timeout,
                    tls_config: config.tls_config.clone(),
                };
                publish_and_await_irc_reply(&broker_cfg, key, query, reply_timeout).await
            }
        };
        match attempt {
            Ok(reply) => {
                breaker.record_success(rule.kind, &rule.url);
                return Ok((
                    reply,
                    SideChannelSendOutcome {
                        kind: rule.kind,
                        url: rule.url.clone(),
                        rule_index: rule.index,
                        attempts: idx + 1,
                    },
                ));
            }
            Err(err) => {
                breaker.record_failure(rule.kind, &rule.url);
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "all side-channel contact reply dials failed",
        )
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn resolve_rules_preserves_order_and_custom_auth_tokens() {
        let custom = vec![CustomNodeSpec {
            id: "corp-mqtt".into(),
            url: "mqtts://broker.example.test:8883/".into(),
            label: Some("Corp MQTT".into()),
            auth_token: Some(LocalApiSecret::from("tok-123".to_owned())),
            capabilities: BTreeSet::from([CustomNodeCapability::Signaling]),
        }];
        let rules = vec![
            SignalingRule {
                kind: SignalingTransportKind::IrohRelay,
                url: Some("https://relay.n0.iroh.link".into()),
                enabled: true,
            },
            SignalingRule {
                kind: SignalingTransportKind::Irc,
                url: Some("ircs://irc.disabled.test:6697".into()),
                enabled: false,
            },
            SignalingRule {
                kind: SignalingTransportKind::Mqtt,
                url: Some("mqtts://broker.example.test:8883".into()),
                enabled: true,
            },
            SignalingRule {
                kind: SignalingTransportKind::Irc,
                url: Some("ircs://irc.ergo.chat:6697".into()),
                enabled: true,
            },
        ];

        let resolved = resolve_side_channel_rules(&rules, &custom);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].kind, SideChannelKind::Mqtt);
        assert_eq!(resolved[0].index, 2);
        assert_eq!(
            resolved[0].auth_token.as_ref().map(|t| t.as_str()),
            Some("tok-123")
        );
        assert_eq!(resolved[1].kind, SideChannelKind::Irc);
        assert_eq!(resolved[1].index, 3);
        assert!(resolved[1].auth_token.is_none());
    }

    #[tokio::test]
    async fn idle_residency_makes_zero_tcp_connections_until_enabled_and_cleanly_closes_on_disable() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let saw_quit_or_eof = Arc::new(AtomicBool::new(false));

        let accepted_srv = Arc::clone(&accepted);
        let saw_quit_srv = Arc::clone(&saw_quit_or_eof);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted_srv.fetch_add(1, Ordering::SeqCst);
                let saw_quit = Arc::clone(&saw_quit_srv);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    let mut nick = String::from("mio");
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(rest) = line.strip_prefix("NICK ") {
                            nick = rest.trim().to_owned();
                            let _ = writer
                                .write_all(format!(":mock 001 {nick} :Welcome\r\n").as_bytes())
                                .await;
                        } else if let Some(rest) = line.strip_prefix("JOIN ") {
                            let chan = rest.trim();
                            let _ = writer
                                .write_all(
                                    format!(
                                        ":{nick}!u@h JOIN :{chan}\r\n:mock 366 {nick} {chan} :End of /NAMES list.\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                        } else if line.starts_with("QUIT") {
                            saw_quit.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    saw_quit.store(true, Ordering::SeqCst);
                });
            }
        });

        let rules = vec![SignalingRule {
            kind: SignalingTransportKind::Irc,
            url: Some(format!("irc://{addr}")),
            enabled: true,
        }];
        let key = SideChannelKey::derive(&[0x5a; 32], &[0x7b; 32], 1);
        let mut cfg = ContactListenerConfig::default();
        cfg.residency_enabled = false;
        cfg.connect_timeout = Duration::from_secs(2);
        cfg.probe_timeout = Duration::from_secs(2);
        cfg.backoff_schedule = vec![Duration::from_millis(100)];

        let handle = OrderedContactListener::spawn(rules, Vec::new(), key, cfg);
        let mut status_rx = handle.subscribe_status();

        // While residency is disabled, listener remains Idle with zero TCP dials.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(handle.status().phase, ContactListenerPhase::Idle);
        assert!(handle.status().active_rule.is_none());
        assert_eq!(accepted.load(Ordering::SeqCst), 0);

        // Promote to active residency -> connects to mock IRC server cleanly.
        handle.set_residency_enabled(true).await.unwrap();
        let became_resident = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if status_rx.borrow().phase == ContactListenerPhase::Resident {
                    break;
                }
                if status_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(became_resident.is_ok(), "listener should reach Resident");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        assert!(handle.status().active_rule.is_some());

        // Demote back to Idle -> sends QUIT + clean TCP shutdown and makes zero new dials.
        handle.set_residency_enabled(false).await.unwrap();
        assert_eq!(handle.status().phase, ContactListenerPhase::Idle);
        assert!(handle.status().active_rule.is_none());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(saw_quit_or_eof.load(Ordering::SeqCst));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        handle.shutdown().await;
        assert_eq!(handle.status().phase, ContactListenerPhase::Stopped);
        server_task.abort();
    }
}
