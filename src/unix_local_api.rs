//! Unix domain socket transport for LocalAPI.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    net::Ipv4Addr,
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use miocube_types::host_ipc::{LocalApiAccessTier, LocalApiHostMode};
use rustix::{
    fs::{self as fd_fs, AtFlags, FileType, Mode, OFlags, Stat},
    io::Errno,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};
pub use tokio_util::sync::CancellationToken;

use crate::{
    client_host::HostLease,
    local_api::{
        LocalApiConnectionContext, LocalApiServer, NodeDirectory, NodeStore,
        OperatorTransportPolicy, resolve_node_directory,
    },
    local_frame::{FrameFault, LeaseRegistry},
    native_client::NativeClient,
};

const MAX_CONNECTIONS: usize = 64;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
pub struct UnixDaemonConfig {
    pub data_dir: PathBuf,
    pub socket_path: PathBuf,
    pub operator_uid: Option<u32>,
}

pub use miocube_types::host_ipc::default_socket_path;

// The rustix process feature is not enabled for normal builds.
unsafe extern "C" {
    fn geteuid() -> u32;
}

fn effective_uid() -> u32 {
    unsafe { geteuid() }
}

fn access_tier(
    uid: u32,
    owner: u32,
    operator: Option<u32>,
    traversable: bool,
) -> Option<LocalApiAccessTier> {
    if uid == 0 || uid == owner {
        Some(LocalApiAccessTier::Admin)
    } else if traversable && operator == Some(uid) {
        Some(LocalApiAccessTier::Operator)
    } else if traversable && cfg!(target_os = "linux") {
        Some(LocalApiAccessTier::ReadOnly)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum DirectoryPolicy {
    Private,
    SocketParent { public_if_created: bool },
}

/// The listener selected and leased this exact path before accepting clients.
struct LeasedNode(PathBuf);

impl NodeStore for LeasedNode {
    fn inspect(&self, data_dir: &Path) -> io::Result<NodeDirectory> {
        let state = resolve_node_directory(data_dir)?;
        if state.path() != self.0.as_path() {
            return Err(io::Error::other(
                "saved state is outside the leased node directory",
            ));
        }
        // A fresh target must be absent: native initialization publishes a
        // new directory, never into an existing, unrecognized directory.
        if matches!(state, NodeDirectory::Fresh { .. }) && self.0.try_exists()? {
            let mut entries = fs::read_dir(&self.0)?;
            return Err(io::Error::other(if entries.next().transpose()?.is_none() {
                format!(
                    "remove the empty node directory {} before initializing or joining",
                    self.0.display()
                )
            } else {
                format!(
                    "{} is not a recognized node directory; move it aside before initializing or joining",
                    self.0.display()
                )
            }));
        }
        Ok(state)
    }
}

struct PinnedDirectory {
    // Keep the entire validated chain, both for traversal policy and to
    // ensure all socket operations use the exact directory we inspected.
    chain: Vec<OwnedFd>,
}

impl PinnedDirectory {
    fn open(path: &Path, owner: u32, policy: DirectoryPolicy) -> Result<Self, String> {
        Self::open_inner(path, owner, policy)
            .map_err(|error| format!("unsafe LocalAPI directory {}: {error}", path.display()))
    }

    fn open_inner(path: &Path, owner: u32, policy: DirectoryPolicy) -> io::Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(io::Error::other("directory path is empty"));
        }
        let absolute = std::path::absolute(path)?;
        let mut components = absolute.components();
        if components.next() != Some(Component::RootDir) {
            return Err(io::Error::other("directory path must start at /"));
        }
        let mut components = components.peekable();
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let readable = flags | OFlags::RDONLY;
        // A searchable Linux ancestor need not be readable. O_PATH pins
        // searchable directories without requiring directory listing access.
        #[cfg(target_os = "linux")]
        let pinned = flags | OFlags::PATH;
        #[cfg(not(target_os = "linux"))]
        let pinned = readable;
        let mut chain = vec![fd_fs::open("/", pinned, Mode::empty())?];
        loop {
            let current = chain.last().expect("root directory");
            let stat = fd_fs::fstat(current)?;
            let is_final = components.peek().is_none();
            // The owner of a directory can change its mode. In a sticky
            // ancestor such as /tmp, only its trusted owner or the owner of
            // the next component (also checked) can replace that component.
            let trusted = stat.st_uid == owner || stat.st_uid == 0;
            let writable = stat.st_mode & 0o022 != 0;
            let sticky_ancestor = !is_final && stat.st_mode & 0o1000 != 0;
            if !trusted || writable && !sticky_ancestor {
                return Err(io::Error::other(
                    "untrusted directory owner or writable ancestor",
                ));
            }
            let Some(Component::Normal(name)) = components.next() else {
                if !is_final {
                    return Err(io::Error::other("parent components are not allowed"));
                }
                if matches!(policy, DirectoryPolicy::Private) {
                    if chain.len() == 1 || stat.st_uid != owner {
                        return Err(io::Error::other(
                            "the private data directory must belong to the daemon",
                        ));
                    }
                    if stat.st_mode & 0o7777 != 0o700 {
                        fd_fs::fchmod(current, Mode::from_bits_truncate(0o700))?;
                    }
                }
                return Ok(Self { chain });
            };

            let flags = if components.peek().is_none() && matches!(policy, DirectoryPolicy::Private)
            {
                readable
            } else {
                pinned
            };
            let next = match fd_fs::openat(current, name, flags, Mode::empty()) {
                Ok(next) => next,
                Err(Errno::NOENT) => {
                    let public = components.peek().is_none()
                        && matches!(
                            policy,
                            DirectoryPolicy::SocketParent {
                                public_if_created: true
                            }
                        );
                    // Use a private creation mode regardless of the process
                    // umask, then widen only a directory this call created.
                    let created =
                        match fd_fs::mkdirat(current, name, Mode::from_bits_truncate(0o700)) {
                            Ok(()) => true,
                            Err(Errno::EXIST) => false,
                            Err(error) => return Err(error.into()),
                        };
                    let flags = if created && public { readable } else { flags };
                    let next = fd_fs::openat(current, name, flags, Mode::empty())?;
                    if created && public {
                        let stat = fd_fs::fstat(&next)?;
                        if stat.st_uid != owner || stat.st_mode & 0o022 != 0 {
                            return Err(io::Error::other("new runtime directory changed"));
                        }
                        fd_fs::fchmod(&next, Mode::from_bits_truncate(0o755))?;
                    }
                    next
                }
                Err(error) => return Err(error.into()),
            };
            chain.push(next);
        }
    }

    fn fd(&self) -> &OwnedFd {
        self.chain.last().expect("validated runtime directory")
    }

    fn publicly_traversable(&self) -> bool {
        self.chain
            .iter()
            .all(|fd| fd_fs::fstat(fd).is_ok_and(|stat| stat.st_mode & 0o001 != 0))
    }
}

#[cfg(target_os = "linux")]
fn proc_fd_path(fd: &OwnedFd) -> PathBuf {
    use std::os::fd::AsRawFd as _;
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn socket_parent_is_separate(data_dir: &Path, parent: &Path) -> Result<bool, String> {
    let absolute = |path: &Path| -> io::Result<PathBuf> {
        let path = std::path::absolute(path)?;
        Ok(path.components().collect())
    };
    let data_dir = absolute(data_dir).map_err(|e| format!("invalid data directory: {e}"))?;
    let parent = absolute(parent).map_err(|e| format!("invalid socket directory: {e}"))?;
    Ok(!parent.starts_with(&data_dir))
}

fn socket_mode(owner: u32, traversable: bool, operator: Option<u32>) -> Result<u32, String> {
    let cross_uid_operator = operator.is_some_and(|uid| uid != 0 && uid != owner);
    if cross_uid_operator && !traversable {
        return Err("a different-UID operator requires a traversable, dedicated socket directory outside the private data directory".to_owned());
    }
    if traversable && (cfg!(target_os = "linux") || cross_uid_operator) {
        // On Linux the kernel credentials select the tier even when the
        // connecting user has no relationship to the daemon's group.
        Ok(0o666)
    } else {
        Ok(0o600)
    }
}

fn socket_stat(directory: &PinnedDirectory, name: &OsStr) -> Result<Stat, Errno> {
    fd_fs::statat(directory.fd(), name, AtFlags::SYMLINK_NOFOLLOW)
}

#[derive(Clone, Copy)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

impl SocketIdentity {
    #[allow(clippy::unnecessary_cast)] // Unix dev_t and ino_t vary by target.
    fn of(stat: &Stat) -> Option<Self> {
        (FileType::from_raw_mode(stat.st_mode) == FileType::Socket).then_some(Self {
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u64,
        })
    }

    fn matches(self, stat: &Stat) -> bool {
        Self::of(stat).is_some_and(|id| id.dev == self.dev && id.ino == self.ino)
    }
}

struct SocketGuard {
    path: PathBuf,
    name: OsString,
    directory: PinnedDirectory,
    identity: SocketIdentity,
    // The persistent file is never unlinked: concurrent daemons must lock
    // the same inode, including while probing or unlinking a stale socket.
    _lock: File,
}

impl SocketGuard {
    fn chmod(&self, mode: u32) -> io::Result<()> {
        let mode = Mode::from_bits_truncate(mode);
        #[cfg(target_os = "linux")]
        {
            // O_PATH opens the socket inode (without connecting to it).
            // chmod through procfs targets that inode, not a replacement name.
            let socket = fd_fs::openat(
                self.directory.fd(),
                self.name.as_os_str(),
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            if !self.identity.matches(&fd_fs::fstat(&socket)?) {
                return Err(io::Error::other("LocalAPI socket changed"));
            }
            fd_fs::chmod(proc_fd_path(&socket), mode)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            if !self
                .identity
                .matches(&socket_stat(&self.directory, &self.name)?)
            {
                return Err(io::Error::other("LocalAPI socket changed"));
            }
            // No untrusted user can rename any component in the checked chain.
            fd_fs::chmod(&self.path, mode)?;
        }
        Ok(())
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if socket_stat(&self.directory, &self.name).is_ok_and(|stat| self.identity.matches(&stat))
            && let Err(error) =
                fd_fs::unlinkat(self.directory.fd(), self.name.as_os_str(), AtFlags::empty())
        {
            tracing::warn!(path = %self.path.display(), %error, "failed to remove LocalAPI socket");
        }
    }
}

struct OperatorSocket {
    guard: SocketGuard,
    owner: u32,
    separate: bool,
}

impl OperatorSocket {
    fn mode(&self, operator: Option<u32>) -> Result<u32, String> {
        socket_mode(self.owner, self.publicly_traversable(), operator)
    }
}

impl OperatorTransportPolicy for OperatorSocket {
    fn publicly_traversable(&self) -> bool {
        self.separate && self.guard.directory.publicly_traversable()
    }

    fn validate_operator(&self, operator: Option<u32>) -> Result<(), String> {
        self.mode(operator).map(|_| ())
    }

    fn update_permissions(&self, operator: Option<u32>) -> Result<(), String> {
        self.guard.chmod(self.mode(operator)?).map_err(|error| {
            format!(
                "cannot secure socket {}: {error}",
                self.guard.path.display()
            )
        })
    }
}

fn authenticate_peer(
    stream: &UnixStream,
    owner: u32,
    operator: Option<&str>,
    traversable: bool,
) -> Result<LocalApiConnectionContext, FrameFault> {
    let cred = stream.peer_cred()?;
    let denied = || FrameFault::UnauthorizedClient("invalid LocalAPI socket peer".into());
    let pid = cred.pid().ok_or_else(denied)?;
    let operator = operator.and_then(|id| id.parse().ok());
    let tier = access_tier(cred.uid(), owner, operator, traversable).ok_or_else(denied)?;
    Ok(LocalApiConnectionContext {
        tier,
        caller_id: format!("uid:{}:pid:{pid}", cred.uid()),
        transport_label: "unix-uds".to_owned(),
    })
}

async fn authenticate_uid(
    server: &LocalApiServer,
    uid: u32,
    owner: u32,
) -> Option<(LocalApiAccessTier, CancellationToken)> {
    let (operator, epoch) = server.unix_operator().await;
    let traversable = server.unix_socket_publicly_traversable();
    Some((access_tier(uid, owner, operator, traversable)?, epoch))
}

struct BoundSocket {
    // Drop the listener before the guard unlinks its socket.
    listener: UnixListener,
    guard: SocketGuard,
}

async fn bind_socket(
    path: &Path,
    directory: PinnedDirectory,
    owner: u32,
) -> Result<BoundSocket, String> {
    std::os::unix::net::SocketAddr::from_pathname(path)
        .map_err(|error| format!("invalid LocalAPI socket path {}: {error}", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| "socket path has no file name".to_owned())?;
    let mut lock_name = name.to_os_string();
    lock_name.push(".lock");
    let lock = (|| -> io::Result<File> {
        let fd = fd_fs::openat(
            directory.fd(),
            lock_name.as_os_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        let stat = fd_fs::fstat(&fd)?;
        if stat.st_uid != owner
            || stat.st_nlink != 1
            || stat.st_mode & 0o022 != 0
            || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        {
            return Err(io::Error::other("unsafe LocalAPI socket lock file"));
        }
        let file = File::from(fd);
        file.try_lock()
            .map_err(|error| io::Error::other(format!("socket lock is unavailable: {error}")))?;
        Ok(file)
    })()
    .map_err(|error| format!("cannot lock LocalAPI socket {}: {error}", path.display()))?;

    #[cfg(target_os = "linux")]
    let bound_path = proc_fd_path(directory.fd()).join(name);
    #[cfg(not(target_os = "linux"))]
    let bound_path = path.to_owned();
    match socket_stat(&directory, name) {
        Ok(stat) => {
            let identity = SocketIdentity::of(&stat)
                .ok_or_else(|| format!("refusing to replace non-socket path {}", path.display()))?;
            match timeout(PROBE_TIMEOUT, UnixStream::connect(&bound_path)).await {
                Ok(Ok(_)) => {
                    return Err(format!(
                        "another miocube daemon is already listening on {}",
                        path.display()
                    ));
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    if !socket_stat(&directory, name).is_ok_and(|stat| identity.matches(&stat)) {
                        return Err(format!(
                            "socket changed during stale check: {}",
                            path.display()
                        ));
                    }
                    fd_fs::unlinkat(directory.fd(), name, AtFlags::empty()).map_err(|e| {
                        format!("cannot remove stale socket {}: {e}", path.display())
                    })?;
                }
                Ok(Err(error)) => {
                    return Err(format!("cannot probe socket {}: {error}", path.display()));
                }
                Err(_) => return Err(format!("timed out probing socket {}", path.display())),
            }
        }
        Err(Errno::NOENT) => {}
        Err(error) => return Err(format!("cannot inspect socket {}: {error}", path.display())),
    }
    let listener = UnixListener::bind(&bound_path)
        .map_err(|e| format!("cannot bind socket {}: {e}", path.display()))?;
    let identity = socket_stat(&directory, name)
        .ok()
        .and_then(|stat| SocketIdentity::of(&stat))
        .ok_or_else(|| format!("cannot identify bound socket {}", path.display()))?;
    let bound = BoundSocket {
        listener,
        guard: SocketGuard {
            path: path.to_owned(),
            name: name.to_owned(),
            identity,
            directory,
            _lock: lock,
        },
    };
    bound
        .guard
        .chmod(0o600)
        .map_err(|e| format!("cannot secure socket {}: {e}", path.display()))?;
    Ok(bound)
}

pub async fn run_unix_daemon(
    config: UnixDaemonConfig,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let owner = effective_uid();
    let parent = config
        .socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "socket path must have a parent directory".to_owned())?;
    let separate = socket_parent_is_separate(&config.data_dir, parent)?;
    let _data = PinnedDirectory::open(&config.data_dir, owner, DirectoryPolicy::Private)?;
    let directory = PinnedDirectory::open(
        parent,
        owner,
        DirectoryPolicy::SocketParent {
            public_if_created: separate,
        },
    )?;
    let _lease = HostLease::acquire(&config.data_dir).map_err(|e| {
        format!(
            "cannot acquire daemon lock for {}: {e}",
            config.data_dir.display()
        )
    })?;
    let selected = resolve_node_directory(&config.data_dir).map_err(|e| e.to_string())?;
    let node_dir = selected.path();
    let _node_lease = if node_dir != config.data_dir.as_path() {
        Some(HostLease::acquire(node_dir).map_err(|e| {
            format!(
                "cannot acquire node host lock for {}: {e}",
                node_dir.display()
            )
        })?)
    } else {
        None
    };
    // Check again under both leases; never follow a change of identity path.
    let store = LeasedNode(node_dir.to_owned());
    let saved = matches!(
        store.inspect(&config.data_dir).map_err(|e| e.to_string())?,
        NodeDirectory::Existing { .. }
    );
    // The active store may be a migration target. Keep the profile lease and
    // LocalAPI store rooted at node_dir for reopen and offline operations.
    let active = crate::native_migration::active_node_directory(node_dir)
        .map_err(|e| format!("cannot resolve migration in {}: {e}", node_dir.display()))?;
    let paused = crate::native_node_replacement::replacement_paused(&active).map_err(|e| {
        format!(
            "cannot inspect replacement source in {}: {e}",
            active.display()
        )
    })?;
    let operator = config.operator_uid.map(|uid| uid.to_string());
    let bound = bind_socket(&config.socket_path, directory, owner).await?;
    let server = if paused {
        LocalApiServer::new_down(config.data_dir, operator, LeaseRegistry::new())
    } else if saved {
        let client = NativeClient::open(node_dir, Ipv4Addr::UNSPECIFIED)
            .await
            .map_err(|e| {
                format!(
                    "cannot open existing node in {} (check its lock and persisted state): {e}",
                    node_dir.display()
                )
            })?;
        LocalApiServer::with_client(
            Arc::new(client),
            config.data_dir,
            LocalApiHostMode::UnixDaemon,
            operator,
            LeaseRegistry::new(),
        )
    } else {
        LocalApiServer::unconfigured(
            config.data_dir,
            LocalApiHostMode::UnixDaemon,
            operator,
            LeaseRegistry::new(),
        )
    };
    let BoundSocket { listener, guard } = bound;
    let socket = OperatorSocket {
        guard,
        owner,
        separate,
    };
    let (operator, _) = server.unix_operator().await;
    let permissions = socket.update_permissions(operator);
    let server = Arc::new(server.with_unix_transport(store, socket));
    if let Err(error) = permissions {
        drop(listener);
        server.shutdown().await;
        return Err(error);
    }
    if saved && !paused {
        server.start_saved_generation().await;
    }
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    #[cfg(target_os = "linux")]
    let desktop = Arc::new(Semaphore::new(1));
    let connection_shutdown = CancellationToken::new();
    let mut tasks = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = shutdown.cancelled() => break Ok(()),
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => break Err(format!("LocalAPI accept failed: {error}")),
                };
                let cred = match stream.peer_cred() { Ok(cred) => cred, Err(_) => continue };
                let Some((tier, epoch)) = authenticate_uid(&server, cred.uid(), owner).await else { continue };
                if cred.pid().is_none() { continue; }
                let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
                let server = server.clone();
                let cancel = connection_shutdown.child_token();
                #[cfg(target_os = "linux")]
                let desktop = desktop.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    #[cfg(target_os = "linux")]
                    {
                        let private = tokio::select! {
                            _ = cancel.cancelled() => return,
                            _ = epoch.cancelled(), if tier == LocalApiAccessTier::Operator => return,
                            result = private_notifications::is_private(&stream) => match result {
                                Ok(private) => private,
                                Err(_) => return,
                            },
                        };
                        if private {
                            // Never feed private bytes or errors to the LocalAPI decoder/log.
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {}
                                _ = epoch.cancelled() => {}
                                _ = private_notifications::serve(&server, stream, &desktop) => {}
                            }
                            return;
                        }
                    }
                    let operator_epoch = (tier == LocalApiAccessTier::Operator).then_some(epoch);
                    let authenticate = |stream: &UnixStream, operator: Option<&str>| {
                        authenticate_peer(stream, owner, operator, server.unix_socket_publicly_traversable())
                    };
                    if let Err(error) = server.serve_authenticated_stream(stream, authenticate, cancel, operator_epoch).await {
                        tracing::debug!(%error, "LocalAPI connection closed");
                    }
                });
            }
        }
    };
    drop(listener);
    server.stop_accepting_lifecycle_work();
    connection_shutdown.cancel();
    if timeout(DRAIN_TIMEOUT, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    server.shutdown().await;
    result
}

/// Connects to the daemon from a Tokio runtime with I/O enabled.
pub async fn connect_unix_socket(socket_path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(socket_path).await
}

#[cfg(feature = "miocube-test-hooks")]
#[doc(hidden)]
pub fn test_fail_directory_sync(path: &Path) -> impl Drop {
    crate::native_files::faults::Fault::DirectorySync.inject(path)
}

#[cfg(test)]
pub(crate) use tests::wait_for_socket;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_api::{
        connect_and_call,
        tests::{DAMAGED_FLAT_STATE, assert_damaged_state_unchanged, onboarding_requests},
    };
    use miocube_types::host_ipc::{
        ConfigEdit, LocalApiErrorCode, LocalApiPendingAction, LocalApiRequest, LocalApiResponse,
        LocalApiStage,
    };
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
    use tokio::io::AsyncReadExt as _;

    const PUBLIC_IF_CREATED: DirectoryPolicy = DirectoryPolicy::SocketParent {
        public_if_created: true,
    };

    async fn bind_test_socket(path: &Path) -> Result<BoundSocket, String> {
        let owner = effective_uid();
        let directory = PinnedDirectory::open(path.parent().unwrap(), owner, PUBLIC_IF_CREATED)?;
        bind_socket(path, directory, owner).await
    }

    #[test]
    fn peer_tiers_prioritize_root_and_owner() {
        assert_eq!(
            access_tier(0, 1000, Some(2000), false),
            Some(LocalApiAccessTier::Admin)
        );
        assert_eq!(
            access_tier(1000, 1000, Some(1000), false),
            Some(LocalApiAccessTier::Admin)
        );
        assert_eq!(
            access_tier(2000, 1000, Some(2000), true),
            Some(LocalApiAccessTier::Operator)
        );
        assert_eq!(access_tier(2000, 1000, Some(2000), false), None);
        assert_eq!(access_tier(3000, 1000, Some(2000), false), None);
        assert_eq!(
            access_tier(3000, 1000, Some(2000), true),
            cfg!(target_os = "linux").then_some(LocalApiAccessTier::ReadOnly),
        );
    }

    #[test]
    fn private_directories_reject_writable_paths_and_links() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("node");
        PinnedDirectory::open(&directory, effective_uid(), DirectoryPolicy::Private).unwrap();
        assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o720)).unwrap();
        assert!(
            PinnedDirectory::open(&directory, effective_uid(), DirectoryPolicy::Private).is_err()
        );
        let link = temp.path().join("link");
        symlink(&directory, &link).unwrap();
        assert!(PinnedDirectory::open(&link, effective_uid(), DirectoryPolicy::Private).is_err());
    }

    #[test]
    fn runtime_directory_policy_keeps_node_state_private() {
        let temp = tempfile::tempdir().unwrap();
        let owner = effective_uid();
        let data = temp.path().join("data");
        let run = temp.path().join("run");
        PinnedDirectory::open(&data, owner, DirectoryPolicy::Private).unwrap();
        PinnedDirectory::open(&run, owner, PUBLIC_IF_CREATED).unwrap();
        assert_eq!(fs::metadata(&data).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&run).unwrap().mode() & 0o777, 0o755);
        assert!(!socket_parent_is_separate(&data, &data.join("sockets")).unwrap());
        assert!(socket_parent_is_separate(&data, &run).unwrap());
        let operator = if owner == 1000 { 1001 } else { 1000 };
        assert!(socket_mode(owner, false, Some(operator)).is_err());
        assert_eq!(socket_mode(owner, true, Some(operator)).unwrap(), 0o666);
        let public_mode = if cfg!(target_os = "linux") {
            0o666
        } else {
            0o600
        };
        assert_eq!(socket_mode(owner, true, Some(owner)).unwrap(), public_mode);
        assert_eq!(socket_mode(owner, true, None).unwrap(), public_mode);
        assert_eq!(socket_mode(owner, false, None).unwrap(), 0o600);
        fs::set_permissions(&run, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(PinnedDirectory::open(&run, owner, PUBLIC_IF_CREATED).is_err());
        let link = temp.path().join("runtime-link");
        symlink(&run, &link).unwrap();
        assert!(PinnedDirectory::open(&link, owner, PUBLIC_IF_CREATED).is_err());
    }

    #[test]
    fn rejects_replaceable_ancestors_and_never_widens_existing_socket_parents() {
        let temp = tempfile::tempdir().unwrap();
        let owner = effective_uid();
        let ancestor = temp.path().join("ancestor");
        let parent = ancestor.join("runtime");
        fs::create_dir_all(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(PinnedDirectory::open(&parent, owner, PUBLIC_IF_CREATED).is_err());
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o1777)).unwrap();
        let directory = PinnedDirectory::open(&parent, owner, PUBLIC_IF_CREATED).unwrap();
        assert!(!directory.publicly_traversable());
        assert_eq!(fs::metadata(&parent).unwrap().mode() & 0o777, 0o700);
        let link = ancestor.join("link");
        symlink(&parent, &link).unwrap();
        assert!(PinnedDirectory::open(&link, owner, PUBLIC_IF_CREATED).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bind_and_cleanup_keep_using_the_pinned_runtime_directory() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("run");
        let moved = temp.path().join("moved");
        let replacement = temp.path().join("replacement");
        let uid = effective_uid();
        let directory = PinnedDirectory::open(&parent, uid, PUBLIC_IF_CREATED).unwrap();
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("api.sock"), b"keep").unwrap();
        symlink(&replacement, &parent).unwrap();
        let bound = bind_socket(&parent.join("api.sock"), directory, uid)
            .await
            .unwrap();
        assert!(UnixStream::connect(moved.join("api.sock")).await.is_ok());
        drop(bound);
        assert!(!moved.join("api.sock").exists());
        assert_eq!(fs::read(parent.join("api.sock")).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn cross_uid_operator_cannot_use_an_existing_private_socket_parent() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("runtime");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = parent.join("api.sock");
        let err = run_unix_daemon(
            UnixDaemonConfig {
                data_dir: temp.path().join("data"),
                socket_path: socket_path.clone(),
                operator_uid: Some(if effective_uid() == 1000 { 1001 } else { 1000 }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("traversable, dedicated socket directory"));
        assert!(!socket_path.exists());
        assert_eq!(fs::metadata(parent).unwrap().mode() & 0o777, 0o700);
    }

    #[tokio::test]
    async fn changing_operator_reloads_peer_policy_and_socket_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let owner = effective_uid();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let old = if owner == 1000 { 1001 } else { 1000 };
        let new = if owner == 1002 { 1003 } else { 1002 };
        let data = temp.path().join("data");
        let run = temp.path().join("run");
        PinnedDirectory::open(&data, owner, DirectoryPolicy::Private).unwrap();
        PinnedDirectory::open(&run, owner, PUBLIC_IF_CREATED).unwrap();
        let path = run.join("api.sock");
        let BoundSocket { listener, guard } = bind_test_socket(&path).await.unwrap();
        let socket = OperatorSocket {
            guard,
            owner,
            separate: true,
        };
        socket.update_permissions(Some(old)).unwrap();
        let server = LocalApiServer::unconfigured(
            data.clone(),
            LocalApiHostMode::UnixDaemon,
            Some(old.to_string()),
            LeaseRegistry::new(),
        )
        .with_unix_transport(LeasedNode(data.join("node")), socket);

        let _caller = UnixStream::connect(&path).await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let uid = accepted.peer_cred().unwrap().uid();
        assert_eq!(uid, owner);
        let (tier, _) = authenticate_uid(&server, uid, owner).await.unwrap();
        let (operator, epoch) = authenticate_uid(&server, old, owner).await.unwrap();
        assert_eq!(operator, LocalApiAccessTier::Operator);
        let ordinary = cfg!(target_os = "linux").then_some(LocalApiAccessTier::ReadOnly);
        assert_eq!(
            authenticate_uid(&server, new, owner)
                .await
                .map(|(tier, _)| tier),
            ordinary
        );
        let context = authenticate_peer(
            &accepted,
            owner,
            Some(&old.to_string()),
            server.unix_socket_publicly_traversable(),
        )
        .unwrap();
        assert_eq!(context.tier, tier);
        assert_eq!(context.tier, LocalApiAccessTier::Admin);
        assert_eq!(
            context.caller_id,
            format!("uid:{uid}:pid:{}", std::process::id())
        );
        let (mut idle_operator, operator_transport) = UnixStream::pair().unwrap();
        let operator_session = tokio::spawn({
            let server = server.clone();
            let epoch = epoch.clone();
            async move {
                server
                    .serve_authenticated_stream(
                        operator_transport,
                        |_, _| {
                            Ok(LocalApiConnectionContext {
                                tier: LocalApiAccessTier::Operator,
                                caller_id: format!("uid:{old}:pid:1"),
                                transport_label: "unix-uds".to_owned(),
                            })
                        },
                        CancellationToken::new(),
                        Some(epoch),
                    )
                    .await
                    .unwrap();
            }
        });
        let pong = connect_and_call(&mut idle_operator, LocalApiRequest::Ping { seq: 1 })
            .await
            .unwrap();
        assert!(matches!(pong, LocalApiResponse::Pong { seq: 1 }));
        let set_operator = |uid: u32| {
            LocalApiRequest::SetConfig(ConfigEdit::SetOperator {
                operator: uid.to_string(),
            })
        };
        let clear_operator = LocalApiRequest::SetConfig(ConfigEdit::ClearOperator {});
        for (request, requested) in [
            (clear_operator.clone(), None),
            (set_operator(new), Some(new)),
        ] {
            assert!(matches!(
                server.handle_request(&context, request).await,
                LocalApiResponse::Ok
            ));
            assert!(epoch.is_cancelled());
            assert_eq!(
                authenticate_uid(&server, old, owner)
                    .await
                    .map(|(tier, _)| tier),
                ordinary
            );
            assert_eq!(
                authenticate_uid(&server, new, owner)
                    .await
                    .map(|(tier, _)| tier),
                requested.map(|_| LocalApiAccessTier::Operator).or(ordinary),
            );
            assert_eq!(
                fs::metadata(&path).unwrap().mode() & 0o777,
                if requested.is_some() || cfg!(target_os = "linux") {
                    0o666
                } else {
                    0o600
                },
            );
            assert_eq!(
                LocalApiServer::load_operator(&data).unwrap(),
                Some(requested.map(|uid| uid.to_string())),
            );
        }

        assert_eq!(
            timeout(Duration::from_secs(1), idle_operator.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        operator_session.await.unwrap();

        let private_path = data.join("private.sock");
        let BoundSocket {
            listener: _private_listener,
            guard,
        } = bind_test_socket(&private_path).await.unwrap();
        let private = LocalApiServer::unconfigured(
            data.clone(),
            LocalApiHostMode::UnixDaemon,
            None,
            LeaseRegistry::new(),
        )
        .with_unix_transport(
            LeasedNode(data.join("node")),
            OperatorSocket {
                guard,
                owner,
                separate: false,
            },
        );
        assert!(matches!(
            private.handle_request(&context, set_operator(old)).await,
            LocalApiResponse::Error {
                code: LocalApiErrorCode::InvalidArgument,
                ..
            }
        ));
        assert_eq!(
            LocalApiServer::load_operator(&data).unwrap(),
            Some(Some(new.to_string()))
        );
        assert_eq!(fs::metadata(&private_path).unwrap().mode() & 0o777, 0o600);

        // Validation succeeds, but the socket vanishes before chmod.
        fs::remove_file(private_path).unwrap();
        assert!(matches!(
            private.handle_request(&context, clear_operator).await,
            LocalApiResponse::Error {
                code: LocalApiErrorCode::Internal,
                message,
            } if message == "operator saved, but socket permissions could not be updated"
        ));
        assert_eq!(LocalApiServer::load_operator(&data).unwrap(), Some(None));
        assert_eq!(private.unix_operator().await.0, None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_uid_on_public_socket_can_diagnose_but_cannot_manage() {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let owner = effective_uid();
        let operator = if owner == 1000 { 1001 } else { 1000 };
        let ordinary = if owner == 2000 { 2001 } else { 2000 };
        let data = temp.path().join("data");
        PinnedDirectory::open(&data, owner, DirectoryPolicy::Private).unwrap();
        let node_dir = data.join("node");
        let native = NativeClient::create_with_resources(
            &node_dir,
            Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig::with_defaults(crate::resources::ResourceTable {
                revision: 1,
                resources: Vec::new(),
            }),
        )
        .await
        .unwrap();
        let path = temp.path().join("run/api.sock");
        let BoundSocket { listener, guard } = bind_test_socket(&path).await.unwrap();
        let socket = OperatorSocket {
            guard,
            owner,
            separate: true,
        };
        socket.update_permissions(Some(operator)).unwrap();
        let server = LocalApiServer::with_client(
            Arc::new(native),
            data.clone(),
            LocalApiHostMode::UnixDaemon,
            Some(operator.to_string()),
            LeaseRegistry::new(),
        )
        .with_unix_transport(LeasedNode(node_dir), socket);
        assert_eq!(fs::metadata(data).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o666);

        // Supply a synthetic peer UID to test the credential-to-tier mapping
        // without requiring root or a second local OS account.
        let (tier, _) = authenticate_uid(&server, ordinary, owner).await.unwrap();
        let mut caller = UnixStream::connect(&path).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let context = LocalApiConnectionContext {
            tier,
            caller_id: format!("uid:{ordinary}:pid:1"),
            transport_label: "unix-uds".to_owned(),
        };
        let session = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .serve_authenticated_stream(
                        stream,
                        |_, _| Ok(context.clone()),
                        CancellationToken::new(),
                        None,
                    )
                    .await
                    .unwrap();
            }
        });
        assert!(matches!(
            connect_and_call(&mut caller, LocalApiRequest::Status).await.unwrap(),
            LocalApiResponse::Status { snapshot }
                if snapshot.access_tier == LocalApiAccessTier::ReadOnly && snapshot.operator.is_none()
        ));
        assert!(matches!(
            connect_and_call(&mut caller, LocalApiRequest::Peers).await.unwrap(),
            LocalApiResponse::Peers { peers } if peers.is_empty()
        ));
        assert!(matches!(
            connect_and_call(&mut caller, LocalApiRequest::Ping { seq: 9 })
                .await
                .unwrap(),
            LocalApiResponse::Pong { seq: 9 }
        ));
        assert!(matches!(
            connect_and_call(&mut caller, LocalApiRequest::Netcheck).await.unwrap(),
            LocalApiResponse::Netcheck { report } if report.diagnostics_redacted
                && report.ipv4.iter().chain(&report.ipv6).all(|endpoint| endpoint.address.port() == 0)
        ));
        assert!(matches!(
            connect_and_call(&mut caller, LocalApiRequest::VirtualNetworkStatus).await.unwrap(),
            LocalApiResponse::VirtualNetworkStatus { status } if !status.can_manage_local && !status.can_manage_pool
        ));
        assert!(matches!(
            connect_and_call(
                &mut caller,
                LocalApiRequest::VirtualNetworkAcl { provider: None }
            )
            .await
            .unwrap(),
            LocalApiResponse::VirtualNetworkAcl { .. }
        ));
        for request in [
            LocalApiRequest::SetVirtualNetworkEnabled { enabled: true },
            LocalApiRequest::Down,
            LocalApiRequest::AclGet,
            LocalApiRequest::HostLocalAcl,
            LocalApiRequest::ProviderRules,
            LocalApiRequest::PairCurrent,
            LocalApiRequest::ServeAdd {
                target: "127.0.0.1:8080".to_owned(),
                label: None,
                allowed_peers: Vec::new(),
            },
        ] {
            assert!(matches!(
                connect_and_call(&mut caller, request).await.unwrap(),
                LocalApiResponse::Error {
                    code: LocalApiErrorCode::PermissionDenied,
                    ..
                }
            ));
        }
        drop(caller);
        session.await.unwrap();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn stale_live_and_non_socket_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("api.sock");
        let stale = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(stale);
        let BoundSocket {
            listener: live,
            guard,
        } = bind_test_socket(&path).await.unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let error = bind_test_socket(&path).await.err().unwrap();
        assert!(error.contains("socket lock is unavailable"));
        assert!(UnixStream::connect(&path).await.is_ok());
        drop(live);
        drop(guard);
        assert!(!path.exists());

        fs::write(&path, b"keep").unwrap();
        assert!(bind_test_socket(&path).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
        let target = temp.path().join("target");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, &path).unwrap();
        assert!(bind_test_socket(&path).await.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn shutdown_guard_does_not_remove_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("api.sock");
        let BoundSocket { listener, guard } = bind_test_socket(&path).await.unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        drop(listener);
        drop(guard);
        assert_eq!(fs::read(path).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn damaged_flat_state_prevents_daemon_startup() {
        for &marker in DAMAGED_FLAT_STATE {
            let temp = tempfile::tempdir().unwrap();
            let data = temp.path().join("data");
            fs::DirBuilder::new().mode(0o700).create(&data).unwrap();
            fs::write(data.join(marker), b"corrupt").unwrap();
            let socket = temp.path().join("run/api.sock");
            let config = UnixDaemonConfig {
                data_dir: data.clone(),
                socket_path: socket.clone(),
                operator_uid: None,
            };
            let error = timeout(
                Duration::from_secs(5),
                run_unix_daemon(config, CancellationToken::new()),
            )
            .await
            .expect("daemon accepted a damaged node")
            .unwrap_err();
            assert!(
                error.contains("cannot open existing node"),
                "{marker}: {error}"
            );
            assert!(error.contains(&data.display().to_string()));
            assert!(!socket.exists());
            assert_damaged_state_unchanged(&data, marker);
        }
    }

    #[tokio::test]
    async fn uds_onboarding_cannot_bypass_flat_state_appearing_after_startup() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let socket_path = temp.path().join("run/api.sock");
        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(
            UnixDaemonConfig {
                data_dir: data_dir.clone(),
                socket_path: socket_path.clone(),
                operator_uid: None,
            },
            shutdown.clone(),
        ));
        let mut caller = wait_for_socket(&socket_path).await;
        assert!(HostLease::acquire(&data_dir).is_err());
        assert!(HostLease::acquire(data_dir.join("node")).is_err());
        let requests = onboarding_requests().await;
        for &marker in DAMAGED_FLAT_STATE {
            let path = data_dir.join(marker);
            fs::write(&path, b"corrupt").unwrap();
            for request in requests.clone() {
                // A different path cannot be opened under the original node lease.
                assert!(
                    matches!(
                        connect_and_call(&mut caller, request).await.unwrap(),
                        LocalApiResponse::Error {
                            code: LocalApiErrorCode::Internal,
                            ..
                        }
                    ),
                    "{marker}"
                );
            }
            assert_damaged_state_unchanged(&data_dir, marker);
            fs::remove_file(path).unwrap();
        }
        drop(caller);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn existing_empty_node_directory_has_explicit_remediation() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        fs::create_dir_all(data_dir.join("node")).unwrap();
        let socket_path = temp.path().join("run").join("api.sock");
        let err = run_unix_daemon(
            UnixDaemonConfig {
                data_dir,
                socket_path: socket_path.clone(),
                operator_uid: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("remove the empty node directory"));
        assert!(!socket_path.exists());
    }

    pub(super) async fn ready_node(path: &Path) -> NativeClient {
        let client = NativeClient::create_with_resources(
            path,
            Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig::with_defaults(crate::resources::ResourceTable {
                revision: 2,
                resources: Vec::new(),
            }),
        )
        .await
        .unwrap();
        client
            .export_recovery_card(Some("test-passphrase"))
            .await
            .unwrap();
        client.acknowledge_recovery_saved().await.unwrap();
        client
    }

    fn daemon_config(data: &Path) -> UnixDaemonConfig {
        UnixDaemonConfig {
            data_dir: data.to_owned(),
            socket_path: data.parent().unwrap().join("run/api.sock"),
            operator_uid: None,
        }
    }

    async fn assert_startup(data: &Path, profile: &Path, stage: LocalApiStage) {
        let config = daemon_config(data);
        let socket_path = config.socket_path.clone();
        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config, shutdown.clone()));
        let mut caller = wait_for_socket(&socket_path).await;
        let status = timeout(
            Duration::from_secs(5),
            connect_and_call(&mut caller, LocalApiRequest::Status),
        )
        .await
        .unwrap()
        .unwrap();
        let LocalApiResponse::Status { snapshot } = status else {
            panic!("expected daemon status");
        };
        assert_eq!(snapshot.stage, stage);
        assert!(HostLease::acquire(profile).is_err());
        if stage == LocalApiStage::Down {
            assert!(matches!(
                connect_and_call(&mut caller, LocalApiRequest::Up)
                    .await
                    .unwrap(),
                LocalApiResponse::Error {
                    code: LocalApiErrorCode::Internal,
                    ..
                }
            ));
        }
        drop(caller);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    async fn assert_startup_error(data: &Path, expected: &str) {
        let config = daemon_config(data);
        let error = timeout(
            Duration::from_secs(5),
            run_unix_daemon(config.clone(), CancellationToken::new()),
        )
        .await
        .expect("daemon accepted damaged state")
        .unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(!config.socket_path.exists());
    }

    #[tokio::test]
    async fn flat_and_nested_daemons_reconcile_pause_failures_before_replying() {
        use crate::native_files::faults::Fault;
        use miocube_types::host_ipc::ArchiveOperation;

        async fn assert_stage(caller: &mut UnixStream, expected: LocalApiStage) {
            let LocalApiResponse::Status { snapshot } =
                connect_and_call(caller, LocalApiRequest::Status)
                    .await
                    .unwrap()
            else {
                panic!("expected daemon status");
            };
            assert_eq!(snapshot.access_tier, LocalApiAccessTier::Admin);
            assert_eq!(snapshot.stage, expected);
        }

        let export = || LocalApiRequest::OpenArchive {
            operation: ArchiveOperation::ReplacementExport,
            passphrase: "test-passphrase".to_owned().into(),
        };
        for nested in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let data = temp.path().join("data");
            let profile = if nested {
                fs::create_dir(&data).unwrap();
                data.join("node")
            } else {
                data.clone()
            };
            ready_node(&profile).await.close().await.unwrap();
            let config = daemon_config(&data);
            let shutdown = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
            let mut caller = wait_for_socket(&config.socket_path).await;
            assert_stage(&mut caller, LocalApiStage::Running).await;
            let marker = profile.join("replacement.source");
            let before = Fault::Publish.inject(&marker);
            assert!(matches!(
                connect_and_call(&mut caller, export()).await.unwrap(),
                LocalApiResponse::Error {
                    code: LocalApiErrorCode::Conflict,
                    ..
                }
            ));
            assert!(!marker.try_exists().unwrap());
            assert_stage(&mut caller, LocalApiStage::Running).await;
            drop(before);

            let flush = Fault::DirectorySync.inject(&profile);
            let unreadable = nested.then(|| Fault::ReadPause.inject(&marker));
            let failure = connect_and_call(&mut caller, export()).await.unwrap();
            let diagnostic = if nested {
                "could not verify the replacement source pause"
            } else {
                "durability could not be confirmed"
            };
            assert!(
                matches!(
                    failure,
                    LocalApiResponse::Error { code: LocalApiErrorCode::Internal, ref message }
                        if message.contains(diagnostic)
                ),
                "{failure:?}"
            );
            let pause = fs::read(&marker).unwrap();
            assert_stage(&mut caller, LocalApiStage::Down).await;
            drop(flush);
            if nested {
                // Directory sync is healthy again, but the marker still cannot be read.
                assert!(matches!(
                    connect_and_call(&mut caller, export()).await.unwrap(),
                    LocalApiResponse::Error {
                        code: LocalApiErrorCode::Internal,
                        ..
                    }
                ));
                assert_stage(&mut caller, LocalApiStage::Down).await;
            }
            drop(unreadable);
            drop(caller);
            shutdown.cancel();
            daemon.await.unwrap().unwrap();
            assert_startup(&data, &profile, LocalApiStage::Down).await;
            assert_eq!(fs::read(&marker).unwrap(), pause);

            // No archive was delivered. A fresh daemon can inspect and
            // explicitly abort this package without opening its identity.
            use miocube_types::host_ipc::{
                LocalApiAdminAction as Action, LocalApiAdminResult as ResultDto,
                LocalApiReplacementStatus as Status,
            };
            let shutdown = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
            let mut caller = wait_for_socket(&config.socket_path).await;
            let admin = |action| LocalApiRequest::AdminAction { action };
            let LocalApiResponse::AdminAction {
                result:
                    ResultDto::ReplacementStatus {
                        replacement: Status::SourcePaused { package_id },
                    },
            } = connect_and_call(&mut caller, admin(Action::ReplacementStatus))
                .await
                .unwrap()
            else {
                panic!("expected the original paused package")
            };
            let abort = Action::AbortReplacement {
                package_id,
                target_not_activated: true,
            };
            assert!(matches!(
                connect_and_call(&mut caller, admin(abort)).await.unwrap(),
                LocalApiResponse::AdminAction {
                    result: ResultDto::ReplacementStatus {
                        replacement: Status::None
                    }
                }
            ));
            assert_stage(&mut caller, LocalApiStage::Down).await;
            assert!(!marker.exists());
            assert!(profile.join("node.key").is_file());
            shutdown.cancel();
            daemon.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn only_a_committed_switch_selects_the_paused_target() {
        use crate::{
            manual_admission::AdmissionStage, native_client::SourceExit,
            native_node_replacement::PauseRejected,
        };

        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir(&data).unwrap();
        let profile = data.join("node");
        let mover = ready_node(&profile).await;
        let destination = ready_node(&temp.path().join("destination")).await;
        let expiry = crate::service_policy::now() + 3600;
        // The destination cannot acknowledge a departure from the old network.
        let code = mover.issue_precode(expiry, Some(1)).await.unwrap();
        let peer = NativeClient::join_with_resources(
            temp.path().join("source-peer"),
            &code,
            Ipv4Addr::LOCALHOST,
            crate::resources::ResourceConfig::load(&profile.join("resources.json")).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            peer.request_admission(&code).await.unwrap(),
            AdmissionStage::Complete
        );
        mover.ping(peer.address()).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !profile.join("member.contacts.json").try_exists().unwrap() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("old member contact was not saved");

        let invite = destination.issue_precode(expiry, Some(1)).await.unwrap();
        let mut changes = mover.state_changes();
        mover.begin_network_migration(&invite).await.unwrap();
        timeout(Duration::from_secs(20), async {
            while !mover.migration_progress().is_some_and(|p| p.switched) {
                changes.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            mover.migration_progress().unwrap().source_exit,
            SourceExit::GenesisConfirmationRequired
        );
        let backup = temp.path().join("backup");
        let error = mover
            .prepare_node_replacement(&backup, "test-passphrase")
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PauseRejected>(),
            Some(PauseRejected::Migration)
        ));
        assert!(!backup.exists());
        let marker = profile.join("migration-target/replacement.source");
        assert!(!marker.exists());

        // Keep the stopped source before its signed Leave. Removing the switch
        // alone after delivery would reopen a removed member, not a running one.
        let pending_data = temp.path().join("pending");
        let pending = pending_data.join("node");
        fs::create_dir_all(&pending).unwrap();
        for entry in fs::read_dir(&profile).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() && entry.file_name() != "migration.switched" {
                fs::copy(entry.path(), pending.join(entry.file_name())).unwrap();
            }
        }

        let mover = NativeClient::open(&profile, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        // A CLI-issued note belongs to the switched issuer, not the leased source.
        let mover = Arc::new(mover);
        let id = mover.status().await.node.node_id;
        mover
            .set_service_rule(
                id,
                crate::service_policy::Service::Files,
                None,
                crate::service_policy::ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let control = LocalApiServer::with_client(
            mover,
            data.clone(),
            LocalApiHostMode::Standalone,
            None,
            LeaseRegistry::new(),
        );
        let admin = LocalApiConnectionContext {
            tier: LocalApiAccessTier::Admin,
            caller_id: "owner".into(),
            transport_label: "in-process".into(),
        };
        let LocalApiResponse::GuestInvitations { outcomes } = control
            .handle_request(
                &admin,
                LocalApiRequest::InviteGuest {
                    alias: Some("Visiting laptop".into()),
                    services: vec!["files".into()],
                    ttl_secs: 300,
                },
            )
            .await
        else {
            panic!("expected a guest invitation batch");
        };
        let [miocube_types::host_ipc::LocalApiGuestOutcome::Issued(issued)] = outcomes.as_slice()
        else {
            panic!("expected one issued guest invitation");
        };
        let note = format!("guest-alias-{}.txt", issued.guest_id);
        assert!(!profile.join(&note).exists());
        assert_eq!(
            fs::read_to_string(profile.join("migration-target").join(note)).unwrap(),
            "Visiting laptop"
        );
        let stopped = control.handle_request(&admin, LocalApiRequest::Down).await;
        assert!(matches!(stopped, LocalApiResponse::Ok), "{stopped:?}");
        control.shutdown().await;

        let mover = Box::pin(NativeClient::open(&profile, Ipv4Addr::LOCALHOST))
            .await
            .unwrap();
        let features =
            crate::local_api::host_features::read_host_features(&mover, false, false).await;
        let guests = features.guests.unwrap();
        let guest = guests
            .iter()
            .find(|guest| guest.id.to_string() == issued.guest_id)
            .unwrap();
        assert_eq!(guest.alias.as_deref(), Some("Visiting laptop"));

        let mut changes = mover.state_changes();
        let confirmed = mover.confirm_migration_source_exit(None).await.unwrap();
        let SourceExit::PendingDelivery { record } = confirmed.source_exit else {
            panic!("expected a signed departure: {confirmed:?}");
        };
        let receipt = SourceExit::Delivered {
            record,
            recipient: peer.status().await.node.node_id,
        };
        timeout(Duration::from_secs(20), async {
            while mover.migration_progress().unwrap().source_exit != receipt {
                changes.changed().await.unwrap();
            }
        })
        .await
        .expect("old member did not acknowledge source exit");
        peer.close().await.unwrap();
        mover
            .prepare_node_replacement(&backup, "test-passphrase")
            .await
            .unwrap();
        destination.close().await.unwrap();
        let pause = fs::read(&marker).unwrap();
        assert!(!profile.join("replacement.source").exists());
        assert_startup(&data, &profile, LocalApiStage::Down).await;

        // A prepared target alone must neither suppress the original runtime
        // nor be activated by its resumed migration worker while paused.
        let target = profile.join("migration-target");
        let pending_target = pending.join("migration-target");
        fs::rename(&target, &pending_target).unwrap();
        assert_startup(&pending_data, &pending, LocalApiStage::Running).await;
        assert!(!pending.join("migration.switched").exists());
        fs::rename(&pending_target, &target).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), pause);

        fs::remove_file(&marker).unwrap();
        symlink("missing", &marker).unwrap();
        assert_startup_error(&data, "unsafe marker").await;
        fs::remove_file(&marker).unwrap();
        fs::write(&marker, pause).unwrap();
        let invitation = profile.join("migration.invitation");
        let saved = fs::read(&invitation).unwrap();
        fs::remove_file(&invitation).unwrap();
        assert_startup_error(&data, "cannot resolve migration").await;
        fs::write(invitation, saved).unwrap();
        fs::remove_file(profile.join("migration.validated")).unwrap();
        assert_startup_error(&data, "cannot resolve migration").await;
    }

    #[tokio::test]
    async fn damaged_markers_cannot_hide_behind_a_pause() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        ready_node(&data)
            .await
            .prepare_node_replacement(temp.path().join("backup"), "test-passphrase")
            .await
            .unwrap();
        let invitation = data.join("migration.invitation");
        fs::create_dir(&invitation).unwrap();
        assert_startup_error(&data, "cannot resolve migration").await;
        fs::remove_dir(&invitation).unwrap();
        let switched = data.join("migration.switched");
        fs::write(&switched, b"invalid").unwrap();
        assert_startup_error(&data, "cannot resolve migration").await;
        fs::remove_file(switched).unwrap();

        let marker = data.join("replacement.source");
        let mut pause: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        pause["package"]["network"]["genesis"] =
            serde_json::json!(p2panda_core::Hash::digest(b"other"));
        fs::write(&marker, serde_json::to_vec(&pause).unwrap()).unwrap();
        assert_startup_error(&data, "paused replacement identity changed").await;
        fs::write(&marker, b"corrupt").unwrap();
        assert_startup_error(&data, "cannot inspect replacement source").await;
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert_startup_error(&data, "unsafe marker").await;
    }

    pub(crate) async fn wait_for_socket(socket_path: &Path) -> UnixStream {
        timeout(Duration::from_secs(5), async {
            loop {
                match connect_unix_socket(socket_path).await {
                    Ok(stream) => break stream,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("daemon did not bind")
    }

    #[tokio::test]
    async fn unconfigured_daemon_matches_direct_and_duplex_dispatch() {
        let temp = tempfile::tempdir().unwrap();
        let config = UnixDaemonConfig {
            data_dir: temp.path().join("data"),
            socket_path: temp.path().join("run").join("api.sock"),
            operator_uid: None,
        };
        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
        let mut stream = wait_for_socket(&config.socket_path).await;
        // The socket authenticates its actual OS peer. Its replies must match
        // both direct dispatch and MCIP on an in-memory connection.
        let reference = LocalApiServer::unconfigured(
            temp.path().join("reference"),
            LocalApiHostMode::UnixDaemon,
            None,
            LeaseRegistry::new(),
        );
        let admin = LocalApiConnectionContext {
            tier: LocalApiAccessTier::Admin,
            caller_id: "owner".into(),
            transport_label: "in-process".into(),
        };
        let (mut client, pipe) = tokio::io::duplex(8192);
        let framed = tokio::spawn({
            let server = reference.clone();
            let caller = admin.clone();
            async move {
                server
                    .serve_stream(pipe, |_| Ok(caller.clone()), CancellationToken::new())
                    .await
            }
        });
        for request in [
            LocalApiRequest::Ping { seq: 42 },
            LocalApiRequest::Status,
            LocalApiRequest::Up,
            LocalApiRequest::Peers,
            LocalApiRequest::Status,
        ] {
            let expected = reference.handle_request(&admin, request.clone()).await;
            match &request {
                LocalApiRequest::Ping { .. } => {
                    assert!(matches!(expected, LocalApiResponse::Pong { seq: 42 }));
                }
                LocalApiRequest::Status => {
                    let LocalApiResponse::Status { snapshot } = &expected else {
                        panic!("expected unconfigured status")
                    };
                    assert_eq!(snapshot.stage, LocalApiStage::Unconfigured);
                    assert_eq!(snapshot.host_mode, LocalApiHostMode::UnixDaemon);
                    assert_eq!(snapshot.access_tier, LocalApiAccessTier::Admin);
                }
                LocalApiRequest::Up | LocalApiRequest::Peers => assert!(matches!(
                    expected,
                    LocalApiResponse::Error {
                        code: LocalApiErrorCode::Unconfigured,
                        ..
                    }
                )),
                _ => unreachable!(),
            }
            let expected = serde_json::to_value(expected).unwrap();
            let (duplex, uds) = timeout(Duration::from_secs(5), async {
                let duplex = connect_and_call(&mut client, request.clone())
                    .await
                    .unwrap();
                let uds = connect_and_call(&mut stream, request).await.unwrap();
                (duplex, uds)
            })
            .await
            .unwrap();
            assert_eq!(serde_json::to_value(duplex).unwrap(), expected);
            assert_eq!(serde_json::to_value(uds).unwrap(), expected);
        }
        drop(client);
        framed.await.unwrap().unwrap();
        reference.shutdown().await;
        drop(stream);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn companion_reconnect_reads_the_same_active_pairing() {
        use crate::invitation_pairing::PairingInfo;

        let temp = tempfile::tempdir().unwrap();
        let config = daemon_config(&temp.path().join("data"));
        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
        let mut cli = wait_for_socket(&config.socket_path).await;
        assert!(matches!(
            connect_and_call(&mut cli, LocalApiRequest::PairCurrent)
                .await
                .unwrap(),
            LocalApiResponse::CurrentPairing { pairing_text: None }
        ));
        let LocalApiResponse::PairingStarted { pairing_text } =
            connect_and_call(&mut cli, LocalApiRequest::PairStart { alias: None })
                .await
                .unwrap()
        else {
            panic!("expected an active pairing");
        };
        let started = PairingInfo::decode(pairing_text.as_str().as_bytes()).unwrap();
        drop(cli);

        let (mut attached, view) = companion::discover(Some(&config.socket_path))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(view.status.stage, LocalApiStage::Pairing);
        let reopened = PairingInfo::decode(view.pairing_text.unwrap().as_str().as_bytes()).unwrap();
        assert_eq!(reopened.session_id(), started.session_id());
        assert!(matches!(
            attached.call(LocalApiRequest::PairCancel).await.unwrap(),
            LocalApiResponse::Ok
        ));
        let cancelled = attached.snapshot().await.unwrap();
        assert_eq!(cancelled.status.stage, LocalApiStage::Unconfigured);
        assert!(cancelled.pairing_text.is_none());
        assert!(matches!(
            attached.call(LocalApiRequest::PairCurrent).await.unwrap(),
            LocalApiResponse::CurrentPairing { pairing_text: None }
        ));
        drop(attached);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn companion_reads_provider_inventory_and_opens_an_ordinary_invitation() {
        use crate::native_client::{ClientInvitation, NativeInvitationExt};
        use miocube_types::host_ipc::{AclService, NodeRunId, PrecodeQuery};

        let temp = tempfile::tempdir().unwrap();
        let config = daemon_config(&temp.path().join("data"));
        PinnedDirectory::open(&config.data_dir, effective_uid(), DirectoryPolicy::Private).unwrap();
        let node_dir = config.data_dir.join("node");
        let client = ready_node(&node_dir).await;
        client.close().await.unwrap();
        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
        drop(wait_for_socket(&config.socket_path).await);
        let (mut attached, view) = companion::discover(Some(&config.socket_path))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(view.status.stage, LocalApiStage::Running);
        assert!(!view.status.has_device_alias);
        assert!(view.serve_rules.unwrap().is_empty());
        assert!(view.forwards.unwrap().is_empty());
        let acl = view.local_acl.unwrap();
        assert_eq!(acl.services.len(), 9);
        assert!(
            acl.services
                .iter()
                .any(|row| row.service == AclService::Files && row.supported)
        );
        // A system name and a user-selected name can have the same text.
        if let Some(system_name) = view.status.display_name {
            use miocube_types::host_ipc::ConfigEdit;
            assert!(matches!(
                attached
                    .call(LocalApiRequest::SetConfig(ConfigEdit::SetAlias {
                        alias: system_name.clone()
                    }))
                    .await
                    .unwrap(),
                LocalApiResponse::Ok
            ));
            let named = attached.snapshot().await.unwrap().status;
            assert_eq!(named.display_name.as_deref(), Some(system_name.as_str()));
            assert!(named.has_device_alias);
            assert!(matches!(
                attached
                    .call(LocalApiRequest::SetConfig(ConfigEdit::UseSystemName {}))
                    .await
                    .unwrap(),
                LocalApiResponse::Ok
            ));
            let named = attached.snapshot().await.unwrap().status;
            assert_eq!(named.display_name.as_deref(), Some(system_name.as_str()));
            assert!(!named.has_device_alias);
        }
        let target = "127.0.0.1:8080";
        assert!(matches!(
            attached
                .call(LocalApiRequest::ServeAdd {
                    target: target.into(),
                    label: None,
                    allowed_peers: Vec::new(),
                })
                .await
                .unwrap(),
            LocalApiResponse::Ok
        ));
        let updated = attached.snapshot().await.unwrap();
        let rules = updated.serve_rules.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].target,
            target.parse::<std::net::SocketAddr>().unwrap()
        );
        assert!(updated.forwards.unwrap().is_empty());

        for _ in 0..2 {
            let LocalApiResponse::Invitation { invitation_text } =
                attached.ordinary_invitation().await.unwrap()
            else {
                panic!("expected an ordinary invitation");
            };
            let invite = ClientInvitation::decode(invitation_text.as_str().as_bytes()).unwrap();
            assert!(invite.code().unwrap().is_none());
        }
        let LocalApiResponse::Invitation { invitation_text } =
            attached.call(LocalApiRequest::InviteOneTime).await.unwrap()
        else {
            panic!("expected a one-time invitation");
        };
        let invite = ClientInvitation::decode(invitation_text.as_str().as_bytes()).unwrap();
        assert!(invite.code().unwrap().is_some());
        drop(attached);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();

        let client = NativeClient::open(&node_dir, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let run_id = NodeRunId([1; 16]);
        let page = crate::local_api::host_features::list_precodes(
            &client,
            run_id,
            PrecodeQuery {
                run_id,
                cursor: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].max_uses, Some(1));
        client.close().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unavailable_receive_directory_does_not_replace_or_stop_the_node() {
        use miocube_types::host_ipc::AclService;

        let temp = tempfile::tempdir().unwrap();
        let config = daemon_config(&temp.path().join("data"));
        PinnedDirectory::open(&config.data_dir, effective_uid(), DirectoryPolicy::Private).unwrap();
        let client = ready_node(&config.data_dir.join("node")).await;
        let node_id = *client.address().id.as_bytes();
        client.close().await.unwrap();
        let receive = config.data_dir.join("received");
        for (setup, active) in [
            ("enable", false),
            ("missing", false),
            ("file", false),
            ("directory", true),
            ("disable_while_unavailable", false),
            ("disabled", false),
        ] {
            match setup {
                "file" | "disable_while_unavailable" => fs::write(&receive, b"preserve").unwrap(),
                "directory" | "disabled" => fs::create_dir(&receive).unwrap(),
                _ => {}
            }
            let shutdown = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
            drop(wait_for_socket(&config.socket_path).await);
            let (mut attached, view) = companion::discover(Some(&config.socket_path))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(view.status.stage, LocalApiStage::Running, "{setup}");
            assert_eq!(*view.status.node_id.unwrap().as_bytes(), node_id);
            let acl = view.local_acl.unwrap();
            let files = acl
                .services
                .iter()
                .find(|row| row.service == AclService::Files)
                .unwrap();
            assert_eq!(files.active, Some(active), "{setup}");
            if setup == "enable" {
                assert!(matches!(
                    attached
                        .call(LocalApiRequest::AclSetService {
                            service: "files".into(),
                            enabled: true
                        })
                        .await
                        .unwrap(),
                    LocalApiResponse::Ok
                ));
            } else if setup == "disable_while_unavailable" {
                assert!(matches!(
                    attached
                        .call(LocalApiRequest::AclSetService {
                            service: "files".into(),
                            enabled: false
                        })
                        .await
                        .unwrap(),
                    LocalApiResponse::Ok
                ));
            }
            drop(attached);
            shutdown.cancel();
            daemon.await.unwrap().unwrap();
            match setup {
                "enable" | "directory" => fs::remove_dir(&receive).unwrap(),
                "file" | "disable_while_unavailable" => {
                    assert_eq!(fs::read(&receive).unwrap(), b"preserve");
                    fs::remove_file(&receive).unwrap();
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn unix_daemon_reopens_the_node_created_by_init_or_join() {
        for request in onboarding_requests().await {
            let temp = tempfile::tempdir().unwrap();
            let config = UnixDaemonConfig {
                data_dir: temp.path().join("data"),
                socket_path: temp.path().join("run/api.sock"),
                operator_uid: None,
            };
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&config.data_dir)
                .unwrap();
            let shutdown = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
            let mut stream = wait_for_socket(&config.socket_path).await;
            let (expected, actions) = match &request {
                LocalApiRequest::Init { .. } => (
                    LocalApiStage::Running,
                    vec![LocalApiPendingAction::RecoveryCardExport],
                ),
                LocalApiRequest::Join { .. } => (LocalApiStage::Contacting, vec![]),
                _ => unreachable!(),
            };
            let initialized = timeout(
                Duration::from_secs(15),
                connect_and_call(&mut stream, request),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(matches!(initialized, LocalApiResponse::Ok));
            let LocalApiResponse::Status { snapshot: created } =
                connect_and_call(&mut stream, LocalApiRequest::Status)
                    .await
                    .unwrap()
            else {
                panic!("expected initialized node status")
            };
            assert!(created.node_id.is_some());
            assert_eq!(created.stage, expected);
            assert_eq!(created.pending_actions, actions);
            assert_eq!(
                fs::metadata(&config.data_dir).unwrap().mode() & 0o777,
                0o700
            );
            let key = config.data_dir.join("node/node.key");
            assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
            assert!(!config.data_dir.join("node.key").exists());
            drop(stream);
            shutdown.cancel();
            daemon.await.unwrap().unwrap();
            assert!(!config.socket_path.exists());

            // A damaged flat remnant must not override a real nested identity.
            if expected == LocalApiStage::Contacting {
                fs::write(config.data_dir.join("network.anchor"), b"flat").unwrap();
            }
            let shutdown = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config.clone(), shutdown.clone()));
            let mut stream = wait_for_socket(&config.socket_path).await;
            let LocalApiResponse::Status { snapshot: reopened } =
                connect_and_call(&mut stream, LocalApiRequest::Status)
                    .await
                    .unwrap()
            else {
                panic!("expected reopened node status")
            };
            assert_eq!(reopened.stage, expected);
            assert_eq!(reopened.pending_actions, actions);
            assert_eq!(reopened.node_id, created.node_id);
            assert_eq!(reopened.display_name.as_deref(), Some("daemon"));
            assert!(reopened.has_device_alias);
            drop(stream);
            shutdown.cancel();
            daemon.await.unwrap().unwrap();
            assert!(!config.socket_path.exists());
        }
    }
}

const SYSTEM: &str = "/run/miocube/localapi.sock";

pub fn runtime_socket() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("miocube/localapi.sock"))
}

pub fn user_data_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|dir| dir.join(".local/share/miocube"))
}

pub fn candidates() -> Vec<PathBuf> {
    runtime_socket()
        .into_iter()
        .chain([PathBuf::from(SYSTEM)])
        .chain(user_data_dir().map(|dir| default_socket_path(&dir)))
        .collect()
}

/// One endpoint selection. Taking a dedicated stream preserves the address,
/// never the socket. An interrupted exchange drops its socket before reuse.
pub struct UnixSession {
    path: PathBuf,
    stream: Option<UnixStream>,
}

impl UnixSession {
    pub async fn connect(explicit: Option<&Path>) -> io::Result<Self> {
        Self::search(explicit)
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no LocalAPI listener found"))
    }

    async fn search(explicit: Option<&Path>) -> io::Result<Option<Self>> {
        let paths = explicit
            .map(|p| vec![p.to_owned()])
            .unwrap_or_else(candidates);
        let mut stale = false;
        for path in paths {
            match timeout(Duration::from_secs(2), connect_unix_socket(&path)).await? {
                Ok(stream) => {
                    return Ok(Some(Self {
                        path,
                        stream: Some(stream),
                    }));
                }
                Err(e)
                    if explicit.is_none()
                        && matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                {
                    stale |= e.kind() == io::ErrorKind::ConnectionRefused
                        || fs::symlink_metadata(&path).is_ok();
                }
                Err(e) => return Err(e),
            }
        }
        if stale {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "managed daemon unavailable",
            ));
        }
        Ok(None)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn stream(&mut self) -> io::Result<UnixStream> {
        match self.stream.take() {
            Some(stream) => Ok(stream),
            None => connect_unix_socket(&self.path).await,
        }
    }

    /// The callback owns event handling. Return Ok only after the complete
    /// response; an error or cancellation never replays the operation.
    pub async fn control<T, E: From<io::Error>>(
        &mut self,
        exchange: impl AsyncFnOnce(&mut UnixStream) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut stream = self.stream().await?;
        let result = exchange(&mut stream).await?;
        self.stream = Some(stream);
        Ok(result)
    }
}

/// Linux desktop adapter over the same authenticated MCIP connection as the CLI.
/// No shared profile reads, second controller or Windows UserControl passthrough.
#[cfg(target_os = "linux")]
pub mod companion {
    use super::*;
    use crate::local_api::connect_and_call;
    use miocube_types::host_ipc::{
        FileTaskStatusDto, LocalAclSnapshot, LocalApiForwardEntryDto, LocalApiRequest as Request,
        LocalApiResponse as Response, LocalApiSecret, LocalApiStage, LocalApiStatusDto,
        ServeRuleSummary,
    };
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    pub use super::candidates;

    #[derive(Debug)]
    pub struct Snapshot {
        pub status: LocalApiStatusDto,
        /// The daemon projects the role, devices and permitted requests together.
        pub membership: Option<miocube_core::membership_view::HostMembership>,
        pub virtual_network: Option<miocube_types::virtual_network::VirtualNetworkStatusDto>,
        /// None is redacted or offline, not an empty task list.
        pub files: Option<Vec<FileTaskStatusDto>>,
        pub forwards: Option<Vec<LocalApiForwardEntryDto>>,
        /// Provider rules are independent of consumer forwarding listeners.
        pub serve_rules: Option<Vec<ServeRuleSummary>>,
        /// Complete matrix when read; None is unavailable or not permitted.
        pub local_acl: Option<LocalAclSnapshot>,
        /// Secret returned only for the current host pairing to an Admin.
        pub pairing_text: Option<LocalApiSecret>,
    }

    pub struct Connection {
        session: UnixSession,
        lifetime: CancellationToken,
        lease: Option<tokio_util::sync::DropGuard>,
    }

    fn service_uid() -> io::Result<u32> {
        let mut buf = vec![0u8; 16384];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                c"miocube".as_ptr(),
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc != 0 || result.is_null() {
            return Err(denied());
        }
        Ok(unsafe { pwd.assume_init() }.pw_uid)
    }

    fn denied() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted LocalAPI endpoint",
        )
    }

    fn verify(path: &Path, uid: u32) -> io::Result<()> {
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(denied());
        }
        let socket = fs::symlink_metadata(path)?;
        if !socket.file_type().is_socket() || socket.uid() != uid {
            return Err(denied());
        }
        let system = path == Path::new(SYSTEM);
        if system && uid != 0 {
            if uid != service_uid()? {
                return Err(denied());
            }
        } else if !system && uid != effective_uid() && uid != 0 {
            return Err(denied());
        }
        for (i, parent) in path.ancestors().skip(1).enumerate() {
            let m = fs::symlink_metadata(parent)?;
            if !m.is_dir()
                || (m.uid() != uid && m.uid() != 0)
                || (m.mode() & 0o022 != 0 && (i == 0 || m.mode() & 0o1000 == 0))
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    /// The caller must remember the selected path. Only an initial, implicit
    /// search may return None. A stopped service is not permission to initialize.
    pub async fn discover(explicit: Option<&Path>) -> io::Result<Option<(Connection, Snapshot)>> {
        if let Some(session) = UnixSession::search(explicit).await? {
            let cred = session.stream.as_ref().ok_or_else(denied)?.peer_cred()?;
            if cred.pid().is_none() {
                return Err(denied());
            }
            verify(session.path(), cred.uid())?;
            let lifetime = CancellationToken::new();
            let mut connection = Connection {
                session,
                lease: Some(lifetime.clone().drop_guard()),
                lifetime,
            };
            let snapshot = connection.snapshot().await?;
            return Ok(Some((connection, snapshot)));
        }
        let mut stale = false;
        let mut units: Vec<_> = [
            "/etc/systemd/system",
            "/run/systemd/system",
            "/usr/lib/systemd/system",
            "/lib/systemd/system",
            "/usr/local/lib/systemd/system",
        ]
        .map(|dir| Path::new(dir).join("miocube.service"))
        .into();
        let mut user_units = vec![
            PathBuf::from("/etc/systemd/user"),
            PathBuf::from("/usr/lib/systemd/user"),
            PathBuf::from("/usr/local/lib/systemd/user"),
        ];
        if let Some(home) = std::env::home_dir() {
            user_units.push(home.join(".config/systemd/user"));
            user_units.push(home.join(".local/lib/systemd/user"));
            user_units.push(home.join(".local/share/systemd/user"));
        }
        for dir in user_units {
            units.push(dir.join("miocube-user.service"));
            units.push(dir.join("miocube.service"));
        }
        for path in units {
            match fs::symlink_metadata(path) {
                Ok(_) => stale = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if stale {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "managed daemon unavailable",
            ));
        }
        Ok(None)
    }

    fn invalid() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "inconsistent Unix daemon snapshot",
        )
    }

    impl Connection {
        pub(crate) async fn notifications(
            &self,
            caps: crate::linux_notifications::Capabilities,
        ) -> io::Result<(
            crate::native_notifications::NotificationBridgeHandle,
            tokio::sync::mpsc::Sender<()>,
        )> {
            let peer = self
                .session
                .stream
                .as_ref()
                .ok_or_else(denied)?
                .peer_cred()?;
            timeout(Duration::from_secs(5), async {
                let stream = connect_unix_socket(self.path()).await?;
                let cred = stream.peer_cred()?;
                if cred.uid() != peer.uid() || cred.pid().is_none() || cred.pid() != peer.pid() {
                    return Err(denied());
                }
                verify(self.path(), cred.uid())?;
                private_notifications::connect(stream, caps, self.lifetime.clone()).await
            })
            .await?
        }

        pub fn path(&self) -> &Path {
            self.session.path()
        }

        // A cancelled read retires the graphical subscription as well. Unlike
        // CLI streams, this adapter must repeat peer verification on reconnect.
        async fn exchange<T>(
            &mut self,
            rpc: impl AsyncFnOnce(&mut UnixStream) -> io::Result<T>,
        ) -> io::Result<T> {
            let lease = self.lease.take().ok_or(io::ErrorKind::NotConnected)?;
            let result = timeout(Duration::from_secs(15), self.session.control(rpc)).await??;
            self.lease = Some(lease);
            Ok(result)
        }

        /// Race this wait against desktop exit. Dropping a pending call retires
        /// this connection and its notification lease, not the daemon or a
        /// mutation it may already have accepted. Never replay on reconnect.
        pub async fn call(&mut self, request: Request) -> io::Result<Response> {
            if matches!(
                &request,
                Request::OpenStream { .. }
                    | Request::StreamResize { .. }
                    | Request::StreamClose { .. }
                    | Request::OpenArchive { .. }
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "dedicated stream required",
                ));
            }
            self.exchange(async move |stream| {
                connect_and_call(stream, request)
                    .await
                    .map_err(|e| io::Error::other(e.to_string()))
            })
            .await
        }

        /// Open the ordinary network invitation without issuing a Precode.
        pub async fn ordinary_invitation(&mut self) -> io::Result<Response> {
            self.exchange(async move |stream| {
                write_read_request(stream, crate::local_api::UnixRead::OrdinaryInvitation).await?;
                read_section(stream).await
            })
            .await
        }

        pub async fn snapshot(&mut self) -> io::Result<Snapshot> {
            self.refresh(false).await
        }

        /// Wake early on node or visible task changes, refreshing unversioned
        /// sections after at most two seconds. Use snapshot() after a command.
        pub async fn snapshot_after_change(&mut self) -> io::Result<Snapshot> {
            self.refresh(true).await
        }

        async fn refresh(&mut self, wait_for_change: bool) -> io::Result<Snapshot> {
            self.exchange(async move |stream| {
                write_read_request(
                    stream,
                    crate::local_api::UnixRead::UnixSnapshot { wait_for_change },
                )
                .await?;
                read_snapshot(stream).await
            })
            .await
        }
    }

    async fn write_read_request(
        stream: &mut UnixStream,
        request: crate::local_api::UnixRead,
    ) -> io::Result<()> {
        use crate::local_frame::{WRITE_TIMEOUT, write_json_frame_with_timeout};

        write_json_frame_with_timeout(stream, &request, WRITE_TIMEOUT)
            .await
            .map_err(|e| io::Error::other(e.to_string()))
    }

    async fn read_section(stream: &mut UnixStream) -> io::Result<Response> {
        crate::local_api::read_response(stream)
            .await
            .map_err(|e| io::Error::other(e.to_string()))
    }

    async fn read_snapshot(stream: &mut UnixStream) -> io::Result<Snapshot> {
        let Response::Status { snapshot: status } = read_section(stream).await? else {
            return Err(invalid());
        };
        if status.host_mode != LocalApiHostMode::UnixDaemon {
            return Err(invalid());
        }
        let mut view = Snapshot {
            status,
            membership: None,
            virtual_network: None,
            files: None,
            forwards: None,
            serve_rules: None,
            local_acl: None,
            pairing_text: None,
        };
        if view.status.stage != LocalApiStage::Running {
            if view.status.stage == LocalApiStage::Pairing
                && view.status.access_tier == LocalApiAccessTier::Admin
            {
                view.pairing_text = match read_section(stream).await? {
                    Response::CurrentPairing { pairing_text } => pairing_text,
                    Response::Error { .. } => None,
                    _ => return Err(invalid()),
                };
            }
            return Ok(view);
        }
        let (kind, bytes) = crate::local_frame::read_raw_frame(stream)
            .await
            .map_err(|_| invalid())?;
        if kind != crate::local_frame::FrameKind::ControlJson || view.status.run_id.is_none() {
            return Err(invalid());
        }
        view.membership = Some(serde_json::from_slice(&bytes).map_err(|_| invalid())?);
        let Response::VirtualNetworkStatus { status } = read_section(stream).await? else {
            return Err(invalid());
        };
        view.virtual_network = Some(status);
        if view.status.access_tier != LocalApiAccessTier::ReadOnly {
            view.files = match read_section(stream).await? {
                Response::Files { tasks } => Some(tasks),
                Response::Error { .. } => None,
                _ => return Err(invalid()),
            };
            view.forwards = match read_section(stream).await? {
                Response::Forwards { entries } => Some(entries),
                Response::Error { .. } => None,
                _ => return Err(invalid()),
            };
            view.serve_rules = match read_section(stream).await? {
                Response::ProviderRules { rules } => Some(rules),
                Response::Error { .. } => None,
                _ => return Err(invalid()),
            };
            view.local_acl = match read_section(stream).await? {
                Response::HostLocalAcl { snapshot } => Some(snapshot),
                Response::Error { .. } => None,
                _ => return Err(invalid()),
            };
        }
        Ok(view)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn cancelled_control_discards_partial_reply_and_keeps_only_the_address() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let temp = tempfile::tempdir().unwrap();
            let socket = temp.path().join("selected.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            assert!(
                UnixSession::connect(Some(&temp.path().join("missing.sock")))
                    .await
                    .is_err()
            );
            let mut session = UnixSession::connect(Some(&socket)).await.unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            peer.write_all(b"M").await.unwrap();
            {
                let (started, ready) = tokio::sync::oneshot::channel();
                let read = session.control(async move |stream| {
                    assert_eq!(stream.read_u8().await?, b'M');
                    started.send(()).unwrap();
                    stream.read_u8().await
                });
                tokio::select! {
                    _ = ready => {}
                    result = read => panic!("unexpected second byte: {result:?}"),
                }
            }
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            let exclusive = session.stream().await.unwrap();
            let (mut dedicated, _) = listener.accept().await.unwrap();
            drop(exclusive);
            assert_eq!(dedicated.read(&mut [0]).await.unwrap(), 0);
            let again = session.stream().await.unwrap();
            let (mut selected, _) = listener.accept().await.unwrap();
            assert_eq!(session.path(), socket);
            drop(again);
            assert_eq!(selected.read(&mut [0]).await.unwrap(), 0);
        }

        #[tokio::test]
        async fn exit_during_netcheck_retires_the_private_lease_before_any_reply() {
            use crate::local_frame::read_raw_frame;
            use miocube_types::host_ipc::LocalApiEnvelope;
            use tokio::io::AsyncReadExt;

            let (socket, mut daemon) = UnixStream::pair().unwrap();
            let lifetime = CancellationToken::new();
            let mut connection = Connection {
                session: UnixSession {
                    path: "/unused".into(),
                    stream: Some(socket),
                },
                lease: Some(lifetime.clone().drop_guard()),
                lifetime: lifetime.clone(),
            };
            tokio::select! {
                reply = connection.call(Request::Netcheck) => panic!("unexpected reply: {reply:?}"),
                received = read_raw_frame(&mut daemon) => {
                    let (_, bytes) = received.unwrap();
                    let envelope: LocalApiEnvelope = serde_json::from_slice(&bytes).unwrap();
                    assert!(matches!(envelope.request, Request::Netcheck));
                }
            }
            assert!(lifetime.is_cancelled());
            assert_eq!(daemon.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(
                connection.snapshot().await.unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        }

        #[tokio::test]
        async fn daemon_projects_the_admin_and_pending_pair_from_the_same_revision() {
            use crate::manual_admission::AdmissionRequest;
            use p2panda_core::SigningKey;

            let temp = tempfile::tempdir().unwrap();
            let data_dir = temp.path().join("data");
            let client = crate::unix_local_api::tests::ready_node(&data_dir).await;
            let applicant = SigningKey::generate();
            let request = AdmissionRequest {
                applicant: applicant.verifying_key(),
                request_id: [0x23; 16],
            };
            {
                let runtime = client.runtime();
                let mut node = runtime.node.lock().await;
                node.update_device_names(|names| names.set_local(&applicant, "Laptop"))
                    .unwrap();
                node.store.record_admission_request(&request).await.unwrap();
            }
            client.close().await.unwrap();
            let socket = temp.path().join("run/api.sock");
            let config = UnixDaemonConfig {
                data_dir,
                socket_path: socket.clone(),
                operator_uid: None,
            };
            let stop = CancellationToken::new();
            let daemon = tokio::spawn(run_unix_daemon(config, stop.clone()));
            drop(wait_for_socket(&socket).await);
            let (mut ui, snapshot) = discover(Some(&socket)).await.unwrap().unwrap();
            let membership = snapshot.membership.unwrap();
            assert!(membership.administrator);
            assert!(membership.devices.iter().any(|device| device.current));
            let Response::Requests { requests } = ui.call(Request::ListRequests).await.unwrap()
            else {
                panic!("missing pending ledger")
            };
            assert_eq!(requests, membership.requests);
            assert_eq!(requests.len(), 1);
            let row = &requests[0];
            assert_eq!(row.name.as_deref(), Some("Laptop"));
            assert_eq!(row.applicant, request.applicant.to_string());
            assert_eq!(row.id, "23".repeat(16));
            assert!(matches!(
                ui.call(Request::ApproveRequest {
                    applicant: row.applicant.clone(),
                    request_id: row.id.clone(),
                })
                .await
                .unwrap(),
                Response::Ok
            ));
            let next = ui.snapshot().await.unwrap().membership.unwrap();
            assert!(next.requests.is_empty());
            assert_ne!(next.cursor, membership.cursor);
            assert!(next.devices.iter().any(|device| device.id == row.applicant));
            stop.cancel();
            daemon.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn pinned_daemon_does_not_fall_back_on_disconnect() {
            let temp = tempfile::tempdir().unwrap();
            let socket = temp.path().join("run/api.sock");
            let config = UnixDaemonConfig {
                data_dir: temp.path().join("data"),
                socket_path: socket.clone(),
                operator_uid: None,
            };
            let stop = CancellationToken::new();
            let task = tokio::spawn(run_unix_daemon(config, stop.clone()));
            drop(wait_for_socket(&socket).await);
            let (mut client, view) = discover(Some(&socket)).await.unwrap().unwrap();
            assert_eq!(view.status.access_tier, LocalApiAccessTier::Admin);
            assert_eq!(view.status.stage, LocalApiStage::Unconfigured);
            assert!(view.files.is_none());
            assert!(matches!(
                client
                    .call(Request::Init {
                        alias: Some("desktop".into())
                    })
                    .await
                    .unwrap(),
                Response::Ok
            ));
            // An offline cursor must not wait for an additional change after Init.
            let active = client.snapshot_after_change().await.unwrap();
            assert_eq!(active.status.stage, LocalApiStage::Running);
            assert!(matches!(
                client.call(Request::Ping { seq: 33 }).await.unwrap(),
                Response::Pong { seq: 33 }
            ));
            assert!(active.status.node_id.is_some());
            assert!(active.virtual_network.is_some());
            assert!(active.files.is_some() && active.forwards.is_some());
            let mut other = connect_unix_socket(&socket).await.unwrap();
            let Response::Status { snapshot } =
                connect_and_call(&mut other, Request::Status).await.unwrap()
            else {
                panic!()
            };
            assert_eq!(active.status.node_id, snapshot.node_id);
            assert_eq!(active.status.run_id, snapshot.run_id);
            assert!(active.status.run_id.is_some());
            for command in [Request::Down, Request::Up] {
                assert!(matches!(
                    connect_and_call(&mut other, command).await.unwrap(),
                    Response::Ok
                ));
            }
            let restarted = client.snapshot().await.unwrap();
            assert_eq!(restarted.status.node_id, active.status.node_id);
            assert_ne!(restarted.status.run_id, active.status.run_id);
            drop(other);
            stop.cancel();
            task.await.unwrap().unwrap();
            assert!(client.snapshot().await.is_err());
            assert!(discover(Some(client.path())).await.is_err());
        }
    }
}

#[cfg(target_os = "linux")]
mod private_notifications {
    use super::*;
    use crate::{
        linux_notifications::{Attachment, Capabilities, Login, validate_event},
        local_frame::{FrameKind, FrameReader, encode_json, write_raw_frame_with_timeout},
        native_notifications::NotificationBridgeHandle,
    };
    use miocube_types::notifications::{
        NotificationCounter, NotificationHostCommand as Command, NotificationHostEvent as Event,
    };
    use serde::{Deserialize, Serialize, de::DeserializeOwned};
    use std::os::fd::AsRawFd;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, Interest},
        sync::mpsc,
    };

    const MAGIC: &[u8; 8] = b"NOTIFY\0\x01";
    // Includes both app selectors with JSON escaping, never the LocalAPI 8 MiB limit.
    const LIMIT: usize = 64 * 1024;
    const STALL: Duration = Duration::from_secs(1);

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "snake_case")]
    enum Input {
        Event(Event),
        PopupLost,
    }

    fn denied() -> io::Error {
        io::ErrorKind::PermissionDenied.into()
    }

    /// MCIP starts with 'M'. Peek without consuming any public frame bytes,
    /// including when only the first byte has reached the stream.
    pub(super) async fn is_private(stream: &UnixStream) -> io::Result<bool> {
        stream
            .async_io(Interest::READABLE, || {
                let mut first = 0u8;
                // SAFETY: the live stream owns the fd, first is one writable byte.
                match unsafe {
                    libc::recv(
                        stream.as_raw_fd(),
                        (&mut first as *mut u8).cast(),
                        1,
                        libc::MSG_PEEK | libc::MSG_DONTWAIT,
                    )
                } {
                    1 => Ok(first == MAGIC[0]),
                    0 => Err(io::ErrorKind::UnexpectedEof.into()),
                    _ => Err(io::Error::last_os_error()),
                }
            })
            .await
    }

    async fn read<T: DeserializeOwned>(
        reader: &mut FrameReader,
        stream: &mut UnixStream,
    ) -> io::Result<T> {
        let (kind, bytes) = reader
            .read_zeroizing_frame_with_limit(stream, LIMIT)
            .await
            .map_err(|_| denied())?;
        if kind != FrameKind::BinaryPayload {
            return Err(denied());
        }
        serde_json::from_slice(&bytes).map_err(|_| denied())
    }

    async fn write<T: Serialize>(stream: &mut UnixStream, msg: &T) -> io::Result<()> {
        let bytes = encode_json(msg).map_err(|_| denied())?;
        if bytes.len() > LIMIT {
            return Err(denied());
        }
        write_raw_frame_with_timeout(stream, FrameKind::BinaryPayload, &bytes, STALL)
            .await
            .map_err(|_| denied())
    }

    fn check_user(uid: u32, pid: Option<i32>, tier: LocalApiAccessTier) -> io::Result<u32> {
        if uid == 0
            || !matches!(
                tier,
                LocalApiAccessTier::Admin | LocalApiAccessTier::Operator
            )
        {
            return Err(denied());
        }
        pid.filter(|p| *p > 0).map(|p| p as u32).ok_or_else(denied)
    }

    pub(super) async fn serve(
        server: &LocalApiServer,
        mut stream: UnixStream,
        desktop: &Semaphore,
    ) -> io::Result<()> {
        let peer = stream.peer_cred()?;
        let (tier, epoch) = authenticate_uid(server, peer.uid(), effective_uid())
            .await
            .ok_or_else(denied)?;
        let pid = check_user(peer.uid(), peer.pid(), tier)?;
        let mut reader = FrameReader::new();
        let caps: Capabilities = timeout(STALL, async {
            let mut magic = [0; 8];
            stream.read_exact(&mut magic).await?;
            if &magic != MAGIC {
                return Err(denied());
            }
            read(&mut reader, &mut stream).await
        })
        .await??;
        let mut login = Login::verify(peer.uid(), pid).await?;
        tokio::select! {
            biased;
            _ = epoch.cancelled() => Err(denied()),
            _ = login.revoked() => Err(denied()),
            result = serve_generation(server, desktop, caps, stream, reader) => result,
        }
    }

    async fn serve_generation(
        server: &LocalApiServer,
        desktop: &Semaphore,
        caps: Capabilities,
        mut stream: UnixStream,
        mut reader: FrameReader,
    ) -> io::Result<()> {
        let active = server.active().await.map_err(|_| denied())?;
        // Cancel even a blocked write. Dropping exchange detaches its lease
        // before closing the socket; a new generation needs a fresh login.
        tokio::select! {
            biased;
            _ = active.cancel.cancelled() => Ok(()),
            result = exchange(desktop, active.client.notifications(), caps, &mut stream, &mut reader) => result,
        }
    }

    async fn exchange(
        desktop: &Semaphore,
        host: &Arc<crate::native_notifications::NativeNotifications>,
        mut caps: Capabilities,
        stream: &mut UnixStream,
        reader: &mut FrameReader,
    ) -> io::Result<()> {
        // Never queue a second login behind a current one: reattachment must
        // be an explicit, fresh request, including for a different seat.
        let _permit = desktop.try_acquire().map_err(|_| denied())?;
        let (_lease, mut bridge) = Attachment::new(host, caps);
        if bridge.events.is_closed() {
            return Err(denied());
        }
        write(stream, &bridge.user_session).await?;
        loop {
            tokio::select! {
                _ = bridge.events.closed() => return Ok(()),
                incoming = read::<Input>(reader,stream) => match incoming? {
                    Input::Event(mut event) => {
                        validate_event(&mut event,bridge.user_session,caps.capture)?;
                        bridge.events.try_send(event).map_err(|_|denied())?;
                    }
                    Input::PopupLost => {
                        caps.popup = false;
                        caps.apply(host);
                    }
                },
                command = bridge.commands.recv() => {
                    let Some(command) = command else {return Ok(());};
                    write(stream,&command).await?;
                }
            }
        }
    }

    pub(super) async fn connect(
        mut stream: UnixStream,
        caps: Capabilities,
        lifetime: CancellationToken,
    ) -> io::Result<(NotificationBridgeHandle, mpsc::Sender<()>)> {
        stream.write_all(MAGIC).await?;
        write(&mut stream, &caps).await?;
        let mut reader = FrameReader::new();
        let user_session: NotificationCounter = read(&mut reader, &mut stream).await?;
        if user_session.0 == 0 {
            return Err(denied());
        }
        let (events, mut input) = mpsc::channel(32);
        let (output, commands) = mpsc::channel(32);
        let (lost, mut popup) = mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = lifetime.cancelled() => break,
                    _ = output.closed() => break,
                    state = popup.recv() => {
                        if state.is_none() || write(&mut stream,&Input::PopupLost).await.is_err() {break;}
                    }
                    command = read::<Command>(&mut reader,&mut stream) => {
                        let Ok(command) = command else {break;};
                        if output.try_send(command).is_err() {break;}
                    }
                    event = input.recv() => {
                        let Some(event) = event else {break;};
                        if write(&mut stream,&Input::Event(event)).await.is_err() {break;}
                    }
                }
            }
        });
        Ok((
            NotificationBridgeHandle {
                user_session,
                events,
                commands,
            },
            lost,
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn private_admission_requires_a_real_delegated_peer() {
            let other = access_tier(1002, 500, Some(1001), true).unwrap();
            assert!(check_user(1002, Some(12), other).is_err());
            assert!(check_user(1001, Some(12), LocalApiAccessTier::ReadOnly).is_err());
            assert!(check_user(1001, None, LocalApiAccessTier::Operator).is_err());
            assert!(check_user(0, Some(12), LocalApiAccessTier::Admin).is_err());
            assert_eq!(
                check_user(1001, Some(12), LocalApiAccessTier::Operator).unwrap(),
                12
            );
        }

        #[tokio::test]
        async fn private_disconnect_or_revocation_detaches_and_releases() {
            use miocube_types::notifications::NotificationCapabilityState as Capability;
            let temp = tempfile::tempdir().unwrap();
            let node = crate::unix_local_api::tests::ready_node(&temp.path().join("node")).await;
            let desktop = Semaphore::new(1);
            for revoke in [false, true] {
                let (mut client, mut server) = UnixStream::pair().unwrap();
                let stop = CancellationToken::new();
                let host = node.notifications();
                let caps = Capabilities {
                    capture: false,
                    popup: true,
                };
                let serve = async {
                    let mut reader = FrameReader::new();
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        result = exchange(&desktop, host, caps, &mut server, &mut reader) => {
                            assert!(!revoke && result.is_err());
                        }
                    }
                };
                let companion = async {
                    let mut reader = FrameReader::new();
                    let session: NotificationCounter =
                        read(&mut reader, &mut client).await.unwrap();
                    assert_ne!(session.0, 0);
                    let (mut second, _other) = UnixStream::pair().unwrap();
                    let mut fresh = FrameReader::new();
                    assert_eq!(
                        exchange(&desktop, host, caps, &mut second, &mut fresh)
                            .await
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::PermissionDenied
                    );
                    assert_eq!(host.status().receive, Capability::Ready);
                    if revoke {
                        stop.cancel();
                    } else {
                        client.shutdown().await.unwrap();
                    }
                };
                timeout(Duration::from_secs(3), async {
                    tokio::join!(serve, companion);
                })
                .await
                .unwrap();
                assert_eq!(desktop.available_permits(), 1);
                assert_eq!(host.status().receive, Capability::Detached);
            }
            node.close().await.unwrap();
        }

        #[tokio::test]
        async fn private_notifications_follow_init_down_and_up() {
            use miocube_types::{
                host_ipc::{LocalApiRequest as Request, LocalApiResponse as Response},
                notifications::NotificationCapabilityState as Capability,
            };

            let temp = tempfile::tempdir().unwrap();
            let server = LocalApiServer::unconfigured(
                temp.path().to_owned(),
                LocalApiHostMode::UnixDaemon,
                None,
                LeaseRegistry::new(),
            );
            let admin = LocalApiConnectionContext {
                tier: LocalApiAccessTier::Admin,
                caller_id: "owner".into(),
                transport_label: "in-process".into(),
            };
            let desktop = Semaphore::new(1);
            let caps = Capabilities {
                capture: false,
                popup: true,
            };
            let mut previous = None;
            for start in [Request::Init { alias: None }, Request::Up] {
                assert!(matches!(
                    server.handle_request(&admin, start).await,
                    Response::Ok
                ));
                let active = server.active().await.unwrap();
                let host = active.client.notifications();
                let (mut client, stream) = UnixStream::pair().unwrap();
                let serve = serve_generation(&server, &desktop, caps, stream, FrameReader::new());
                let companion = async {
                    let mut reader = FrameReader::new();
                    let session: NotificationCounter =
                        read(&mut reader, &mut client).await.unwrap();
                    assert_ne!(session.0, 0);
                    assert_eq!(host.status().receive, Capability::Ready);
                    if let Some(old) = previous {
                        assert_ne!(session, old);
                        // Cancel without closing the runtime: bridge EOF alone
                        // must not be what wakes the daemon.
                        server.stop_accepting_lifecycle_work();
                    } else {
                        assert!(matches!(
                            server.handle_request(&admin, Request::Down).await,
                            Response::Ok
                        ));
                        assert!(server.active().await.is_err());
                    }
                    assert!(active.cancel.is_cancelled());
                    assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
                    session
                };
                let (result, session) = timeout(Duration::from_secs(10), async {
                    tokio::join!(serve, companion)
                })
                .await
                .expect("private session did not close on generation retirement");
                result.unwrap();
                assert_eq!(host.status().receive, Capability::Detached);
                assert_eq!(desktop.available_permits(), 1);
                previous = Some(session);
            }
            server.shutdown().await;
        }

        #[tokio::test]
        async fn private_preface_does_not_consume_public_requests() {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            client.write_all(b"M").await.unwrap();
            assert!(!is_private(&server).await.unwrap());
            assert_eq!(server.read_u8().await.unwrap(), b'M');
            client.write_all(MAGIC).await.unwrap();
            assert!(is_private(&server).await.unwrap());
            let mut bytes = [0; 8];
            server.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, MAGIC);
        }
    }
}
