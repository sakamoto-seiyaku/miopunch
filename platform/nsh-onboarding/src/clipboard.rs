use crate::{
    Ui, control,
    diagnostics::{ServiceDiagnostic, ServiceSlot},
    node::Action,
    peer_label,
};
use miopunch_native_probe::{
    clipboard::ClipboardStatus,
    native_client::{ClientError, NativeClient},
    service_policy::{RuleStatus, Service},
};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq)]
pub struct Panel {
    status: ClipboardStatus,
    peers: Vec<(String, bool)>,
}

async fn policy(client: &NativeClient) -> Result<RuleStatus, ClientError> {
    let status = client.service_status().await?;
    let service = status["services"]
        .as_array()
        .and_then(|services| {
            services
                .iter()
                .find(|entry| entry["service"] == "clipboard")
        })
        .ok_or("找不到本机的剪贴板权限")?;
    Ok(serde_json::from_value(service["policy"].clone())?)
}

impl Panel {
    pub(crate) fn diagnostic(&self) -> ServiceDiagnostic {
        let status = if !self.status.capability.read || !self.status.capability.write {
            "不支持".into()
        } else if self.status.enabled {
            format!(
                "开(公{}/供{}/呈{}/败{})",
                self.status.announced,
                self.status.served,
                self.status.rendered,
                self.status.failed
            )
        } else {
            "关".into()
        };
        ServiceDiagnostic {
            slot: ServiceSlot {
                name: "剪贴板",
                status,
            },
            error: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_status(status: ClipboardStatus) -> Self {
        Self {
            status,
            peers: Vec::new(),
        }
    }

    pub async fn read(
        client: &NativeClient,
        devices: &[crate::node::Device],
    ) -> Result<Self, ClientError> {
        let status: ClipboardStatus = serde_json::from_value(client.clipboard_status().await?)?;
        let mut peers = Vec::new();
        if status.capability.read && status.capability.write {
            let policy = policy(client).await?;
            for device in devices.iter().filter(|device| !device.own) {
                let key = device.id.parse()?;
                peers.push((device.id.clone(), policy.rule.allows_member(key)));
            }
        }
        Ok(Self { status, peers })
    }

    pub fn view(self, ui: Ui, devices: &[crate::node::Device]) -> AnyElement {
        if !self.status.capability.read || !self.status.capability.write {
            return text("当前系统无法接力剪贴板。").into_element();
        }
        let enabled = self.status.enabled;
        let mut panel = view()
            .gap_3()
            .child(text(if enabled {
                "剪贴板已开启"
            } else {
                "剪贴板已关闭"
            }))
            .child(control(
                if enabled {
                    "关闭剪贴板接力"
                } else {
                    "开启剪贴板接力"
                },
                move || {
                    ui.send(Action::ClipboardEnabled(!enabled));
                },
            ));
        if enabled {
            panel = panel.child(text(format!(
                "公告 {} · 已供数 {} · 已呈现 {} · 失败 {}",
                self.status.announced, self.status.served, self.status.rendered, self.status.failed,
            )));
        }
        for (peer, allowed) in self.peers {
            let label = format!(
                "{} {}",
                if allowed { "禁止" } else { "允许" },
                peer_label(devices, &peer)
            );
            panel = panel.child(control(label, move || {
                ui.send(Action::ClipboardAccess(peer.clone(), !allowed));
            }));
        }
        panel.into_element()
    }
}

pub async fn set_access(
    client: &NativeClient,
    peer: &str,
    allowed: bool,
) -> Result<(), ClientError> {
    let mut policy = policy(client).await?;
    let peer = peer.parse()?;
    if allowed {
        policy.rule.denied.remove(&peer);
        if !policy.rule.members {
            policy.rule.allowed.insert(peer);
        }
    } else {
        policy.rule.denied.insert(peer);
    }
    client
        .set_service_rule(
            policy.provider,
            Service::Clipboard,
            policy.revision,
            policy.rule,
        )
        .await?;
    Ok(())
}
