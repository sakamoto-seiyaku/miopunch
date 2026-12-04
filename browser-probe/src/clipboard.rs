//! Browser nodes preserve scoped admission and advertise their actual platform support.
use super::member_services::ServiceConnection;
use super::*;
use crate::clipboard::{
    self, ClipboardCapability, ClipboardError, ClipboardStatus, OPERATION_TIMEOUT,
};
use std::{cell::Cell, rc::Rc};
use tokio::sync::Notify;

pub(super) fn capability() -> ClipboardCapability {
    ClipboardCapability::unavailable("browser/async-clipboard", "delayed_clipboard_unavailable")
}

pub(super) struct BrowserClipboard {
    gate: BrowserGate,
    cancel: tokio_util::sync::CancellationToken,
    running: Cell<usize>,
    joined: Notify,
}
pub(super) struct ClipboardOwner(pub Rc<BrowserClipboard>);
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        self.0.cancel.cancel();
    }
}
struct Running(Rc<BrowserClipboard>);
impl Running {
    fn new(service: &Rc<BrowserClipboard>) -> Self {
        service.running.set(service.running.get() + 1);
        Self(service.clone())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.set(self.0.running.get() - 1);
        self.0.joined.notify_waiters();
    }
}
impl BrowserClipboard {
    pub fn start(
        endpoint: RestrictedEndpoint,
        gate: BrowserGate,
        incoming: Rc<incoming::IncomingDispatcher>,
        budget: Duration,
    ) -> Rc<Self> {
        let service = Rc::new(Self {
            gate: gate.clone(),
            cancel: Default::default(),
            running: Cell::new(0),
            joined: Notify::new(),
        });
        let owner = Running::new(&service);
        wasm_bindgen_futures::spawn_local(async move {
            let service = owner.0.clone();
            let _owner = owner;
            loop {
                let Ok((accepting, deadline)) = incoming
                    .receive_service(clipboard::CLIPBOARD_ALPN, budget, &service.cancel)
                    .await
                else {
                    if service.cancel.is_cancelled() {
                        break;
                    }
                    continue;
                };
                use crate::connection_coordinator::{
                    AttemptContext, AttemptRole, ConnectionCoordinator, MemberPathAdapter,
                    SessionPurpose,
                };
                let attempt = AttemptContext::new(deadline, service.cancel.clone());
                let coordinator = ConnectionCoordinator::new_restricted(
                    endpoint.clone(),
                    MemberPathAdapter::capabilities(&gate, AttemptRole::Responder).permitted,
                    vec![],
                );
                if let Ok(connection) = coordinator
                    .accept_accepting(accepting, SessionPurpose::MemberBusiness, attempt)
                    .await
                {
                    let _ = service.run(connection.into()).await;
                }
            }
        });
        service
    }
    pub async fn close(&self) {
        self.cancel.cancel();
        while self.running.get() != 0 {
            let joined = self.joined.notified();
            if self.running.get() == 0 {
                break;
            }
            joined.await;
        }
    }
    pub(super) async fn run(&self, connection: ServiceConnection) -> Result<(), JsValue> {
        n0_future::time::timeout(OPERATION_TIMEOUT, async {
            let mut stream = connection.stream(false).await.map_err(error)?;
            let hello = clipboard::read_hello(&mut stream).await;
            let version = hello
                .as_ref()
                .map(clipboard::WireVersion::negotiate)
                .unwrap_or(clipboard::WireVersion::Text);
            let authority = hello.and_then(|_| {
                let allowed = VerifyingKey::from_bytes(connection.remote_id().as_bytes())
                    .ok()
                    .and_then(|peer| {
                        self.gate
                            .service_snapshot()
                            .ok()?
                            .service_access()
                            .ok()
                            .map(|access| clipboard::permitted(&access, peer))
                    })
                    .unwrap_or(false);
                Err(if allowed {
                    ClipboardError::Unsupported
                } else {
                    ClipboardError::Denied
                })
            });
            let reason = clipboard::write_ready(&mut stream, authority, &[], version).await;
            stream.finish().map_err(error)?;
            // Keep the legacy transport until the requesting client reads the refusal.
            if let Some(connection) = connection.legacy() {
                connection.closed().await;
            }
            reason.map_err(error)
        })
        .await
        .map_err(error)?
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub async fn clipboard_status(&self) -> Result<String, JsValue> {
        serde_json::to_string(&ClipboardStatus::new(capability())).map_err(error)
    }

    pub async fn enable_clipboard(&self) -> Result<String, JsValue> {
        Err(error(ClipboardError::Unsupported))
    }

    pub async fn disable_clipboard(&self) -> Result<String, JsValue> {
        self.clipboard_status().await
    }
}
