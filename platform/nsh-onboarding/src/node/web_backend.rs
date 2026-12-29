//! The page owns the wasm-bindgen handle. Only public projections and short
//! commands cross into NSH; File objects, terminal handles and secrets stay out
//! of the membership snapshot.
use super::*;
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(raw_module = "./miocube_web_host.js")]
extern "C" {
    #[wasm_bindgen(js_name = nextProjection)]
    fn next_projection() -> js_sys::Promise;
    fn dispatch(command: &str) -> js_sys::Promise;
    #[wasm_bindgen(js_name = closeNode)]
    fn close_node() -> js_sys::Promise;
}

struct Browser;

async fn resolve(promise: js_sys::Promise) -> Result<JsValue, String> {
    wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|_| "浏览器宿主连接中断，请刷新页面。".to_owned())
}

fn project(mut web: Value) -> Snapshot {
    let status = web["status"].take();
    let label = status["stage"].as_str().unwrap_or_default();
    let attempt = &status["admission_attempt"];
    let stage = match label {
        _ if status["running"] != true => Stage::Down,
        "Removed" => Stage::Removed,
        _ if status["network"].is_null() => Stage::New,
        "AwaitingRecoverySave" => Stage::Recovery,
        "RestoringAuthorization" => Stage::RestoringAuthorization,
        "GuestPending" => Stage::Contacting,
        "PendingMaterials" => Stage::Saving,
        "AwaitingApproval" => match attempt["progress"].as_str() {
            Some("Rejected") => Stage::Rejected,
            Some("Authorized" | "Complete") => Stage::Saving,
            Some("Delivered") => Stage::AwaitingApproval,
            _ => Stage::Contacting,
        },
        "Rejected" => Stage::Rejected,
        "Complete" | "GuestActive" => Stage::Ready,
        "GuestExpired" | "GuestEnded" => Stage::GuestEnded,
        _ => Stage::Unavailable,
    };
    let guest_mode = label.starts_with("Guest");
    let mut devices = Vec::new();
    if guest_mode {
        if let Some(provider) = web["scope"]["provider"].as_str() {
            devices.push(Device {
                id: provider.into(),
                display_name: Some("来宾服务提供者".into()),
                own: false,
                administrator: false,
            });
        }
    } else if let Some(members) = status["members"].as_array() {
        for member in members {
            if let Some(id) = member["node"].as_str() {
                devices.push(Device {
                    own: status["id"] == id,
                    id: id.into(),
                    display_name: member["display_name"].as_str().map(str::to_owned),
                    administrator: member["role"] == "admin",
                });
            }
        }
    }
    let requests = web["pending_admissions"]
        .take()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(PendingRequest {
                applicant: row["applicant"].as_str()?.into(),
                id: row["request_id"].as_str()?.into(),
                display_name: row["display_name"].as_str().map(str::to_owned),
            })
        })
        .collect();
    web["id"] = status["id"].clone();
    web["network"] = status["network"].clone();
    web["request_id"] = attempt["request_id"].clone();
    web["exported"] = status["recovery_exported"].clone();
    web["guest_expired"] = json!(label == "GuestExpired");
    if label == "GuestEnded" && status["departure"]["ended_locally"] == true {
        web["departure"] = status["departure"].clone();
    }
    if guest_mode || stage != Stage::Ready {
        web["desktop"] = Value::Null;
    }
    let mut files = web["files"].take();
    let tasks = match files["tasks"].take() {
        Value::Array(items) => items.into_iter().map(Arc::new).collect(),
        _ => Vec::new(),
    };
    let output = web
        .get_mut("terminal")
        .and_then(|terminal| terminal.get_mut("output"))
        .map(Value::take);
    Snapshot {
        web_tasks: tasks,
        web_receiving: files["enabled"] == true,
        terminal_output: output
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        stage,
        administrator: devices.iter().any(|d| d.own && d.administrator),
        holds_genesis: web["device_operations"]["holds_genesis"] == true,
        guest_mode,
        requests,
        devices,
        display_name: status["display_name"].as_str().map(str::to_owned),
        message: web["message"].take().as_str().unwrap_or_default().into(),
        web_forward: Arc::new(web["forward"].take()),
        web: {
            web["replaced"] = Value::Null;
            Arc::new(web)
        },
        ..Snapshot::default()
    }
}

impl local::LocalHost for Browser {
    fn observe(&self) -> LocalJob<(Snapshot, bool)> {
        Box::pin(async {
            let value = resolve(next_projection()).await;
            let projection = value
                .ok()
                .and_then(|js| js.as_string())
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"message": "读取浏览器节点状态失败，请刷新页面。"}));
            let replaced = projection["replaced"] == true;
            (project(projection), replaced)
        })
    }

    fn execute(&self, action: Action) -> LocalJob<Result<(), String>> {
        Box::pin(async move {
            let command = match action {
                Action::Create(alias) => json!(["create", alias]),
                Action::CreateTeamWithPolicy {
                    display_name,
                    policy,
                } => json!(["create", display_name.unwrap_or_default(), policy]),
                Action::ClearCustomNodeProbe => return Ok(()),
                Action::SetDailySubprefs(subprefs) => {
                    json!(["setNotificationSoundEnabled", subprefs.notification_sound_enabled])
                }
                Action::CreateTerminalWorkspace { .. }
                | Action::LoadTerminalEnvironments
                | Action::ConfigureTerminalProvider { .. }
                | Action::ConfigureWebOrigins { .. }
                | Action::OpenWebProxy { .. }
                | Action::CloseWebProxy { .. } => {
                    return Err("浏览器客户端暂不支持管理本机终端环境或内网 Web 代理，请在桌面端或 Android 客户端中操作。".into());
                }
                Action::Join {
                    invitation, alias, ..
                } => json!([
                    "join",
                    invitation.as_str(),
                    alias,
                    crate::web_host::SERVICES.map(|(service, _)| service)
                ]),
                Action::RecoverySaved => json!(["saved"]),
                Action::SaveAlias(alias) => json!(["alias", alias]),
                Action::Invite => json!(["invite"]),
                Action::CreatePrecode {
                    ttl_secs, max_uses, ..
                } => json!(["precode", ttl_secs, max_uses]),
                Action::Decide(peer, request, accept) => json!(["decide", peer, request, accept]),
                Action::Manage(peer, action) => json!(["propose", action, peer]),
                Action::Web("desktopOpen", peer) => json!([
                    "openDesktopStream",
                    peer,
                    miocube_types::desktop_stream::ViewerInputIntent::Interactive
                ]),
                Action::Web("desktopOpenViewOnly", peer) => json!([
                    "openDesktopStream",
                    peer,
                    miocube_types::desktop_stream::ViewerInputIntent::ViewOnly
                ]),
                Action::Web("desktopClose", peer) => json!(["closeDesktopStream", peer]),
                Action::Web(name, args) => json!([name, args]),
                _ => return Err("此平台不支持该操作。".into()),
            };
            resolve(dispatch(&command.to_string())).await.map(|_| ())
        })
    }

    fn close(&self) -> LocalJob<Result<(), String>> {
        Box::pin(async { resolve(close_node()).await.map(|_| ()) })
    }
}

pub fn worker() -> &'static Worker {
    local::install(Browser, Snapshot::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_durable_evidence_advances_the_current_request() {
        for (label, progress, expected) in [
            ("AwaitingApproval", "Created", Stage::Contacting),
            ("AwaitingApproval", "Delivered", Stage::AwaitingApproval),
            ("AwaitingApproval", "Authorized", Stage::Saving),
            ("PendingMaterials", "Authorized", Stage::Saving),
            (
                "RestoringAuthorization",
                "Complete",
                Stage::RestoringAuthorization,
            ),
            ("Complete", "Complete", Stage::Ready),
            ("Rejected", "Rejected", Stage::Rejected),
            ("Removed", "Complete", Stage::Removed),
        ] {
            let id = "ab".repeat(16);
            let snapshot = project(json!({
                "status": {
                    "running": true, "network": "root", "stage": label,
                    "admission_attempt": {"progress": progress, "request_id": id},
                    "secret_saved": progress == "Complete", "recovery_saved": false
                },
                "message": "离线或暂时无法连接"
            }));
            assert_eq!(snapshot.stage, expected);
            assert_eq!(snapshot.web["request_id"], id);
            assert!(!snapshot.guest_mode);
        }
    }

    #[test]
    fn terminal_frames_do_not_invalidate_routes_or_transfer_rows() {
        let frame = |output: &str| {
            project(json!({
                "status": {"running": true, "network": "root", "stage": "Complete"},
                "terminal": {"peer":"p", "workspace":"w", "output":output},
                "files": {"enabled":true, "tasks":[{"id":"f", "state":"paused"}]}
            }))
        };
        let before = frame("a");
        let tail = format!("😀{}", "a".repeat(4094));
        let after = frame(&tail);
        assert_eq!(after.stage, Stage::Ready);
        assert_eq!(after.web["network"], "root");
        assert_eq!(after.terminal_output.as_ref(), tail);
        assert_ne!(before.terminal_output, after.terminal_output);
        assert_eq!(before.web, after.web);
        assert_eq!(before.web_tasks, after.web_tasks);
        assert_eq!(after.web_tasks[0]["id"], "f");
        assert!(after.web_receiving);
    }

    #[test]
    fn only_a_local_guest_exit_has_delivery_to_retry() {
        let receipt = json!({
            "ended_locally":true, "record":"original",
            "delivery":[{"target":"issuer","saved":true},{"target":"provider","saved":false}]
        });
        let frame = |stage: &str| {
            project(json!({"status":{
                "running":true, "network":"root", "stage":stage, "departure":receipt
            }}))
        };
        let ended = frame("GuestEnded");
        assert_eq!(ended.stage, Stage::GuestEnded);
        assert_eq!(ended.web["departure"], receipt);
        let expired = frame("GuestExpired");
        assert_eq!(expired.stage, Stage::GuestEnded);
        assert_eq!(expired.web["guest_expired"], true);
        assert!(expired.web["departure"].is_null());
    }

    #[test]
    fn guest_contact_has_no_ordinary_application() {
        let snapshot = project(json!({"status": {
            "running": true, "network": "root", "stage": "GuestPending", "admission_attempt": null
        }}));
        assert_eq!(snapshot.stage, Stage::Contacting);
        assert!(snapshot.guest_mode);
        assert!(snapshot.web["request_id"].is_null());
    }
}

// Private page-local feed. In particular, never put intents or replies in
// Action::Web: the normal command queue outlives a visible page.
use miocube_types::notifications::{
    NotificationActionOutcomeDto, NotificationCounter, NotificationFeedItemDto,
    NotificationHostCommand, NotificationHostEvent, NotificationHostStatus,
};

#[wasm_bindgen(raw_module = "./miocube_web_host.js")]
extern "C" {
    #[wasm_bindgen(js_name = getNotificationSession)]
    fn notification_session() -> Option<String>;
    #[wasm_bindgen(catch, js_name = getNotificationStatus)]
    fn notification_status() -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = getNotificationCards)]
    fn notification_cards() -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = setNotificationPreferences)]
    fn set_preferences(peer: &str, prefs: &JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(js_name = sendNotificationIntent)]
    fn send_intent(
        peer: &str,
        epoch: &str,
        item: &str,
        revision: &str,
        intent: &JsValue,
    ) -> js_sys::Promise;
    #[wasm_bindgen(js_name = requestBrowserNotificationPermission)]
    pub(crate) fn request_permission() -> js_sys::Promise;
    #[wasm_bindgen(js_name = onNotificationFeedChange)]
    fn listen(callback: &Closure<dyn FnMut(JsValue)>) -> js_sys::Function;
}

fn json_text(value: JsValue) -> Option<String> {
    js_sys::JSON::stringify(&value).ok()?.as_string()
}

fn current_session() -> Option<NotificationCounter> {
    let raw = notification_session()?;
    serde_json::from_value(json!(raw)).ok()
}

pub(crate) fn read_notifications() -> Option<(
    NotificationCounter,
    NotificationHostStatus,
    Vec<NotificationFeedItemDto>,
)> {
    let session = current_session()?;
    let status = json_text(notification_status().ok()?)?;
    let cards = json_text(notification_cards().ok()?)?;
    Some((
        session,
        serde_json::from_str(&status).ok()?,
        serde_json::from_str(&cards).ok()?,
    ))
}

pub(crate) fn watch_notifications(ui: crate::Ui) {
    // JS microtasks run outside the NSH reactive graph. Wake an owner-bound
    // task instead of dereferencing Signal handles in a browser callback.
    let (wake, mut changes) = tokio::sync::mpsc::channel(256);
    let callback = Closure::<dyn FnMut(JsValue)>::new(move |value| {
        let command = json_text(value)
            .and_then(|raw| serde_json::from_str::<NotificationHostCommand>(&raw).ok());
        let _ = wake.try_send((current_session(), command));
    });
    nsh_core::prelude::spawn(async move {
        while let Some((session, command)) = changes.recv().await {
            if ui.state.with_untracked(|s| s.scope == ui.scope) {
                // A stale wake can refresh/clear the drawer, never navigate
                // or deliver feedback to a newly visible session.
                ui.refresh_notifications(
                    command.filter(|_| session.is_some() && session == current_session()),
                );
            }
        }
    });
    let unsubscribe = listen(&callback);
    nsh_core::element::cleanup(move || {
        let _ = unsubscribe.call0(&JsValue::UNDEFINED);
        drop(callback);
    });
}

pub(crate) fn submit_notification(ui: crate::Ui, event: NotificationHostEvent) -> bool {
    match event {
        NotificationHostEvent::Preferences {
            user_session,
            peer,
            preferences,
            ..
        } => {
            if current_session() != Some(user_session) {
                return false;
            }
            let Ok(value) = js_sys::JSON::parse(&json!(preferences).to_string()) else {
                return false;
            };
            set_preferences(&peer.to_string(), &value).is_ok()
        }
        NotificationHostEvent::Intent {
            user_session,
            origin_device_id,
            epoch,
            item_id,
            revision,
            intent,
            ..
        } => {
            if current_session() != Some(user_session) {
                return false;
            }
            let Ok(value) = js_sys::JSON::parse(&json!(intent).to_string()) else {
                return false;
            };
            let promise = send_intent(
                &origin_device_id.to_string(),
                json!(epoch).as_str().unwrap(),
                json!(item_id).as_str().unwrap(),
                &revision.0.to_string(),
                &value,
            );
            let key = (origin_device_id, epoch, item_id, revision);
            nsh_core::prelude::spawn(async move {
                // Pending / Result normally arrive via the listener. An
                // immediate local rejection has no corresponding Pending.
                let outcome = match resolve(promise).await {
                    Ok(value) if value.is_null() => return,
                    Ok(value) => json_text(value).and_then(|raw| serde_json::from_str(&raw).ok()),
                    Err(_) => None,
                };
                if current_session() == Some(user_session) {
                    ui.browser_outcome(
                        user_session,
                        key,
                        outcome.unwrap_or(NotificationActionOutcomeDto::Unknown),
                    );
                }
            });
            true
        }
        _ => false,
    }
}
