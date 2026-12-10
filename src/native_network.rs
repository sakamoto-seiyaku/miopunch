//! Durable native node entry for creating and reopening one private network.
//!
//! A creator saves its device key, trusted genesis credential, public network
//! anchor and admission secret. A joining device saves its own key and trusted
//! invitation, then independently persists verified membership and the current
//! secret. Ordinary joined devices never acquire the genesis private key.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use iroh::endpoint::{Builder, RestrictedEndpoint, presets};
use iroh::{Endpoint, SecretKey};
use p2panda_auth::group::{GroupAction, GroupMember};
use p2panda_auth::{Access, GroupsExtensionArgs};
use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};
use thiserror::Error;

use crate::admission_gate::AdmissionGate;
use crate::admission_proof::{AdmissionScope, AdmissionSecret};
use crate::device_name::{DeviceAlias, DeviceNames, DeviceNaming};
pub use crate::endpoint_crypto::{prefer_product_cipher, tls256_provider};
use crate::genesis_recovery::GenesisCredential;
use crate::management_auth::{ManagementExtension, NetworkAnchor};
use crate::management_recovery::RecoveryBinding;
use crate::management_store::{ManagementRecord, ManagementStore, StoreError};
use crate::manual_admission::{JoinBinding, ManualInvitation};
use crate::nat_connection::{ControlUdpTraversal, NatConnector, RoundState, UdpPolicy, UdpUpgrade};
use crate::native_files::{publish_file, replace_file, sync_directory};

#[cfg(not(target_arch = "wasm32"))]
mod member_fusion;
#[cfg(not(target_arch = "wasm32"))]
pub use member_fusion::{FUSED_MEMBER_ALPN, member_fusion_attempt_id};

const NODE_KEY: &str = "node.key";
const GENESIS_CREDENTIAL: &str = "genesis.credential";
const ANCHOR: &str = "network.anchor";
const ADMISSION_SECRET: &str = "admission.secret";

#[derive(Clone, Copy)]
pub(crate) enum CredentialFile {
    NodeKey,
    GenesisCredential,
    AdmissionSecret,
}

impl CredentialFile {
    fn name(self) -> &'static str {
        match self {
            Self::NodeKey => NODE_KEY,
            Self::GenesisCredential => GENESIS_CREDENTIAL,
            Self::AdmissionSecret => ADMISSION_SECRET,
        }
    }

    #[cfg(windows)]
    fn purpose(self) -> crate::windows_service::config::machine_dpapi::KeyPurpose {
        use crate::windows_service::config::machine_dpapi::KeyPurpose;
        match self {
            Self::NodeKey => KeyPurpose::NodeKey,
            Self::GenesisCredential => KeyPurpose::GenesisCredential,
            Self::AdmissionSecret => KeyPurpose::AdmissionSecret,
        }
    }

    pub(crate) fn read<const N: usize>(
        self,
        directory: &Path,
    ) -> Result<zeroize::Zeroizing<[u8; N]>, NodeError> {
        let path = directory.join(self.name());
        #[cfg(windows)]
        if crate::windows_service::config::is_protected_machine_path(&path)? {
            return Ok(crate::windows_service::config::machine_dpapi::read_file(
                &path,
                self.purpose(),
            )?);
        }
        let stored = zeroize::Zeroizing::new(fs::read(path)?);
        if stored.len() != N {
            return Err(NodeError::InvalidData);
        }
        let mut bytes = zeroize::Zeroizing::new([0; N]);
        bytes.copy_from_slice(&stored);
        Ok(bytes)
    }

    pub(crate) fn write(
        self,
        directory: &Path,
        bytes: &[u8],
        replace: bool,
    ) -> Result<(), NodeError> {
        let path = directory.join(self.name());
        #[cfg(windows)]
        if crate::windows_service::config::is_protected_machine_path(&path)? {
            return Ok(crate::windows_service::config::machine_dpapi::write_file(
                &path,
                self.purpose(),
                bytes,
                replace,
            )?);
        }
        if replace {
            crate::native_files::write_private_atomic(&path, bytes)?;
        } else {
            write_private(&path, bytes)?;
        }
        Ok(())
    }
}
const MANAGEMENT_DB: &str = "management.sqlite";
const JOIN_BINDING: &str = "join.invitation";
const ADMISSION_MATERIAL: &str = "admission.material";
const RECOVERY_BINDING: &str = "recovery.binding";
const RESOURCE_CONFIGURATION: &str = "resources.json";
const MAINTENANCE_CONTACTS: &str = "maintenance.contacts.json";
pub(crate) const DEVICE_NAMES: &str = "device-names.json";

/// Select shared member streams and the first-contact adapter for caller-owned ALPNs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberProtocols {
    Raw,
    Shared,
    SharedWithRawRoutes,
}

fn network_protocols(rtc_installed: bool) -> Vec<Vec<u8>> {
    let mut alpns = vec![
        crate::connection_coordinator::MEMBER_ALPN.to_vec(),
        crate::connection_coordinator::REPLICA_ALPN.to_vec(),
        crate::admission_gate::PRECODE_REQUEST_ALPN.to_vec(),
        crate::admission_gate::ADMISSION_REQUEST_ALPN.to_vec(),
        crate::connection_recovery::CONNECTION_RECOVERY_ALPN.to_vec(),
        crate::network_recovery::RECOVERY_REPLICA_ALPN.to_vec(),
        crate::management_recovery::MANAGEMENT_RECOVERY_ALPN.to_vec(),
        crate::admission_rotation::ADMISSION_ROTATION_ALPN.to_vec(),
        crate::admission_rotation::ROTATION_DELIVERY_ALPN.to_vec(),
    ];
    if rtc_installed {
        alpns.push(crate::connection_coordinator::ACTIVE_IMPROVEMENT_ALPN.to_vec());
    }
    alpns
}

fn restricted_native_builder(
    builder: Builder,
    gate: AdmissionGate,
    coordinator: crate::connection_coordinator::CoordinatorHook,
    tcp: Option<crate::tcp_punch::TcpPunch>,
) -> iroh::endpoint::RestrictedBuilder {
    let gate = gate.with_message_bootstrap();
    builder
        .hooks(crate::connection_coordinator::AdmissionBeforeConnect(
            gate.clone(),
        ))
        .restricted_application(crate::connection_coordinator::NativeAdmission::new(
            gate,
            coordinator,
            tcp,
        ))
}

enum Initialization {
    Create,
    Join(ManualInvitation),
    Migration(ManualInvitation, SigningKey),
    Pairing(
        crate::client_invitation::ClientInvitation,
        SigningKey,
        crate::resources::ResourceConfig,
    ),
    Recover(SigningKey, NetworkAnchor, iroh_base::EndpointId),
}

struct SavedAnchor([u8; 64]);

impl SavedAnchor {
    fn encode(anchor: NetworkAnchor) -> Self {
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(anchor.root.as_bytes());
        bytes[32..].copy_from_slice(anchor.genesis.as_bytes());
        Self(bytes)
    }

    fn decode(self) -> Result<NetworkAnchor, NodeError> {
        Ok(NetworkAnchor {
            root: VerifyingKey::from_bytes(self.0[..32].try_into().unwrap())
                .map_err(|_| NodeError::InvalidData)?,
            genesis: Hash::from_bytes(self.0[32..].try_into().unwrap()),
        })
    }
}

struct SavedGenesisCredential([u8; 64]);

impl SavedGenesisCredential {
    fn encode(root: &SigningKey, genesis: Hash) -> Self {
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(root.as_bytes());
        bytes[32..].copy_from_slice(genesis.as_bytes());
        Self(bytes)
    }

    fn decode(self) -> GenesisCredential {
        GenesisCredential::from_saved(
            self.0[..32].try_into().unwrap(),
            Hash::from_bytes(self.0[32..].try_into().unwrap()),
        )
    }
}

#[derive(Debug, Error)]
pub enum NodeError {
    #[error(
        "this node is paused or retired for device replacement; use its explicit replacement operation"
    )]
    ReplacementPaused,
    #[error("this directory is owned by NetworkMigration; reopen its lifecycle entry")]
    MigrationManaged,
    #[error("node data directory already exists")]
    AlreadyExists,
    #[error("node data is incomplete or invalid")]
    InvalidData,
    #[error("genesis credential does not match the pinned network anchor")]
    InvalidCredential,
    #[error("signed management record has not been applied")]
    NotApplied,
    #[error("atomic network directory publication is unavailable on this Unix target")]
    UnsupportedAtomicPublication,
    #[error("node file operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("management state failed: {0}")]
    Store(#[from] StoreError),
    #[error("endpoint failed: {0}")]
    Endpoint(#[from] iroh::endpoint::BindError),
}

/// Public, secret-free view obtained only after replaying the signed history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeStatus {
    pub node_id: VerifyingKey,
    pub anchor: NetworkAnchor,
    pub members: Vec<(VerifyingKey, Access)>,
    pub applied_count: i64,
}

/// One verified local network. No secret-bearing type implements `Debug` here.
pub struct NativeNetwork {
    pub(crate) node_key: SigningKey,
    pub(crate) anchor: NetworkAnchor,
    pub(crate) store: ManagementStore,
    pub(crate) gate: AdmissionGate,
    pub(crate) scope: AdmissionScope,
    pub(crate) secret: Option<AdmissionSecret>,
    pub(crate) join: Option<JoinBinding>,
    pub(crate) rejoin_pending: bool,
    pub(crate) recovery: Option<RecoveryBinding>,
    pub(crate) management_instance: [u8; 16],
    pub(crate) directory: PathBuf,
    pub(crate) device_naming: DeviceNaming,
    pub(crate) replacement_ready: bool,
    pub(crate) external_file_backend:
        Option<Arc<dyn crate::native_file_transfer::ExternalFileTransferBackend>>,
    udp: Arc<NatConnector>,
    control_udp_rounds: Arc<OnceLock<RoundState>>,
    #[cfg(feature = "miopunch-test-hooks")]
    suppress_member_direct_announcements: bool,
}

impl NativeNetwork {
    pub(crate) async fn join_from_pairing(
        path: impl AsRef<Path>,
        invitation: &crate::client_invitation::ClientInvitation,
        key: &SigningKey,
        config: &crate::resources::ResourceConfig,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, NodeError> {
        Self::initialize(
            path.as_ref(),
            Initialization::Pairing(invitation.clone(), key.clone(), config.clone()),
            alias,
        )
        .await
    }
    /// Create a fresh network and device in a new directory. Publishing the
    /// prepared directory is the final step, so readers never see half a Create.
    pub async fn create(path: impl AsRef<Path>) -> Result<Self, NodeError> {
        Self::create_named(path, None).await
    }

    pub(crate) async fn create_named(
        path: impl AsRef<Path>,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, NodeError> {
        Self::initialize(path.as_ref(), Initialization::Create, alias).await
    }

    /// Initialize an independently identified applicant. The trusted invitation
    /// pins its network and contact, but grants no membership or shared secret.
    pub async fn join(
        path: impl AsRef<Path>,
        invitation: ManualInvitation,
    ) -> Result<Self, NodeError> {
        Self::join_named(path, invitation, None).await
    }

    pub(crate) async fn join_named(
        path: impl AsRef<Path>,
        invitation: ManualInvitation,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, NodeError> {
        Self::initialize(path.as_ref(), Initialization::Join(invitation), alias).await
    }

    /// Prepare a new independent device using the trusted original root-key
    /// and canonical Create backup. This stores no history or admission secret
    /// and grants no access. `restore_management` proves root authority to the
    /// chosen contact over the restricted TLS session; no approval is needed.
    pub async fn recover(
        path: impl AsRef<Path>,
        credential: &GenesisCredential,
        contact: iroh_base::EndpointId,
    ) -> Result<Self, NodeError> {
        Self::initialize(
            path.as_ref(),
            Initialization::Recover(credential.root.clone(), credential.anchor(), contact),
            None,
        )
        .await
    }

    async fn initialize(
        path: &Path,
        initialization: Initialization,
        alias: Option<&DeviceAlias>,
    ) -> Result<Self, NodeError> {
        ensure_absent(path)?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let alias = alias.cloned();
        let staging = StagedDirectory::prepare(parent, "create", move |staging| async move {
            Self::prepare_initialization(&staging, initialization, alias.as_ref()).await
        })
        .await?;
        staging.publish(path, parent)?;
        Self::open_migration_context(path).await
    }

    async fn prepare_initialization(
        staging: &Path,
        initialization: Initialization,
        alias: Option<&DeviceAlias>,
    ) -> Result<(), NodeError> {
        match initialization {
            Initialization::Create => Self::prepare(staging).await?,
            Initialization::Join(invitation) => {
                Self::prepare_join(staging, invitation, &SigningKey::generate()).await?;
            }
            Initialization::Migration(invitation, key) => {
                Self::prepare_join(staging, invitation, &key).await?;
                write_private(&staging.join("migration.managed"), b"1")?;
                sync_directory(staging)?;
            }
            Initialization::Pairing(invitation, key, config) => {
                let material = ManualInvitation::decode(&invitation.material_bytes()?)
                    .map_err(|_| NodeError::InvalidData)?;
                Self::prepare_join(staging, material, &key).await?;
                write_private(
                    &staging.join(RESOURCE_CONFIGURATION),
                    &serde_json::to_vec(&config).map_err(std::io::Error::other)?,
                )?;
                write_private(&staging.join("client.invitation"), &invitation.encode()?)?;
                sync_directory(staging)?;
            }
            Initialization::Recover(root, anchor, contact) => {
                Self::prepare_recovery(staging, &root, anchor, contact).await?;
            }
        }
        if let Some(alias) = alias {
            let key = SigningKey::from_bytes(&*CredentialFile::NodeKey.read(staging)?);
            let mut naming = DeviceNaming::default();
            naming.set_alias(&key, alias)?;
            write_private(
                &staging.join(DEVICE_NAMES),
                &naming
                    .to_native_storage(key.verifying_key())
                    .map_err(std::io::Error::other)?,
            )?;
            sync_directory(staging)?;
        }
        Ok(())
    }

    async fn prepare_recovery(
        path: &Path,
        root: &SigningKey,
        anchor: NetworkAnchor,
        contact: iroh_base::EndpointId,
    ) -> Result<(), NodeError> {
        let key = SigningKey::generate();
        let binding = RecoveryBinding {
            contact,
            attempt: rand::random(),
        };
        CredentialFile::NodeKey.write(path, key.as_bytes(), false)?;
        write_private(&path.join(ANCHOR), &SavedAnchor::encode(anchor).0)?;
        CredentialFile::GenesisCredential.write(
            path,
            &SavedGenesisCredential::encode(root, anchor.genesis).0,
            false,
        )?;
        write_private(&path.join(RECOVERY_BINDING), &binding.encode())?;
        let store = open_new_staging_store(path, anchor).await?;
        store.close().await;
        sync_directory(path)?;
        Ok(())
    }

    async fn prepare_join(
        path: &Path,
        invitation: ManualInvitation,
        key: &SigningKey,
    ) -> Result<(), NodeError> {
        let binding = JoinBinding {
            invitation,
            request_id: rand::random(),
        };
        CredentialFile::NodeKey.write(path, key.as_bytes(), false)?;
        write_private(
            &path.join(ANCHOR),
            &SavedAnchor::encode(invitation.anchor).0,
        )?;
        write_private(&path.join(JOIN_BINDING), &binding.encode())?;
        let store = open_new_staging_store(path, invitation.anchor).await?;
        store.close().await;
        sync_directory(path)?;
        Ok(())
    }

    async fn prepare(path: &Path) -> Result<(), NodeError> {
        let node_key = SigningKey::generate();
        let root = SigningKey::generate();
        let admission_secret = AdmissionSecret::generate();
        let header = Header::<ManagementExtension>::builder()
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: rand::random(),
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        action: GroupAction::Create {
                            initial_members: vec![
                                (
                                    GroupMember::Individual(root.verifying_key()),
                                    Access::manage(),
                                ),
                                (
                                    GroupMember::Individual(node_key.verifying_key()),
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
            genesis: Hash::digest(&header),
        };
        CredentialFile::NodeKey.write(path, node_key.as_bytes(), false)?;
        CredentialFile::GenesisCredential.write(
            path,
            &SavedGenesisCredential::encode(&root, anchor.genesis).0,
            false,
        )?;
        write_private(&path.join(ANCHOR), &SavedAnchor::encode(anchor).0)?;
        CredentialFile::AdmissionSecret.write(path, admission_secret.saved_bytes(), false)?;
        let mut store = open_new_staging_store(path, anchor).await?;
        let result = async {
            let create = ManagementRecord::new(header, None);
            store.ingest(&create).await?;
            if store.apply_ready().await? != 1
                || store.nodes() != vec![(node_key.verifying_key(), Access::manage())]
            {
                return Err(NodeError::InvalidData);
            }
            store
                .set_current_admission(
                    &AdmissionScope::new(*anchor.root.as_bytes(), 0),
                    &admission_secret,
                )
                .await?;
            Ok(())
        }
        .await;
        store.close().await;
        result?;
        sync_directory(path)?;
        Ok(())
    }

    /// Replay a created network or an applicant's durable progress. Creators
    /// pin the Create with their private recovery credential; applicants use
    /// their trusted invitation and do not become successful members early.
    /// Capture a coherent, trusted local backup after stopping this node.
    /// Callers must close their bound endpoints and avoid concurrently opening
    /// the same data directory. This consumes the node and closes SQLite before
    /// copying its checkpointed main database and private durable materials.
    pub async fn create_backup(self, target: impl AsRef<Path>) -> Result<(), NodeError> {
        let source = self.directory.clone();
        self.store.checkpoint_backup().await?;
        self.close().await;
        copy_node_backup(&source, target.as_ref(), false).await
    }

    /// Restore into a new directory, never over a running node. The trusted
    /// backup may predate consumption, so every restored code is stopped before
    /// atomic publication. This explicit recovery event supplies the boundary;
    /// no flag inside a rolled-back database proves counter continuity. Fresh
    /// codes can be issued normally. Undisclosed whole-disk rollback detection
    /// is intentionally not claimed.
    pub async fn restore_backup(
        backup: impl AsRef<Path>,
        target: impl AsRef<Path>,
    ) -> Result<Self, NodeError> {
        if fs::read(backup.as_ref().join("backup.version"))? != b"miopunch node backup 1\n" {
            return Err(NodeError::InvalidData);
        }
        copy_node_backup(backup.as_ref(), target.as_ref(), true).await?;
        Self::open(target).await
    }

    pub async fn open(path: impl AsRef<Path>) -> Result<Self, NodeError> {
        let path = path.as_ref();
        Self::check_replacement_open(path)?;
        if path.join("migration.invitation").exists() || path.join("migration.managed").exists() {
            return Err(NodeError::MigrationManaged);
        }
        let mut node = Self::open_migration_context(path).await?;
        // The lower-level public opener has the same inherited-counter stop
        // as the client host; opening a known backup is itself an activation.
        match crate::native_node_replacement::prepare_for_open(&node).await {
            Ok(ready) => node.replacement_ready = ready,
            Err(_) => {
                node.close().await;
                return Err(NodeError::InvalidData);
            }
        }
        Ok(node)
    }

    /// Whether this opened copy has satisfied replacement qualification and may
    /// participate in member business protocols. Restored backup copies remain
    /// `false` until current-member verification completes.
    pub fn replacement_ready(&self) -> bool {
        self.replacement_ready
    }

    pub(crate) fn check_replacement_open(path: &Path) -> Result<(), NodeError> {
        if path.join("replacement.source").exists() || path.join("replacement.retired").exists() {
            return Err(NodeError::ReplacementPaused);
        }
        Ok(())
    }

    pub(crate) async fn join_migration(
        path: &Path,
        invitation: ManualInvitation,
        key: &SigningKey,
    ) -> Result<Self, NodeError> {
        Self::initialize(
            path,
            Initialization::Migration(invitation, key.clone()),
            None,
        )
        .await
    }

    pub(crate) async fn open_migration_context(path: &Path) -> Result<Self, NodeError> {
        let node_key = SigningKey::from_bytes(&*CredentialFile::NodeKey.read(path)?);
        let anchor = SavedAnchor(read_array::<64>(&path.join(ANCHOR))?).decode()?;
        let join = if path.join(JOIN_BINDING).exists() {
            let binding = JoinBinding::decode(&read_array::<112>(&path.join(JOIN_BINDING))?)
                .map_err(|_| NodeError::InvalidData)?;
            if binding.invitation.anchor != anchor {
                return Err(NodeError::InvalidData);
            }
            Some(binding)
        } else {
            None
        };
        let recovery = if path.join(RECOVERY_BINDING).exists() {
            Some(RecoveryBinding::decode(&read_array::<48>(
                &path.join(RECOVERY_BINDING),
            )?)?)
        } else {
            None
        };
        if path.join(GENESIS_CREDENTIAL).exists() {
            let credential =
                SavedGenesisCredential(*CredentialFile::GenesisCredential.read(path)?).decode();
            if credential.anchor() != anchor {
                return Err(NodeError::InvalidCredential);
            }
        }
        if !path.join(MANAGEMENT_DB).is_file() {
            return Err(NodeError::InvalidData);
        }
        let mut opened_store = Some(ManagementStore::open(path.join(MANAGEMENT_DB), anchor).await?);
        let opened = async {
            let store = opened_store.as_mut().expect("opened management store");
            // Approval's Add/result can have committed before process exit without
            // its materialized view. Recover ready records before exposing the
            // reopened node's authority or making admission decisions.
            store.apply_ready().await?;
            crate::admission_rotation::recover_rotation_material(store, path).await?;
            if join.is_none()
                && recovery.is_none()
                && store.get_record(anchor.genesis).await?.is_none()
            {
                return Err(NodeError::InvalidData);
            }
            let (scope, mut secret) = if path.join(ADMISSION_MATERIAL).exists() {
                // Migrate the original epoch-zero file even if superseded. Do not
                // introduce a new prerequisite for non-service profiles.
                #[cfg(windows)]
                if path.join(ADMISSION_SECRET).exists()
                    && crate::windows_service::config::is_protected_machine_path(
                        &path.join(ADMISSION_SECRET),
                    )?
                {
                    CredentialFile::AdmissionSecret.read::<32>(path)?;
                }
                let bytes = read_array::<40>(&path.join(ADMISSION_MATERIAL))?;
                (
                    AdmissionScope::new(
                        *anchor.root.as_bytes(),
                        u64::from_be_bytes(bytes[..8].try_into().unwrap()),
                    ),
                    Some(AdmissionSecret::from_saved(bytes[8..].try_into().unwrap())),
                )
            } else if path.join(ADMISSION_SECRET).exists() {
                (
                    AdmissionScope::new(*anchor.root.as_bytes(), 0),
                    Some(AdmissionSecret::from_saved(
                        *CredentialFile::AdmissionSecret.read(path)?,
                    )),
                )
            } else if join.is_some() || recovery.is_some() {
                (AdmissionScope::new(*anchor.root.as_bytes(), 0), None)
            } else {
                return Err(NodeError::InvalidData);
            };
            if let Some(material) = &secret {
                if !store
                    .current_admission_matches(&scope, &material.fingerprint(&scope))
                    .await?
                {
                    if join.is_none() && recovery.is_none() {
                        return Err(NodeError::InvalidData);
                    }
                    // A crash between private-file fsync and database commit is
                    // still pending. A retry must pin the credential before use.
                    secret = None;
                }
            }
            let mut rejoin_pending = false;
            if let Some(binding) = join {
                rejoin_pending = store.pending_rejoin_material(binding.request_id).await?;
                if rejoin_pending
                    || store
                        .expected_admission_generation(binding.request_id)
                        .await?
                        .is_some_and(|generation| generation > scope.secret_generation())
                {
                    secret = None;
                }
            }
            let node_id = SecretKey::from_bytes(node_key.as_bytes()).public();
            let gate = AdmissionGate::new(node_id, scope.clone(), secret.clone());
            gate.register_p2panda_defaults(*anchor.root.as_bytes());
            store.attach_authorization_gate(gate.clone());
            let mut udp = NatConnector::new(None, UdpPolicy::default());
            if let Ok(config) =
                crate::resources::ResourceConfig::load(&path.join(RESOURCE_CONFIGURATION))
                && let Ok(configured) = udp.for_endpoint(
                    None,
                    Vec::new(),
                    !config.udp_direct_disabled,
                    &config.maintenance,
                )
            {
                udp = configured;
            }
            let device_naming = match fs::read(path.join(DEVICE_NAMES)) {
                Ok(raw) => DeviceNaming::from_native_storage(&raw, node_key.verifying_key())
                    .map_err(|_| NodeError::InvalidData)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    DeviceNaming::default()
                }
                Err(error) => return Err(error.into()),
            };
            if !device_naming.names.is_valid() {
                return Err(NodeError::InvalidData);
            }
            Ok(Self {
                node_key,
                anchor,
                store: opened_store.take().expect("opened management store"),
                gate,
                scope,
                secret,
                join,
                rejoin_pending,
                recovery,
                management_instance: rand::random(),
                directory: path.to_path_buf(),
                device_naming,
                replacement_ready: true,
                external_file_backend: None,
                udp: Arc::new(udp),
                control_udp_rounds: Arc::default(),
                #[cfg(feature = "miopunch-test-hooks")]
                suppress_member_direct_announcements: false,
            })
        }
        .await;
        let mut node = match opened {
            Ok(node) => node,
            Err(error) => {
                opened_store
                    .expect("store was not transferred to a node")
                    .close()
                    .await;
                return Err(error);
            }
        };
        if let Err(error) = node.finish_open(path).await {
            node.close().await;
            return Err(error);
        }
        Ok(node)
    }

    async fn finish_open(&mut self, path: &Path) -> Result<(), NodeError> {
        self.restore_rotation_gate().await?;
        // Completed recovery and the signed canonical creation history remain
        // usable after local custody deletion. Only incomplete recovery still
        // needs the retained credential to resume its root proof.
        if let Some(binding) = self.recovery {
            if !path.join(GENESIS_CREDENTIAL).exists()
                && !self.has_completed_root_recovery(binding).await?
            {
                return Err(NodeError::InvalidData);
            }
        }
        if self.join.is_some() {
            if let Some(binding) = self.recovery {
                if !self.has_completed_root_recovery(binding).await? {
                    return Err(NodeError::InvalidData);
                }
                // A single fsynced join-binding publication selects the new
                // active lifecycle. Keep the old signed recovery history and
                // binding as inert audit material, without two active flows.
                self.recovery = None;
            }
        }
        Ok(())
    }

    pub fn status(&self) -> NodeStatus {
        let (authorization, applied_count) = self.store.authorization_snapshot();
        let mut members = authorization.nodes();
        members.sort_by_key(|(id, _)| *id.as_bytes());
        NodeStatus {
            node_id: self.node_key.verifying_key(),
            anchor: self.anchor,
            members,
            applied_count,
        }
    }

    pub(crate) fn update_device_names(
        &mut self,
        edit: impl FnOnce(&mut DeviceNames) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let mut naming = self.device_naming.clone();
        edit(&mut naming.names)?;
        self.save_device_naming(naming)
    }

    pub(crate) fn set_device_alias(&mut self, alias: &DeviceAlias) -> std::io::Result<()> {
        let mut naming = self.device_naming.clone();
        naming.set_alias(&self.node_key, alias)?;
        self.save_device_naming(naming)
    }

    pub(crate) fn use_system_device_name(&mut self, name: &str) -> std::io::Result<()> {
        let mut naming = self.device_naming.clone();
        naming.set_system_name(&self.node_key, name)?;
        self.save_device_naming(naming)
    }

    pub(crate) fn refresh_system_device_name(&mut self, name: Option<&str>) -> std::io::Result<()> {
        if !self.device_naming.has_alias()
            && let Some(name) = name.filter(|name| crate::device_name::valid_name(name.trim()))
        {
            self.use_system_device_name(name)?;
        }
        Ok(())
    }

    pub(crate) fn copy_local_device_name_from(&mut self, source: &Self) -> std::io::Result<()> {
        // The migration handoff must carry the host storage authority to the
        // replacement runtime before that runtime opens its file journal.
        self.external_file_backend
            .clone_from(&source.external_file_backend);
        let local = self.node_key.verifying_key();
        if self.device_naming.names.record(local) == source.device_naming.names.record(local)
            && self.device_naming.has_alias() == source.device_naming.has_alias()
        {
            return Ok(());
        }
        let mut naming = self.device_naming.clone();
        naming.copy_local_from(local, &source.device_naming);
        self.save_device_naming(naming)
    }

    fn save_device_naming(&mut self, naming: DeviceNaming) -> std::io::Result<()> {
        if naming != self.device_naming {
            crate::native_files::write_private_atomic(
                &self.directory.join(DEVICE_NAMES),
                &naming.to_native_storage(self.node_key.verifying_key())?,
            )?;
            self.device_naming = naming;
            self.store.changes.publish();
        }
        Ok(())
    }

    /// Bind only after loading the durable device key; the endpoint can never
    /// silently generate a new identity on process restart.
    pub async fn bind_endpoint(&self, bind_ip: Ipv4Addr) -> Result<RestrictedEndpoint, NodeError> {
        self.bind_endpoint_with(
            Endpoint::builder(presets::Minimal)
                .alpns(network_protocols(false))
                .bind_addr(SocketAddr::from((bind_ip, 0)))
                .map_err(|_| NodeError::InvalidData)?,
        )
        .await
    }

    /// Configure allowed resources/carriers and advertised protocols through
    /// the selected stack. The node installs its durable identity and shared
    /// gate last, so carrier configuration cannot substitute either boundary.
    pub async fn bind_endpoint_with(
        &self,
        builder: Builder,
    ) -> Result<RestrictedEndpoint, NodeError> {
        let resources = self.resource_configuration()?;
        self.bind_endpoint_with_resources(
            builder,
            &resources,
            false,
            MemberProtocols::Raw,
            None,
            #[cfg(feature = "rtc-probe")]
            None,
            None,
            true,
        )
        .await
        .map(|(endpoint, _, _, _, _, _)| endpoint)
    }

    /// Bind an explicitly assembled native builder with the owned RTC carrier.
    /// The same durable gate and resource policy govern the restricted endpoint.
    #[cfg(feature = "rtc-probe")]
    pub async fn bind_endpoint_with_rtc(
        &self,
        builder: Builder,
        rtc: crate::rtc_transport::RtcTransport,
    ) -> Result<RestrictedEndpoint, NodeError> {
        let resources = self.resource_configuration()?;
        self.bind_endpoint_with_resources(
            builder,
            &resources,
            false,
            MemberProtocols::Raw,
            None,
            Some(rtc),
            None,
            true,
        )
        .await
        .map(|(endpoint, _, _, _, _, _)| endpoint)
    }

    async fn bind_endpoint_with_resources(
        &self,
        builder: Builder,
        resources: &crate::resources::ResourceConfig,
        configured_startup: bool,
        protocols: MemberProtocols,
        member_relay: Option<&crate::member_relay_provider::MemberRelayProvider>,
        #[cfg(feature = "rtc-probe")] rtc: Option<crate::rtc_transport::RtcTransport>,
        contact_override: Option<Arc<crate::mqtt_transport::MqttTransport>>,
        enforce_replacement_qualification: bool,
    ) -> Result<
        (
            RestrictedEndpoint,
            Option<crate::tcp_transport::TcpTransport>,
            Vec<Arc<crate::mqtt_transport::MqttTransport>>,
            Vec<crate::contact_listener::ContactListenerControl>,
            Option<crate::native_path_adapter::NativePathAdapter>,
            Option<iroh::endpoint::MemberFusionEndpoint>,
        ),
        NodeError,
    > {
        resources.validate_contact_facilities()?;
        let builder = prefer_product_cipher(builder);
        #[cfg(feature = "rtc-probe")]
        if let Some(rtc) = &rtc {
            let disabled: Vec<_> = resources
                .disabled
                .iter()
                .filter(|(_, purpose)| *purpose == crate::resources::ResourceUse::Observation)
                .map(|(url, _)| url.clone())
                .collect();
            rtc.ice_profile().check_allowed(&disabled)?;
            if rtc
                .ice_profile()
                .observation_resources()?
                .iter()
                .any(|url| !resources.allows(url, crate::resources::ResourceUse::Observation))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "RTC observer is not approved by saved resources",
                )
                .into());
            }
        }
        #[cfg(feature = "rtc-probe")]
        let builder = if let Some(rtc) = &rtc {
            self.gate
                .register_data_carrier(crate::rtc_transport::TRANSPORT_ID);
            builder.add_custom_transport(Arc::new(rtc.clone()))
        } else {
            builder
        };
        #[cfg(feature = "rtc-probe")]
        let rtc_installed = rtc.is_some();
        #[cfg(not(feature = "rtc-probe"))]
        let rtc_installed = false;
        let relay_transport = member_relay.map(|relay| relay.transport.clone());
        let (mut builder, tcp) = resources.configure_with_tcp_and_rtc(
            builder,
            rtc_installed,
            relay_transport.clone(),
        )?;
        if relay_transport.is_some() || resources.allows_member_data_relay() {
            self.gate
                .register_data_carrier(crate::member_transport::DATA_TRANSPORT_ID);
        }
        if let Some(transport) = &relay_transport {
            builder = builder.add_custom_transport(Arc::new(transport.clone()));
        }
        let mut mqtt = Vec::new();
        let mut contact_listeners = Vec::new();
        let mut irc = Vec::new();
        if configured_startup {
            let selected = if let Some(transport) = contact_override {
                let (resource, usage) =
                    iroh::endpoint::transports::CustomTransport::resource(transport.as_ref())
                        .ok_or_else(|| {
                            std::io::Error::other("contact resource descriptor absent")
                        })?;
                let mapping_allowed = if let Some(facility) = transport.facility() {
                    resources
                        .allowed_mqtt_facilities()
                        .iter()
                        .any(|saved| saved.validate().is_ok_and(|saved| &saved == facility))
                } else {
                    // Raw legacy contacts retain their explicit URL policy only
                    // for unmapped resources; they cannot borrow a facility's
                    // logical-ID/WSS consent from its shared native URL.
                    !resources.has_mqtt_mapping_for(&resource)
                };
                if !matches!(usage, iroh::endpoint::RelayResourceUse::Signaling)
                    || !resources
                        .allows(resource.as_str(), crate::resources::ResourceUse::Signaling)
                    || !mapping_allowed
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "explicit contact resource denied",
                    )
                    .into());
                }
                vec![transport]
            } else if let Some(facility) = resources.allowed_mqtt_facilities().first() {
                vec![Arc::new(
                    crate::mqtt_transport::MqttTransport::from_facility(
                        facility,
                        &[],
                        Arc::new(crate::mqtt_transport::Traffic::default()),
                        None,
                    )?,
                )]
            } else {
                let mut raw = Vec::new();
                for resource in resources.raw_mqtt_resources().into_iter().take(4) {
                    raw.push(Arc::new(
                        crate::mqtt_transport::MqttTransport::from_resource(
                            resource,
                            Arc::new(crate::mqtt_transport::Traffic::default()),
                        )?,
                    ));
                }
                raw
            };
            for transport in selected {
                let listener = crate::contact_listener::ContactListener::new(transport.clone());
                contact_listeners.push(listener.control());
                builder = builder.add_custom_transport(Arc::new(listener));
                mqtt.push(transport);
            }
            let disabled: Vec<_> = resources
                .disabled
                .iter()
                .filter(|(_, usage)| *usage == crate::resources::ResourceUse::Signaling)
                .map(|(url, _)| url.clone())
                .collect();
            for facility in resources.allowed_irc_facilities() {
                let transport = Arc::new(
                    crate::irc_transport::IrcTransport::from_maintained_facility(
                        facility,
                        &disabled,
                        crate::irc_datagram::Profile::default(),
                        None,
                    )?,
                );
                builder = builder.add_custom_transport(transport.clone());
                irc.push(transport);
            }
            for resource in resources.raw_irc_resources() {
                let transport =
                    Arc::new(crate::irc_transport::IrcTransport::from_resource(resource)?);
                builder = builder.add_custom_transport(transport.clone());
                irc.push(transport);
            }
        }
        let builder = if configured_startup
            && !irc.is_empty()
            && mqtt.is_empty()
            && !rtc_installed
            && resources.udp_direct_disabled
            && resources.tcp_direct_disabled
            && (resources.member_data_relay_disabled
                || resources
                    .disabled_uses
                    .contains(&crate::resources::ResourceUse::DataRelay))
            && resources
                .relay_map(crate::resources::ResourceUse::DataRelay)?
                .is_empty()
        {
            builder.active_connection_id_limit(2)
        } else {
            builder
        };
        let builder = match resources.lan_discovery {
            crate::resources::LanDiscovery::Disabled => builder,
            mode => builder.address_lookup(
                crate::mdns_lookup::MdnsAddressLookup::builder()
                    .advertise(mode == crate::resources::LanDiscovery::Active)
                    .service_name("miopunchv1"),
            ),
        };
        for alpn in [
            crate::connection_coordinator::MEMBER_ALPN,
            crate::connection_coordinator::REPLICA_ALPN,
        ] {
            self.gate
                .register_protocol(alpn, crate::admission_gate::ProtocolScope::Member);
        }
        // Explicit low-level protocol callers can still negotiate their legacy
        // native carriers. Fused application endpoints have one traversal owner.
        let tcp_punch = tcp.clone().map(|transport| {
            crate::tcp_punch::TcpPunch::new(
                transport,
                resources.tcp_stun_resources(),
                resources.clone(),
            )
        });
        let native = if protocols == MemberProtocols::Shared {
            None
        } else {
            let observers = resources.relay_map(crate::resources::ResourceUse::Observation)?;
            let udp = self.udp.for_endpoint(
                (!observers.is_empty()).then_some(observers),
                resources.udp_stun_resources(),
                !resources.udp_direct_disabled,
                &resources.maintenance,
            )?;
            Some(crate::native_path_adapter::NativePathAdapter::new(
                ControlUdpTraversal::for_node(Arc::new(udp), self.control_udp_rounds.clone()),
                tcp_punch.clone(),
            ))
        };
        let coordinator = crate::connection_coordinator::CoordinatorHook::new(
            self.gate.clone(),
            !resources.udp_direct_disabled,
        )
        .with_resources(resources.clone())
        .with_relay(
            !resources
                .relay_map(crate::resources::ResourceUse::DataRelay)?
                .is_empty(),
        );
        let coordinator = match &native {
            Some(native) => coordinator.with_native(native.clone()),
            None => coordinator,
        };
        #[cfg(feature = "rtc-probe")]
        let coordinator = coordinator.with_rtc(rtc.clone());
        if enforce_replacement_qualification && !self.replacement_ready {
            self.gate
                .restrict_lifecycle(Some(std::collections::BTreeSet::from([
                    crate::admission_gate::ADMISSION_REQUEST_ALPN.to_vec(),
                    crate::admission_gate::PRECODE_REQUEST_ALPN.to_vec(),
                ])));
        }
        let gate = self.gate.with_request_coordinator();
        let builder = restricted_native_builder(
            builder.secret_key(SecretKey::from_bytes(self.node_key.as_bytes())),
            gate,
            coordinator.clone(),
            tcp_punch.clone(),
        );
        let (endpoint, fusion) = if protocols != MemberProtocols::Raw {
            let (endpoint, fusion) = self
                .bind_shared_member_fusion(
                    builder,
                    resources,
                    tcp_punch,
                    coordinator,
                    relay_transport,
                )
                .await?;
            (endpoint, Some(fusion))
        } else {
            (builder.bind().await?, None)
        };
        // Poll all approved services within the adapter's shared startup bound.
        // A failed subscription cannot prevent another resource or direct path.
        for result in
            futures_util::future::join_all(mqtt.iter().map(|mqtt| mqtt.wait_ready())).await
        {
            if let Err(error) = result {
                eprintln!("MQTT_RESOURCE_UNAVAILABLE error={error}");
            }
        }
        for result in futures_util::future::join_all(irc.iter().map(|irc| irc.wait_ready())).await {
            if let Err(error) = result {
                eprintln!("IRC_RESOURCE_UNAVAILABLE error={error}");
            }
        }
        Ok((endpoint, tcp, mqtt, contact_listeners, native, fusion))
    }

    pub fn resource_configuration(&self) -> Result<crate::resources::ResourceConfig, NodeError> {
        Ok(crate::resources::ResourceConfig::load(
            &self.directory.join(RESOURCE_CONFIGURATION),
        )?)
    }

    pub(crate) fn saved_maintenance_contacts(&self) -> Result<Vec<iroh::EndpointAddr>, NodeError> {
        let bytes = match std::fs::read(self.directory.join(MAINTENANCE_CONTACTS)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        if bytes.len() > 64 * 1024 {
            return Err(NodeError::InvalidData);
        }
        let contacts: Vec<iroh::EndpointAddr> =
            serde_json::from_slice(&bytes).map_err(|_| NodeError::InvalidData)?;
        if contacts.len() > 64 || contacts.iter().any(|contact| contact.addrs.len() > 8) {
            return Err(NodeError::InvalidData);
        }
        Ok(contacts)
    }

    pub(crate) fn save_maintenance_contacts(
        &self,
        contacts: &[iroh::EndpointAddr],
    ) -> Result<(), NodeError> {
        let temporary = self
            .directory
            .join(format!(".contacts-{:032x}", rand::random::<u128>()));
        let result = (|| {
            let bytes = serde_json::to_vec(contacts).map_err(std::io::Error::other)?;
            if contacts.len() > 64 || bytes.len() > 64 * 1024 {
                return Err(NodeError::InvalidData);
            }
            write_private(&temporary, &bytes)?;
            replace_file(&temporary, &self.directory.join(MAINTENANCE_CONTACTS))?;
            sync_directory(&self.directory)?;
            Ok(())
        })();
        let _ = fs::remove_file(temporary);
        result
    }

    /// Atomically save configuration for the next endpoint start. Existing
    /// endpoints retain their startup snapshot; this is not a hot update.
    pub fn save_resource_configuration(
        &self,
        config: &crate::resources::ResourceConfig,
    ) -> Result<(), NodeError> {
        config.validate_contact_facilities()?;
        crate::native_files::write_private_atomic(
            &self.directory.join(RESOURCE_CONFIGURATION),
            &serde_json::to_vec(config).map_err(std::io::Error::other)?,
        )?;
        Ok(())
    }

    /// Normal client startup uses bundled defaults or the saved local replacement.
    pub async fn bind_configured_endpoint(
        &self,
        bind_ip: Ipv4Addr,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        self.bind_configured_endpoint_with(
            Endpoint::builder(presets::Minimal)
                .bind_addr(SocketAddr::from((bind_ip, 0)))
                .map_err(|_| NodeError::InvalidData)?,
        )
        .await
    }

    #[cfg(feature = "miopunch-test-hooks")]
    pub(crate) fn test_suppress_member_direct_announcements(&mut self) {
        self.suppress_member_direct_announcements = true;
    }

    pub(crate) async fn bind_application_endpoint(
        &self,
        bind_ip: Ipv4Addr,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        let mut ack_frequency = iroh::endpoint::AckFrequencyConfig::default();
        ack_frequency
            .ack_eliciting_threshold(iroh::endpoint::VarInt::from_u32(10))
            .max_ack_delay(Some(std::time::Duration::from_millis(2)))
            .reordering_threshold(iroh::endpoint::VarInt::from_u32(4));
        let config = self.resource_configuration()?;
        let builder = Endpoint::builder(presets::Minimal);
        #[cfg(feature = "miopunch-test-hooks")]
        let builder = if self.suppress_member_direct_announcements {
            builder.test_suppress_member_direct_announcements()
        } else {
            builder
        };
        self.bind_endpoint_using_config(
            builder
                .transport_config(
                    iroh::endpoint::QuicTransportConfig::builder()
                        .stream_receive_window(2_500_000u32.into())
                        .ack_frequency_config(Some(ack_frequency))
                        .build(),
                )
                .bind_addr(SocketAddr::from((bind_ip, 0)))
                .map_err(|_| NodeError::InvalidData)?,
            config,
            #[cfg(feature = "rtc-probe")]
            None,
            None,
            MemberProtocols::Shared,
            false,
        )
        .await
    }

    /// The formal startup with advanced local socket/TLS settings. Saved
    /// resource consent, durable identity and member bootstrap remain owned by
    /// this assembly rather than by the caller's stream or synchronization code.
    pub async fn bind_configured_endpoint_with(
        &self,
        builder: Builder,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        self.bind_configured_endpoint_with_options(
            builder,
            #[cfg(feature = "rtc-probe")]
            None,
            None,
            MemberProtocols::Raw,
        )
        .await
    }

    /// Experimental installed RTC adapter; the saved resource assembly and
    /// original admission gate still own all member connection decisions.
    #[cfg(feature = "rtc-probe")]
    pub async fn bind_configured_endpoint_with_rtc(
        &self,
        builder: Builder,
        rtc: crate::rtc_transport::RtcTransport,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        self.bind_configured_endpoint_with_options(builder, Some(rtc), None, MemberProtocols::Raw)
            .await
    }

    /// Explicit local contact IO settings (for example a controlled CA), still
    /// checked against the node resource policy and owned by its listener.
    pub async fn bind_configured_endpoint_with_contact(
        &self,
        builder: Builder,
        contact: Arc<crate::mqtt_transport::MqttTransport>,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        self.bind_configured_endpoint_with_options(
            builder,
            #[cfg(feature = "rtc-probe")]
            None,
            Some(contact),
            MemberProtocols::Raw,
        )
        .await
    }
    #[cfg(feature = "rtc-probe")]
    pub async fn bind_configured_endpoint_with_rtc_and_contact(
        &self,
        builder: Builder,
        rtc: crate::rtc_transport::RtcTransport,
        contact: Arc<crate::mqtt_transport::MqttTransport>,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        self.bind_configured_endpoint_with_options(
            builder,
            Some(rtc),
            Some(contact),
            MemberProtocols::Raw,
        )
        .await
    }

    pub(crate) async fn bind_configured_endpoint_with_options(
        &self,
        builder: Builder,
        #[cfg(feature = "rtc-probe")] rtc: Option<crate::rtc_transport::RtcTransport>,
        contact_override: Option<Arc<crate::mqtt_transport::MqttTransport>>,
        protocols: MemberProtocols,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        let config = self.resource_configuration()?;
        self.bind_endpoint_using_config(
            builder,
            config,
            #[cfg(feature = "rtc-probe")]
            rtc,
            contact_override,
            protocols,
            true,
        )
        .await
    }

    pub(crate) async fn bind_migration_facilities(
        &self,
        bind: Ipv4Addr,
        config: crate::resources::ResourceConfig,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        let timeout = std::time::Duration::from_millis(config.maintenance.contact_timeout_ms);
        Ok(self
            .bind_endpoint_using_config(
                Endpoint::builder(presets::Minimal)
                    .bind_addr(SocketAddr::from((bind, 0)))
                    .map_err(|_| NodeError::InvalidData)?,
                config,
                #[cfg(feature = "rtc-probe")]
                None,
                None,
                MemberProtocols::Raw,
                true,
            )
            .await?
            .with_contact_timeout(timeout)?)
    }

    async fn bind_endpoint_using_config(
        &self,
        builder: Builder,
        config: crate::resources::ResourceConfig,
        #[cfg(feature = "rtc-probe")] rtc: Option<crate::rtc_transport::RtcTransport>,
        contact_override: Option<Arc<crate::mqtt_transport::MqttTransport>>,
        protocols: MemberProtocols,
        enforce_replacement_qualification: bool,
    ) -> Result<crate::resources::ResourceEndpoint, NodeError> {
        #[cfg(feature = "rtc-probe")]
        let rtc_installed = rtc.is_some();
        #[cfg(not(feature = "rtc-probe"))]
        let rtc_installed = false;
        let member_relay = (protocols == MemberProtocols::Shared).then(|| {
            crate::member_relay_provider::MemberRelayProvider::new(self.gate.clone(), &config)
        });
        let (endpoint, tcp, mqtt, contact_listeners, native, fusion) = self
            .bind_endpoint_with_resources(
                builder
                    .alpns(network_protocols(rtc_installed))
                    .relay_mode(iroh::RelayMode::Custom(
                        config.relay_map(crate::resources::ResourceUse::DataRelay)?,
                    ))
                    .observation_servers(
                        config.relay_map(crate::resources::ResourceUse::Observation)?,
                    ),
                &config,
                true,
                protocols,
                member_relay.as_ref(),
                #[cfg(feature = "rtc-probe")]
                rtc.clone(),
                contact_override,
                enforce_replacement_qualification,
            )
            .await?;
        let member_contacts = Arc::new(crate::member_contacts::MemberContacts::open(
            self.directory.clone(),
            self.gate.clone(),
            config.clone(),
        )?);
        let timeout = std::time::Duration::from_millis(config.maintenance.contact_timeout_ms);
        let resources = crate::resources::ResourceEndpoint::new(endpoint, config)
            .with_native(native)
            .with_tcp(tcp)
            .with_mqtt(mqtt)
            .with_contact_listeners(contact_listeners);
        #[cfg(feature = "rtc-probe")]
        let resources = resources.with_rtc(rtc);
        let mut resources = resources;
        if protocols != MemberProtocols::Raw {
            resources = resources.with_contact_timeout(timeout)?;
        }
        resources.member_contacts = Some(member_contacts);
        resources.member_fusion = fusion.map(|endpoint| (endpoint, self.gate.clone()));
        resources.member_relay = member_relay;
        if !resources.recovery_origins().is_empty() {
            resources
                .endpoint()
                .address_lookup()
                .map_err(std::io::Error::other)?
                .add(resources.contacts.clone());
        }
        self.start_recovery_discovery(&mut resources).await;
        Ok(resources)
    }

    /// The same policy handle can be installed through p2panda's endpoint
    /// builder hook and used to classify any additional protocol ALPN.
    pub fn admission_gate(&self) -> AdmissionGate {
        self.gate.clone()
    }

    /// Supply the node's explicitly configured observation resources and UDP
    /// maintenance policy when reopening. The connector is retained by the
    /// node across connection attempts rather than recreated after failures.
    pub async fn open_with_udp_resources(
        path: impl AsRef<Path>,
        observers: Option<iroh::RelayMap>,
        policy: UdpPolicy,
    ) -> Result<Self, NodeError> {
        let mut node = Self::open(path).await?;
        let config = node.resource_configuration()?;
        node.udp = Arc::new(NatConnector::new(None, policy).for_endpoint(
            observers,
            config.udp_stun_resources(),
            !config.udp_direct_disabled,
            &config.maintenance,
        )?);
        Ok(node)
    }

    pub fn udp_connector(&self) -> &NatConnector {
        &self.udp
    }

    /// UDP negotiation on restricted control sessions for this node.
    pub fn control_udp(&self) -> ControlUdpTraversal {
        ControlUdpTraversal::for_node(self.udp.clone(), self.control_udp_rounds.clone())
    }

    /// Upgrade an admitted control session using direct candidates first, then
    /// a bounded sequence of complete automatically selected old UDP plans.
    pub async fn upgrade_udp(
        &self,
        control: crate::control_session::ControlSession,
    ) -> Result<UdpUpgrade, crate::control_session::CommitError> {
        self.control_udp().upgrade(control, &self.gate).await
    }

    /// Ingest and apply a complete signed management record through the same
    /// verifier used by replay. Rejected records cannot enter the public view.
    pub async fn ingest_management_record(
        &mut self,
        header: &[u8],
        body: Option<&[u8]>,
    ) -> Result<Hash, NodeError> {
        let id = self
            .store
            .ingest(&ManagementRecord::new(header.to_vec(), body))
            .await?;
        self.store.apply_ready().await?;
        if self.store.get_record(id).await?.is_none() {
            return Err(NodeError::NotApplied);
        }
        self.refresh_authorization();
        Ok(id)
    }

    pub(crate) fn refresh_authorization(&self) {
        self.store.publish_authorization();
    }

    pub(crate) fn membership_ended(&self) -> bool {
        !self.rejoin_pending && self.store.known_removed(self.node_key.verifying_key())
    }

    /// Start a fresh approval attempt after effective departure/removal while
    /// preserving this device key, network anchor and all verified history.
    /// An old request keeps its old invalidated result; it is never repurposed.
    pub async fn begin_rejoin(&mut self, invitation: ManualInvitation) -> Result<(), NodeError> {
        self.begin_rejoin_with_contact(invitation, None).await
    }

    pub(crate) async fn begin_rejoin_with_contact(
        &mut self,
        invitation: ManualInvitation,
        contact: Option<&crate::client_invitation::ClientInvitation>,
    ) -> Result<(), NodeError> {
        self.store.ensure_admissions_open().await?;
        self.store.apply_ready().await?;
        self.refresh_authorization();
        if invitation.anchor != self.anchor
            || self
                .store
                .nodes()
                .iter()
                .any(|(id, _)| *id == self.node_key.verifying_key())
        {
            return Err(NodeError::InvalidData);
        }
        if let Some(binding) = self.recovery {
            if !self.has_completed_root_recovery(binding).await? {
                return Err(NodeError::InvalidData);
            }
            // Seal locally saved completion before publishing the ordinary
            // binding, including a prior exit just after secret pinning. A
            // crash between these writes leaves the old flow safely retryable.
            self.seal_completed_root_recovery(binding).await?;
            #[cfg(feature = "replica-test-hooks")]
            self.store
                .observe(crate::management_store::RecordCheckpoint::RecoveryRejoinPrepared);
        }
        let binding = JoinBinding {
            invitation,
            request_id: rand::random(),
        };
        let rejoin_pending = self.store.known_removed(self.node_key.verifying_key());
        if rejoin_pending {
            self.store
                .mark_pending_rejoin(
                    binding.request_id,
                    self.join.map(|previous| previous.request_id),
                )
                .await?;
        }
        if let Some(contact) = contact {
            crate::client_contact::stage_rejoin_invitation(self, contact, binding.request_id)?;
        }
        self.persist_join_binding(binding)?;
        self.rejoin_pending = rejoin_pending;
        if rejoin_pending {
            self.gate.suspend_secret();
            self.secret = None;
        }
        #[cfg(feature = "replica-test-hooks")]
        if self.recovery.is_some() {
            self.store
                .observe(crate::management_store::RecordCheckpoint::RecoveryRejoinPublished);
        }
        self.recovery = None;
        Ok(())
    }

    /// Continue incomplete admission with a trusted new code in this same
    /// canonical network. This only changes the delivery contact; actual TLS
    /// identity, code consumption and current signed membership are checked by
    /// the ordinary precode exchange. Repeating the same contact preserves the
    /// persisted attempt, including across reopen, rather than consuming again.
    pub async fn begin_precode_completion(
        &mut self,
        code: &crate::precode::Precode,
    ) -> Result<(), NodeError> {
        if self.membership_ended() {
            let previous = self.join.ok_or(NodeError::InvalidData)?;
            if self
                .store
                .local_admission_progress()
                .await?
                .is_some_and(|(attempt, _)| {
                    attempt.request_id == code.request_id(previous.request_id)
                })
            {
                return Err(NodeError::InvalidData);
            }
            return self.begin_rejoin(code.invitation()).await;
        }
        if let Some(binding) = self.prepare_precode_completion(code).await? {
            self.persist_join_binding(binding)?;
        }
        Ok(())
    }

    pub(crate) async fn prepare_precode_completion(
        &mut self,
        code: &crate::precode::Precode,
    ) -> Result<Option<JoinBinding>, NodeError> {
        self.store.apply_ready().await?;
        self.refresh_authorization();
        self.store.ensure_admissions_open().await?;
        if self.membership_ended() {
            return Err(NodeError::InvalidData);
        }
        let previous = self.join.ok_or(NodeError::InvalidData)?;
        let invitation = code.invitation();
        if invitation.anchor != self.anchor {
            return Err(NodeError::InvalidData);
        }
        if previous.invitation == invitation {
            return Ok(None);
        }
        if self.admission_stage() == crate::manual_admission::AdmissionStage::Complete {
            return Err(NodeError::InvalidData);
        }
        Ok(Some(JoinBinding {
            invitation,
            request_id: previous.request_id,
        }))
    }

    pub(crate) fn persist_join_binding(&mut self, binding: JoinBinding) -> Result<(), NodeError> {
        let temporary = self
            .directory
            .join(format!(".join-binding-{:032x}", rand::random::<u128>()));
        let result = (|| {
            write_private(&temporary, &binding.encode())?;
            replace_file(&temporary, &self.directory.join(JOIN_BINDING))?;
            sync_directory(&self.directory)?;
            Ok::<_, NodeError>(())
        })();
        let _ = fs::remove_file(&temporary);
        result?;
        self.join = Some(binding);
        self.store.changes.publish();
        Ok(())
    }

    pub(crate) async fn save_admission_material(
        &mut self,
        scope: AdmissionScope,
        secret: AdmissionSecret,
    ) -> Result<(), NodeError> {
        self.commit_admission_material(scope, secret, None).await
    }

    pub(crate) async fn commit_admission_material(
        &mut self,
        scope: AdmissionScope,
        secret: AdmissionSecret,
        delivery: Option<crate::management_store::LocalAdmissionDelivery<'_>>,
    ) -> Result<(), NodeError> {
        self.store.ensure_admissions_open().await?;
        let mut bytes = [0; 40];
        bytes[..8].copy_from_slice(&scope.secret_generation().to_be_bytes());
        bytes[8..].copy_from_slice(secret.saved_bytes());
        let path = self.directory.join(ADMISSION_MATERIAL);
        if scope.secret_generation() < self.scope.secret_generation() {
            return Err(NodeError::InvalidData);
        }
        if path.exists() {
            let saved = read_array::<40>(&path)?;
            let old_generation = u64::from_be_bytes(saved[..8].try_into().unwrap());
            if old_generation > scope.secret_generation()
                || old_generation == scope.secret_generation() && saved != bytes
            {
                return Err(NodeError::InvalidData);
            }
            if old_generation < scope.secret_generation() {
                let temporary = self.directory.join(format!(
                    ".admission-material-{:032x}",
                    rand::random::<u128>()
                ));
                let result = (|| {
                    write_private(&temporary, &bytes)?;
                    replace_file(&temporary, &path)?;
                    Ok::<_, NodeError>(())
                })();
                let _ = fs::remove_file(&temporary);
                result?;
            }
        } else {
            // Publish a complete fsynced private file atomically. A process
            // exit during the write leaves only its unreferenced temp file.
            let temporary = self.directory.join(format!(
                ".admission-material-{:032x}",
                rand::random::<u128>()
            ));
            let result = (|| {
                write_private(&temporary, &bytes)?;
                publish_file(&temporary, &path)?;
                Ok::<_, NodeError>(())
            })();
            let _ = fs::remove_file(&temporary);
            result?;
        }
        // Also sync on retry: a previous process could have exited after
        // publishing the link but before making its directory entry durable.
        sync_directory(&self.directory)?;
        #[cfg(feature = "replica-test-hooks")]
        self.store
            .observe(crate::management_store::RecordCheckpoint::SecretFilePublished);
        let admission_completed = delivery.is_some();
        self.store
            .commit_admission_material(&scope, &secret, delivery)
            .await?;
        if admission_completed {
            self.rejoin_pending = false;
        }
        self.gate.rotate_secret(scope.clone(), secret.clone());
        self.scope = scope;
        self.secret = Some(secret);
        self.refresh_authorization();
        self.store.changes.publish();
        Ok(())
    }

    /// Owned path qualification fault only. Installs a new active credential
    /// through the same durable material publication and store pin as delivery.
    /// This is not a rotation protocol or a retained-member acknowledgement.
    #[cfg(any(feature = "rtc-probe", feature = "nat-lab-test-hooks"))]
    pub async fn invalidate_current_credential_fixture(&mut self) -> Result<u64, NodeError> {
        let generation = self
            .scope
            .secret_generation()
            .checked_add(1)
            .filter(|generation| *generation <= i64::MAX as u64)
            .ok_or(NodeError::InvalidData)?;
        let scope = AdmissionScope::new(*self.anchor.root.as_bytes(), generation);
        self.save_admission_material(scope, AdmissionSecret::generate())
            .await?;
        Ok(generation)
    }

    /// Secret-free readback from the node's actual active scope and durable pin.
    #[cfg(feature = "rtc-probe")]
    pub async fn credential_generation_fixture(&self) -> Result<(u64, bool), NodeError> {
        let current = match self.secret.as_ref() {
            Some(secret) => {
                self.store
                    .current_admission_matches(&self.scope, &secret.fingerprint(&self.scope))
                    .await?
            }
            None => false,
        };
        Ok((self.scope.secret_generation(), current))
    }

    pub(crate) fn saved_genesis_credential(&self) -> Result<GenesisCredential, NodeError> {
        let credential =
            SavedGenesisCredential(*CredentialFile::GenesisCredential.read(&self.directory)?)
                .decode();
        if credential.anchor() != self.anchor {
            return Err(NodeError::InvalidCredential);
        }
        Ok(credential)
    }

    pub async fn close(self) {
        self.store.close().await;
    }
}

struct StagedDirectory {
    path: PathBuf,
    published: bool,
}

async fn open_new_staging_store(
    path: &Path,
    anchor: NetworkAnchor,
) -> Result<ManagementStore, NodeError> {
    let database = path.join(MANAGEMENT_DB);
    // Let SQLite initialize the contents, not the owner or permissions.
    #[cfg(windows)]
    if crate::windows_service::config::is_protected_machine_path(&database)? {
        write_private(&database, &[])?;
    }
    Ok(ManagementStore::open(database, anchor).await?)
}

impl StagedDirectory {
    async fn prepare<F>(
        parent: &Path,
        label: &'static str,
        prepare: impl FnOnce(PathBuf) -> F + Send + 'static,
    ) -> Result<Self, NodeError>
    where
        F: std::future::Future<Output = Result<(), NodeError>> + Send + 'static,
    {
        fs::create_dir_all(parent)?;
        // Resolve once before handing ownership to the worker.
        let path = std::path::absolute(parent)?
            .join(format!(".miopunch-{label}-{:032x}", rand::random::<u128>()));
        // Only preparation runs independently. Dropping the caller detaches
        // the worker so SQLite can settle, but drops its staging result and
        // cannot publish a cancelled initialization or restore.
        tokio::spawn(async move {
            let directory = Self::create(path)?;
            prepare(directory.path.clone()).await?;
            Ok(directory)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    fn create(path: PathBuf) -> Result<Self, NodeError> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        #[cfg(windows)]
        if crate::windows_service::config::is_protected_machine_path(&path)? {
            drop(crate::windows_service::config::create_protected_directory(
                &path,
            )?);
            return Ok(Self {
                path,
                published: false,
            });
        }
        builder.create(&path)?;
        Ok(Self {
            path,
            published: false,
        })
    }

    fn publish(mut self, target: &Path, parent: &Path) -> Result<(), NodeError> {
        ensure_absent(target)?;
        publish_new_directory(&self.path, target, parent)?;
        self.published = true;
        sync_directory(parent)?;
        Ok(())
    }
}

impl Drop for StagedDirectory {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let Err(error) = fs::remove_dir_all(&self.path) else {
            return;
        };
        #[cfg(windows)]
        const SHARING_VIOLATION: i32 =
            windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32;
        #[cfg(windows)]
        if error.raw_os_error() == Some(SHARING_VIOLATION)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            // ManagementStore::open can fail before returning an owned store
            // to close. SQLx then drops the pool and its worker releases the
            // Windows file handles asynchronously. Allow that shutdown to finish.
            let path = self.path.clone();
            drop(runtime.spawn_blocking(move || {
                let mut error = error;
                for delay in [10, 20, 40, 80, 160, 320] {
                    if error.raw_os_error() != Some(SHARING_VIOLATION) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                    match fs::remove_dir_all(&path) {
                        Ok(()) => return,
                        Err(next) => error = next,
                    }
                }
                log_staging_cleanup_failure(&path, error);
            }));
            return;
        }
        log_staging_cleanup_failure(&self.path, error);
    }
}

fn log_staging_cleanup_failure(path: &Path, error: std::io::Error) {
    if error.kind() != std::io::ErrorKind::NotFound {
        tracing::warn!(path = %path.display(), %error, "could not remove node staging directory");
    }
}

async fn copy_node_backup(source: &Path, target: &Path, restoring: bool) -> Result<(), NodeError> {
    ensure_absent(target)?;
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(windows)]
    if crate::windows_service::config::is_protected_machine_path(&source.join(NODE_KEY))?
        && !crate::windows_service::config::is_protected_machine_path(target)?
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Windows service snapshots must stay in the protected state tree; use encrypted node replacement export for a portable backup",
        )
        .into());
    }
    let source = std::path::absolute(source)?;
    let staging = StagedDirectory::prepare(parent, "backup", move |staging| async move {
        prepare_node_backup(&source, &staging, restoring).await
    })
    .await?;
    staging.publish(target, parent)
}

async fn prepare_node_backup(
    source: &Path,
    staging: &Path,
    restoring: bool,
) -> Result<(), NodeError> {
    for credential in [CredentialFile::NodeKey, CredentialFile::AdmissionSecret] {
        if source.join(credential.name()).exists() {
            credential.write(staging, &*credential.read::<32>(source)?, false)?;
        }
    }
    let genesis = CredentialFile::GenesisCredential;
    if source.join(genesis.name()).exists() {
        genesis.write(staging, &*genesis.read::<64>(source)?, false)?;
    }
    for name in [
        ANCHOR,
        MANAGEMENT_DB,
        JOIN_BINDING,
        ADMISSION_MATERIAL,
        RECOVERY_BINDING,
        RESOURCE_CONFIGURATION,
        MAINTENANCE_CONTACTS,
        DEVICE_NAMES,
        "services.records",
        "services.guest-invitation",
        "client.invitation",
        "client.recovery-save",
        "device.operations",
        "credential.custody",
        "replacement.package",
        "replacement.settings",
    ] {
        let path = source.join(name);
        if path.exists() {
            write_private(&staging.join(name), &fs::read(path)?)?;
        }
    }
    // Rotation's staged private references must travel with this node's
    // database. Ignore unreferenced write temporaries and unrelated files.
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name
            .strip_prefix("rotation.material.")
            .is_some_and(|suffix| suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            write_private(&staging.join(name), &fs::read(entry.path())?)?;
        }
    }
    // Replay verifies the copied signed history/anchor/material before
    // publishing anything; restoration's stop is committed in this copy.
    let node = NativeNetwork::open(staging).await?;
    let validated = async {
        crate::native_services::NativeServices::load(&node)
            .await
            .map_err(|_| NodeError::InvalidData)?;
        crate::native_device_management::validate_saved_operations(staging, &node)
            .map_err(|_| NodeError::InvalidData)?;
        crate::native_custody::validate(&node).map_err(|_| NodeError::InvalidData)?;
        if !restoring {
            write_private(&staging.join("backup.version"), b"miopunch node backup 1\n")?;
        }
        // Every new backup copy requires its own current-peer qualification,
        // including direct open and a backup made from an unqualified import.
        // A prior receipt describes its prior destination, not this new copy.
        let package =
            crate::node_backup::ReplacementPackage::new(node.status().node_id, node.anchor);
        write_private(
            &staging.join("replacement.restore"),
            &serde_json::to_vec(&crate::node_backup::RestoredNode::new(package))
                .map_err(std::io::Error::other)?,
        )?;
        crate::native_node_replacement::prepare_for_open(&node)
            .await
            .map_err(|_| NodeError::InvalidData)?;
        Ok::<_, NodeError>(())
    }
    .await;
    node.close().await;
    validated?;
    sync_directory(staging)?;
    Ok(())
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), NodeError> {
    crate::native_files::write_private(path, bytes)?;
    Ok(())
}

fn read_array<const N: usize>(path: &Path) -> Result<[u8; N], NodeError> {
    let bytes = fs::read(path)?;
    bytes.try_into().map_err(|_| NodeError::InvalidData)
}

fn ensure_absent(path: &Path) -> Result<(), NodeError> {
    match path.symlink_metadata() {
        Ok(_) => Err(NodeError::AlreadyExists),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(crate) fn publish_new_directory(
    staging: &Path,
    target: &Path,
    parent: &Path,
) -> Result<(), NodeError> {
    use rustix::fs::{RenameFlags, renameat_with};

    let parent_dir = fs::File::open(parent)?;
    let source = staging.file_name().ok_or(NodeError::InvalidData)?;
    let destination = target.file_name().ok_or(NodeError::InvalidData)?;
    renameat_with(
        &parent_dir,
        source,
        &parent_dir,
        destination,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            NodeError::AlreadyExists
        } else {
            NodeError::Io(error.into())
        }
    })
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))
))]
pub(crate) fn publish_new_directory(
    _staging: &Path,
    _target: &Path,
    _parent: &Path,
) -> Result<(), NodeError> {
    Err(NodeError::UnsupportedAtomicPublication)
}

#[cfg(windows)]
pub(crate) fn publish_new_directory(
    staging: &Path,
    target: &Path,
    _parent: &Path,
) -> Result<(), NodeError> {
    crate::windows_service::config::harden_protected_tree(staging)?;
    crate::native_files::move_windows(staging, target, false).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            NodeError::AlreadyExists
        } else {
            NodeError::Io(error)
        }
    })
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn publish_new_directory(
    staging: &Path,
    target: &Path,
    _parent: &Path,
) -> Result<(), NodeError> {
    fs::rename(staging, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn cancelled_preparation_cleans_staging_after_the_sqlite_worker_closes() {
        use super::{MANAGEMENT_DB, ManagementStore, NativeNetwork, StagedDirectory};
        use std::{fs, time::Duration};

        let base = tempfile::tempdir().unwrap();
        let original = NativeNetwork::create(base.path().join("original"))
            .await
            .unwrap();
        let anchor = original.anchor;
        original.close().await;
        let parent = base.path().to_owned();
        let target = parent.join("never-published");
        let finish_target = target.clone();
        let (opened, entered) = tokio::sync::oneshot::channel();
        let (release, settle) = tokio::sync::oneshot::channel();
        let operation = tokio::spawn(async move {
            let staging = StagedDirectory::prepare(&parent, "test", move |path| async move {
                let store = ManagementStore::open(path.join(MANAGEMENT_DB), anchor).await?;
                opened.send(path).unwrap();
                settle.await.unwrap();
                store.close().await;
                Ok(())
            })
            .await?;
            staging.publish(&finish_target, &parent)
        });

        let staging = entered.await.unwrap();
        operation.abort();
        assert!(operation.await.unwrap_err().is_cancelled());
        assert!(staging.join(MANAGEMENT_DB).is_file());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while fs::symlink_metadata(&staging).is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn backup_validation_error_does_not_leave_sqlite_staging() {
        use super::NativeNetwork;
        use std::fs;

        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("source");
        let destination = base.path().join("backup");
        let node = NativeNetwork::create(&source).await.unwrap();
        // Node reopening succeeds; the later service validation fails with
        // its staged SQLite store already open.
        fs::write(source.join("services.records"), b"not service records").unwrap();
        assert!(node.create_backup(&destination).await.is_err());
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publishing_never_replaces_an_existing_empty_directory() {
        let base = tempfile::tempdir().unwrap();
        let staging = base.path().join("staging");
        let target = base.path().join("target");
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(matches!(
            super::publish_new_directory(&staging, &target, base.path()),
            Err(super::NodeError::AlreadyExists)
        ));
        assert!(staging.is_dir());
        assert!(target.is_dir());
    }

    #[tokio::test]
    async fn unqualified_replacement_copy_rejects_member_business_protocols() {
        use std::net::Ipv4Addr;

        use iroh::endpoint::BeforeConnectOutcome;

        use super::NativeNetwork;
        use crate::admission_gate::{ADMISSION_REQUEST_ALPN, ProtocolScope};
        use crate::offline_replica::REPLICA_ALPN;

        const TEST_BUSINESS: &[u8] = b"miopunch/test-business/1";

        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        let backup = dir.path().join("backup");
        let restored_path = dir.path().join("restored");

        let admin = NativeNetwork::create(&origin).await.unwrap();
        assert!(admin.replacement_ready());
        admin.create_backup(&backup).await.unwrap();

        let restored = NativeNetwork::restore_backup(&backup, &restored_path)
            .await
            .unwrap();
        assert!(
            !restored.replacement_ready(),
            "restored backup copy must remain unqualified until current-member verification"
        );
        restored
            .admission_gate()
            .register_protocol(TEST_BUSINESS, ProtocolScope::Member);
        restored
            .admission_gate()
            .register_protocol(REPLICA_ALPN, ProtocolScope::Member);
        let restored_ep = restored.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();

        let peer = iroh::EndpointAddr::new(iroh::SecretKey::generate().public());
        assert!(matches!(
            restored
                .admission_gate()
                .before_connect(&peer, TEST_BUSINESS),
            BeforeConnectOutcome::Reject
        ));
        assert!(matches!(
            restored
                .admission_gate()
                .before_connect(&peer, REPLICA_ALPN),
            BeforeConnectOutcome::Reject
        ));
        assert!(matches!(
            restored
                .admission_gate()
                .before_connect(&peer, ADMISSION_REQUEST_ALPN),
            BeforeConnectOutcome::Accept
        ));
        restored_ep.close().await;
        restored.close().await;

        let reopened = NativeNetwork::open(&origin).await.unwrap();
        assert!(reopened.replacement_ready());
        reopened
            .admission_gate()
            .register_protocol(TEST_BUSINESS, ProtocolScope::Member);
        let reopened_ep = reopened.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
        assert!(matches!(
            reopened
                .admission_gate()
                .before_connect(&peer, TEST_BUSINESS),
            BeforeConnectOutcome::Accept
        ));
        reopened_ep.close().await;
        reopened.close().await;
    }
}
