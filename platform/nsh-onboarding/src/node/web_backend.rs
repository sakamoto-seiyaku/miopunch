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
    let stage = match label {
        _ if status["running"] != true => Stage::Down,
        _ if status["network"].is_null() => Stage::New,
        "AwaitingRecoverySave" => Stage::Recovery,
        "GuestPending" => Stage::Contacting,
        "AwaitingApproval" | "PendingMaterials" => Stage::AwaitingApproval,
        "Rejected" => Stage::Rejected,
        "Complete" | "GuestActive" => Stage::Ready,
        "Removed" => Stage::Removed,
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
    web["exported"] = status["recovery_exported"].clone();
    if guest_mode || stage != Stage::Ready {
        web["desktop"] = Value::Null;
    }
    Snapshot {
        stage,
        administrator: devices.iter().any(|d| d.own && d.administrator),
        holds_genesis: web["device_operations"]["holds_genesis"] == true,
        guest_mode,
        requests,
        devices,
        display_name: status["display_name"].as_str().map(str::to_owned),
        message: web["message"].as_str().unwrap_or_default().into(),
        web,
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
                Action::Join {
                    invitation, alias, ..
                } => json!(["join", invitation.as_str(), alias]),
                Action::RecoverySaved => json!(["saved"]),
                Action::SaveAlias(alias) => json!(["alias", alias]),
                Action::Invite => json!(["invite"]),
                Action::CreatePrecode {
                    ttl_secs, max_uses, ..
                } => json!(["precode", ttl_secs, max_uses]),
                Action::Decide(peer, request, accept) => json!(["decide", peer, request, accept]),
                Action::Manage(peer, action) => json!(["propose", action, peer]),
                Action::Web("desktopOpen", peer) => json!(["openDesktopStream", peer]),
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
