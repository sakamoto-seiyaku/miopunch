//! Linux worker boundary. Mount from node.rs under Linux + host-runtime.
//! The daemon owns every node command; the desktop owns only its local I/O.
use miocube_native::{
    client_host::HostLease,
    linux_desktop_session::{self, DesktopSession},
    unix_local_api::companion::{Connection, Snapshot, discover},
};
use miocube_types::host_ipc::{
    LocalApiAccessTier as Tier, LocalApiRequest as Request, LocalApiResponse as Response,
};
use std::{
    io,
    path::{Path, PathBuf},
};

pub enum Launch {
    Attached(Companion),
    /// Transfer the lease to the standalone owner; never acquire it twice.
    Standalone(HostLease),
}

pub struct Companion {
    endpoint: PathBuf,
    link: Option<Connection>,
    snapshot: Option<Snapshot>,
    pub generation: u64,
    pub hidden: bool,
    suspended: bool,
}

impl Launch {
    pub async fn resolve(socket: Option<&Path>, standalone: bool) -> io::Result<Self> {
        if standalone && socket.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--standalone conflicts with --socket",
            ));
        }
        if let Some((link, snapshot)) = discover(socket).await? {
            if standalone {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "daemon owns this node",
                ));
            }
            return Ok(Self::Attached(Companion {
                endpoint: link.path().to_owned(),
                link: Some(link),
                snapshot: Some(snapshot),
                generation: 1,
                hidden: false,
                suspended: false,
            }));
        }
        let profile = std::env::home_dir()
            .ok_or(io::ErrorKind::NotFound)?
            .join(".local/share/miocube");
        let lease = HostLease::acquire(&profile).map_err(|e| io::Error::other(e.to_string()))?;
        if discover(None).await?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "daemon started during launch",
            ));
        }
        Ok(Self::Standalone(lease))
    }
}

impl Companion {
    pub fn desktop_capabilities() -> DesktopSession {
        linux_desktop_session::probe()
    }
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }
    pub fn view(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }
    pub fn hint(&self) -> Option<&'static str> {
        if self.suspended {
            return Some("桌面应用已挂起");
        }
        match self.snapshot.as_ref().map(|s| s.status.access_tier) {
            None => Some("与后台服务断开，等待原服务恢复"),
            Some(Tier::ReadOnly) => Some("仅可查看诊断信息，请联系管理员委派操作权限"),
            Some(Tier::Operator) => Some("已获委派，建网、入网及权限配置需本机管理员"),
            Some(Tier::Admin) => None,
        }
    }

    /// Poll from the worker. On any failure forget all task data. The next
    /// refresh can reconnect only to this endpoint; never replay a command.
    pub async fn refresh(&mut self) -> io::Result<()> {
        if self.suspended {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let before = self.snapshot.take();
        let (link, view) = if let Some(mut link) = self.link.take() {
            let view = link.snapshot().await?;
            (link, view)
        } else {
            discover(Some(&self.endpoint))
                .await?
                .ok_or(io::ErrorKind::NotConnected)?
        };
        if before.as_ref().is_none_or(|old| {
            old.status.node_id != view.status.node_id
                || old.status.network_id != view.status.network_id
                || old.status.access_tier != view.status.access_tier
                || old.status.stage != view.status.stage
        }) {
            self.generation += 1;
        }
        self.snapshot = Some(view);
        self.link = Some(link);
        Ok(())
    }

    pub async fn dispatch(&mut self, generation: u64, request: Request) -> io::Result<Response> {
        if generation != self.generation || self.suspended || self.link.is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.refresh().await?;
        if generation != self.generation {
            return Err(io::Error::other("node or access changed; refresh the view"));
        }
        let snapshot = self.snapshot.take().ok_or(io::ErrorKind::NotConnected)?;
        let mut link = self.link.take().ok_or(io::ErrorKind::NotConnected)?;
        // The daemon reauthenticates every request. Keep typed denials as
        // responses, not transport failures triggering alternate discovery.
        let result = link.call(request).await?;
        self.snapshot = Some(snapshot);
        self.link = Some(link);
        Ok(result)
    }

    pub fn close_window(
        &mut self,
        suspend_local: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !self.hidden {
            suspend_local()?;
        }
        self.hidden = true;
        Ok(())
    }
    pub fn reopen(&mut self) {
        if !self.suspended {
            self.hidden = false;
        }
    }

    /// Only release this process's desktop resources. Even when disconnected
    /// the user can exit; never send Down or suspend a different seat.
    pub fn exit(&mut self, suspend_local: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.suspended {
            return Ok(());
        }
        self.close_window(suspend_local)?;
        self.link = None;
        self.snapshot = None;
        self.suspended = true;
        self.hidden = true;
        self.generation += 1;
        Ok(())
    }
}
