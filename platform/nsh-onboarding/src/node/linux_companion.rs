//! Linux worker boundary. Mount from node.rs under Linux + host-runtime.
//! The daemon owns every node command; the desktop owns only its local I/O.
use super::NodeEpoch;
pub use miocube_native::linux_notifications::{
    Desktop as NotificationDesktop, NotificationSession,
};
use miocube_native::{
    client_host::HostLease,
    linux_desktop_session::{self, DesktopSession},
    native_client::NativeClient,
    unix_local_api::{
        CancellationToken,
        companion::{Connection, Snapshot, discover},
    },
};
use miocube_types::host_ipc::{
    LocalApiAccessTier as Tier, LocalApiRequest as Request, LocalApiResponse as Response,
};
use std::sync::Arc;
#[cfg(feature = "linux-gui")]
use std::sync::Weak;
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
    pub(super) generation: NodeEpoch,
    connection: Arc<()>,
    notifications: Option<CancellationToken>,
    pub hidden: bool,
    suspended: bool,
}

#[cfg(feature = "linux-gui")]
pub struct RecoveryOrigin {
    connection: Weak<()>,
    scope: NodeEpoch,
    node: miocube_types::NodeId,
    network: miocube_types::NetworkId,
    receipt: miocube_types::host_ipc::RecoveryExportOrigin,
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
                generation: {
                    let mut scope = NodeEpoch::default();
                    scope.advance();
                    scope
                },
                connection: Arc::new(()),
                notifications: None,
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

/// Probe with NotificationDesktop::probe(false) unless monitoring has been
/// explicitly authorized. Keep the session across minimize; shutdown on exit.
pub async fn standalone_notifications(
    client: &NativeClient,
    desktop: NotificationDesktop,
) -> io::Result<NotificationSession> {
    desktop
        .standalone(client.notifications(), CancellationToken::new())
        .await
}

impl Drop for Companion {
    fn drop(&mut self) {
        self.stop_notifications();
    }
}

impl Companion {
    /// Attach to the daemon already pinned by discovery, never to a fallback
    /// standalone node. The session owns the private commands and event sink.
    pub async fn notifications(
        &mut self,
        desktop: NotificationDesktop,
    ) -> io::Result<NotificationSession> {
        if self.suspended
            || self
                .view()
                .is_none_or(|s| s.status.access_tier == Tier::ReadOnly)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self
            .notifications
            .as_ref()
            .is_some_and(|stop| !stop.is_cancelled())
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let link = self.link.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let stop = CancellationToken::new();
        let session = desktop.daemon(link, stop.clone()).await?;
        self.notifications = Some(stop);
        Ok(session)
    }

    fn stop_notifications(&mut self) {
        if let Some(stop) = self.notifications.take() {
            stop.cancel();
        }
    }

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
        let guard = self.notifications.take().map(CancellationToken::drop_guard);
        let before = self.snapshot.take();
        let (link, view) = if let Some(mut link) = self.link.take() {
            let view = link.snapshot().await?;
            (link, view)
        } else {
            self.connection = Arc::new(());
            discover(Some(&self.endpoint))
                .await?
                .ok_or(io::ErrorKind::NotConnected)?
        };
        if before.as_ref().is_none_or(|old| {
            old.status.node_id != view.status.node_id
                || old.status.network_id != view.status.network_id
                || old.status.access_tier != view.status.access_tier
                || old.status.guest_phase != view.status.guest_phase
                || old.status.stage != view.status.stage
        }) {
            self.generation.advance();
        } else if let Some(guard) = guard {
            self.notifications = Some(guard.disarm());
        }
        self.snapshot = Some(view);
        self.link = Some(link);
        Ok(())
    }

    pub(super) async fn dispatch(
        &mut self,
        generation: NodeEpoch,
        request: Request,
    ) -> io::Result<Response> {
        if generation != self.generation || self.suspended || self.link.is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let guard = self.notifications.take().map(CancellationToken::drop_guard);
        let snapshot = self.snapshot.take().ok_or(io::ErrorKind::NotConnected)?;
        let mut link = self.link.take().ok_or(io::ErrorKind::NotConnected)?;
        // Check the pinned daemon and command scope without projecting all
        // peers, transfers and routes twice around every command.
        let Response::Status { snapshot: current } = link.call(Request::Status).await? else {
            return Err(io::Error::other("invalid daemon status"));
        };
        let previous = &snapshot.status;
        if current.host_mode != previous.host_mode
            || current.node_id != previous.node_id
            || current.network_id != previous.network_id
            || current.access_tier != previous.access_tier
            || current.guest_phase != previous.guest_phase
            || current.stage != previous.stage
        {
            self.generation.advance();
            return Err(io::Error::other("node or access changed; refresh the view"));
        }
        // The daemon reauthenticates every request. Keep typed denials as
        // responses, not transport failures triggering alternate discovery.
        let result = if matches!(request, Request::Status) {
            Response::Status { snapshot: current }
        } else {
            link.call(request).await?
        };
        self.snapshot = Some(snapshot);
        self.link = Some(link);
        if let Some(guard) = guard {
            self.notifications = Some(guard.disarm());
        }
        Ok(result)
    }

    #[cfg(feature = "linux-gui")]
    pub(super) async fn prepare_recovery(
        &mut self,
        scope: NodeEpoch,
        passphrase: miocube_types::host_ipc::LocalApiSecret,
    ) -> Result<super::PreparedRecoveryFile, String> {
        if passphrase.is_empty() {
            return Err(super::RECOVERY_PASSPHRASE_REQUIRED.into());
        }
        let (node, network) = self.recovery_owner(scope)?;
        let connection = Arc::downgrade(&self.connection);
        let response = self
            .dispatch(
                scope,
                Request::RecoveryCardExport {
                    passphrase: passphrase.clone(),
                },
            )
            .await
            .map_err(|_| "恢复卡导出连接已断开。")?;
        let (card_text, receipt) = match response {
            Response::RecoveryCard { card_text, origin } => (card_text, origin),
            Response::Error { message, .. } => {
                return Err(crate::sanitize_diagnostic_text(&message));
            }
            _ => return Err("后台服务未返回加密恢复卡。".into()),
        };
        let ciphertext = tokio::task::spawn_blocking(move || {
            let card = miocube_native::recovery_card::RecoveryCard::import_encrypted(
                &card_text,
                &passphrase,
            )
            .map_err(|_| "无法验证后台服务返回的加密恢复卡。")?;
            if miocube_types::NetworkId::from(card.anchor()) != network {
                return Err("恢复卡不属于当前私有网。");
            }
            Ok(card_text.as_str().to_owned())
        })
        .await
        .map_err(|_| "恢复卡验证任务已停止。")??;
        let origin = RecoveryOrigin {
            connection,
            scope,
            node,
            network,
            receipt,
        };
        self.check_origin(scope, &origin).await?;
        Ok(super::PreparedRecoveryFile {
            ciphertext,
            origin: super::RecoveryFileOrigin::Uds(origin),
        })
    }

    #[cfg(feature = "linux-gui")]
    fn recovery_owner(
        &self,
        scope: NodeEpoch,
    ) -> Result<(miocube_types::NodeId, miocube_types::NetworkId), String> {
        let status = &self.view().ok_or("连接已断开。")?.status;
        if status.access_tier != Tier::Admin {
            return Err("导出恢复卡需要本机管理员权限。".into());
        }
        status
            .node_id
            .zip(status.network_id)
            .filter(|_| self.generation == scope && self.link.is_some())
            .ok_or_else(|| "节点已变化，请重新导出恢复卡。".into())
    }

    #[cfg(feature = "linux-gui")]
    async fn check_origin(
        &mut self,
        scope: NodeEpoch,
        origin: &RecoveryOrigin,
    ) -> Result<(), String> {
        if origin.scope != scope
            || self.link.is_none()
            || !origin.connection.ptr_eq(&Arc::downgrade(&self.connection))
            || self.refresh().await.is_err()
            || self.recovery_owner(scope)? != (origin.node, origin.network)
        {
            return Err("节点或连接已变化，请重新导出恢复卡。".into());
        }
        Ok(())
    }

    #[cfg(feature = "linux-gui")]
    pub(super) async fn save_recovery(
        &mut self,
        scope: NodeEpoch,
        file: super::PreparedRecoveryFile,
        destination: PathBuf,
    ) -> Result<(), String> {
        let super::RecoveryFileOrigin::Uds(origin) = file.origin else {
            return Err("恢复卡来自另一条连接。".into());
        };
        self.check_origin(scope, &origin).await?;
        tokio::task::spawn_blocking(move || {
            miocube_native::windows_service::user_bridge::write_recovery_card_file(
                &destination,
                &file.ciphertext,
            )
        })
        .await
        .map_err(|_| "恢复卡写入任务已停止。")?
        .map_err(|_| "无法写入恢复卡，请检查所选位置。")?;
        self.confirm_saved_recovery(scope, origin).await
    }

    /// The file is already durable. Never retry this receipt on a new connection.
    #[cfg(feature = "linux-gui")]
    pub(super) async fn confirm_saved_recovery(
        &mut self,
        scope: NodeEpoch,
        origin: RecoveryOrigin,
    ) -> Result<(), String> {
        if origin.scope == scope
            && origin.connection.ptr_eq(&Arc::downgrade(&self.connection))
            && matches!(
                self.dispatch(
                    scope,
                    Request::RecordRecoveryCardDelivery {
                        origin: origin.receipt,
                    },
                )
                .await,
                Ok(Response::Ok)
            )
            && self.check_origin(scope, &origin).await.is_ok()
        {
            Ok(())
        } else {
            Err(
                "恢复卡文件已保存，但未确认后台服务已登记。请检查原节点状态或重新导出到新位置。"
                    .into(),
            )
        }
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
        self.stop_notifications();
        self.link = None;
        self.snapshot = None;
        self.suspended = true;
        self.hidden = true;
        self.generation.advance();
        Ok(())
    }
}
