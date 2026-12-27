//! Integration tests for daily collaboration sub-preferences, desktop autostart,
//! idle multi-screen refresh rate reporting, and `reprobe_member_direct`.

use std::{collections::BTreeMap, net::Ipv4Addr, path::PathBuf};

use iroh::{EndpointId, SecretKey};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use miocube_native::{
    desktop_input::{DesktopInputStatus, Rect},
    manual_admission::AdmissionStage,
    native_client::NativeClient,
    resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy,
    windows_service::config::install_plan::{
        LINUX_AUTOSTART_DESKTOP_FILENAME, desktop_autostart_windows_command_line,
        query_linux_desktop_autostart_in, query_windows_desktop_autostart_with,
        render_linux_autostart_desktop_entry, set_linux_desktop_autostart_in,
        set_windows_desktop_autostart_with,
    },
};
use miocube_types::{
    host_ipc::{
        DesktopInputStatusDto, NotificationHostStatus, NotificationPreferencesDto,
    },
    network_policy::DailyServiceSubprefsDto,
};

use crate::common::local_direct_resource_config;

async fn create_ready_client(root: &std::path::Path, name: &str) -> NativeClient {
    let client = NativeClient::create_with_resources(
        root.join(name),
        Ipv4Addr::LOCALHOST,
        local_direct_resource_config(),
    )
    .await
    .unwrap();
    client
        .export_recovery_card_to(root.join(format!("{name}-card")), Some("test-passphrase"))
        .await
        .unwrap();
    client.acknowledge_recovery_saved().await.unwrap();
    client
}

#[tokio::test]
async fn clipboard_allow_images_runtime_toggle_defaults_true_and_updates() {
    let root = tempfile::tempdir().unwrap();
    let client = create_ready_client(root.path(), "clip-node").await;

    assert!(client.clipboard_allow_images());
    client.set_clipboard_allow_images(false);
    assert!(!client.clipboard_allow_images());
    client.set_clipboard_allow_images(true);
    assert!(client.clipboard_allow_images());

    // Confirm DTO default aligns with clipboard image sync enabled.
    let subprefs = DailyServiceSubprefsDto::default();
    assert!(subprefs.clipboard_allow_images);
    assert!(subprefs.notification_sound_enabled);

    client.close().await.unwrap();
}

#[test]
fn notification_sound_enabled_defaults_true_and_roundtrips() {
    let default_status = NotificationHostStatus::default();
    assert!(default_status.sound_enabled);
    // Default `sound_enabled == true` is omitted on the wire to stay compatible
    // with older readers expecting the 6 baseline fields.
    let default_val = serde_json::to_value(&default_status).unwrap();
    assert!(default_val.get("sound_enabled").is_none());
    let decoded_empty: NotificationHostStatus = serde_json::from_str("{}").unwrap();
    assert_eq!(decoded_empty, default_status);
    assert!(decoded_empty.sound_enabled);

    let muted_status = NotificationHostStatus {
        enabled: true,
        sound_enabled: false,
        ..Default::default()
    };
    let encoded_status = serde_json::to_string(&muted_status).unwrap();
    assert!(encoded_status.contains("\"sound_enabled\":false"));
    let decoded_muted: NotificationHostStatus = serde_json::from_str(&encoded_status).unwrap();
    assert_eq!(decoded_muted, muted_status);
    assert!(!decoded_muted.sound_enabled);

    let default_prefs = NotificationPreferencesDto::default();
    assert!(default_prefs.sound_enabled);
    let decoded_prefs_empty: NotificationPreferencesDto = serde_json::from_str("{}").unwrap();
    assert_eq!(decoded_prefs_empty, default_prefs);
    assert!(decoded_prefs_empty.sound_enabled);

    let muted_prefs = NotificationPreferencesDto {
        enabled: true,
        sound_enabled: false,
        ..Default::default()
    };
    let roundtrip_prefs: NotificationPreferencesDto =
        serde_json::from_str(&serde_json::to_string(&muted_prefs).unwrap()).unwrap();
    assert_eq!(roundtrip_prefs, muted_prefs);
    assert!(!roundtrip_prefs.sound_enabled);
}

#[tokio::test]
async fn desktop_input_sync_lock_screen_toggle_and_display_refresh_hz_propagation() {
    let root = tempfile::tempdir().unwrap();
    let client = create_ready_client(root.path(), "input-node").await;
    let local_id = client.status().await.node.node_id;

    // Default runtime toggle is `false` (opt-in): lock-screen hotkeys are blocked while ordinary keys pass.
    assert!(!client.desktop_input_sync_lock_screen());
    assert!(!client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe3)])); // Win+L blocked
    assert!(!client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe7)])); // RightWin+L blocked
    assert!(!client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe0), (7, 0xe2)])); // Ctrl+Alt+L blocked
    assert!(!client.desktop_input_allows_hid_key(7, 0x14, true, &[(7, 0xe0), (7, 0xe3)])); // Ctrl+Cmd+Q blocked
    assert!(!client.desktop_input_allows_hid_key(0x0c, 0x019e, true, &[])); // Consumer Screen Lock blocked
    // Plain `L`, `Ctrl+L`, and key-up remain allowed.
    assert!(client.desktop_input_allows_hid_key(7, 0x0f, true, &[]));
    assert!(client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe0)]));
    assert!(client.desktop_input_allows_hid_key(7, 0x0f, false, &[(7, 0xe3)]));

    // Enabling `sync_lock_screen` allows lock-screen hotkey propagation.
    client.set_desktop_input_sync_lock_screen(true);
    assert!(client.desktop_input_sync_lock_screen());
    assert!(client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe3)])); // Win+L
    assert!(client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe0), (7, 0xe2)])); // Ctrl+Alt+L
    assert!(client.desktop_input_allows_hid_key(7, 0x14, true, &[(7, 0xe0), (7, 0xe3)])); // Ctrl+Cmd+Q
    assert!(client.desktop_input_allows_hid_key(0x0c, 0x019e, true, &[])); // Consumer Screen Lock

    // Disabling again restores lock-screen hotkey blocking.
    client.set_desktop_input_sync_lock_screen(false);
    assert!(!client.desktop_input_sync_lock_screen());
    assert!(!client.desktop_input_allows_hid_key(7, 0x0f, true, &[(7, 0xe3)]));

    // Populate multi-screen refresh rates and verify propagation through
    // DesktopInputStatus -> DesktopInputStatusDto -> JSON -> DesktopInputStatus.
    client.set_desktop_input_display_refresh_hz(local_id, vec![Some(120), Some(60), None]);
    let mut status = client.desktop_input_status();
    assert_eq!(
        status.display_refresh_hz.get(&local_id),
        Some(&vec![Some(120), Some(60), None])
    );
    status.display_sizes = BTreeMap::from([(
        local_id,
        vec![
            Rect::new(0, 0, 2560, 1440),
            Rect::new(2560, 0, 4480, 1080),
            Rect::new(4480, 0, 6400, 1080),
        ],
    )]);

    let dto = DesktopInputStatusDto::from(&status);
    assert_eq!(
        dto.display_refresh_hz.get(&local_id.to_string()),
        Some(&vec![Some(120), Some(60), None])
    );
    let json = serde_json::to_string(&dto).unwrap();
    let decoded_dto: DesktopInputStatusDto = serde_json::from_str(&json).unwrap();
    let roundtrip = DesktopInputStatus::try_from(decoded_dto).unwrap();
    assert_eq!(
        roundtrip.display_refresh_hz.get(&local_id),
        Some(&vec![Some(120), Some(60), None])
    );
    assert_eq!(roundtrip.display_sizes, status.display_sizes);

    client.close().await.unwrap();
}

#[test]
fn hermetic_desktop_autostart_enable_disable_roundtrip() {
    // 1. Linux XDG autostart under an isolated tempdir (never touches real ~/.config).
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("bin").join("MioCube Agent");

    assert!(!query_linux_desktop_autostart_in(dir.path()).unwrap());
    assert!(set_linux_desktop_autostart_in(dir.path(), true, Some(&exe)).unwrap());
    assert!(query_linux_desktop_autostart_in(dir.path()).unwrap());

    let entry_file = dir
        .path()
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME);
    let rendered = std::fs::read_to_string(&entry_file).unwrap();
    assert_eq!(rendered, render_linux_autostart_desktop_entry(&exe));
    assert!(rendered.contains("Exec=\""));
    assert!(rendered.contains("--minimized"));

    // Respect `Hidden=true` as disabled even if the file exists.
    std::fs::write(
        &entry_file,
        format!("{rendered}Hidden=true\n"),
    )
    .unwrap();
    assert!(!query_linux_desktop_autostart_in(dir.path()).unwrap());

    // Disable removes the entry file cleanly and is idempotent.
    assert!(!set_linux_desktop_autostart_in(dir.path(), false, None).unwrap());
    assert!(!entry_file.exists());
    assert!(!query_linux_desktop_autostart_in(dir.path()).unwrap());
    assert!(!set_linux_desktop_autostart_in(dir.path(), false, None).unwrap());

    // 2. Windows HKCU Run + SCM AUTO_START logic via injectable callbacks.
    let mut hkcu_value: Option<String> = None;
    assert!(!query_windows_desktop_autostart_with(|| Ok(hkcu_value.clone()), || Ok(false)).unwrap());
    let hkcu_value = std::cell::RefCell::new(None::<String>);
    // Installed AUTO_START service reports autostart enabled even when HKCU Run is empty.
    assert!(query_windows_desktop_autostart_with(|| Ok(hkcu_value.borrow().clone()), || Ok(true)).unwrap());

    let win_exe = PathBuf::from(r"\\?\C:\Program Files\MioCube\MioCube-Onboarding.exe");
    let expected_cmd = desktop_autostart_windows_command_line(&win_exe);
    assert_eq!(
        expected_cmd,
        r#""C:\Program Files\MioCube\MioCube-Onboarding.exe" --minimized"#
    );
    assert!(
        set_windows_desktop_autostart_with(
            true,
            Some(&win_exe),
            |cmd| {
                *hkcu_value.borrow_mut() = Some(cmd.to_owned());
                Ok(())
            },
            || {
                *hkcu_value.borrow_mut() = None;
                Ok(())
            },
        )
        .unwrap()
    );
    assert_eq!(hkcu_value.borrow().as_deref(), Some(expected_cmd.as_str()));
    assert!(query_windows_desktop_autostart_with(|| Ok(hkcu_value.borrow().clone()), || Ok(false)).unwrap());

    assert!(
        !set_windows_desktop_autostart_with(
            false,
            None,
            |_| panic!("write callback must not run when disabling"),
            || {
                *hkcu_value.borrow_mut() = None;
                Ok(())
            },
        )
        .unwrap()
    );
    assert!(hkcu_value.borrow().is_none());
    assert!(!query_windows_desktop_autostart_with(|| Ok(hkcu_value.borrow().clone()), || Ok(false)).unwrap());
}

#[tokio::test]
async fn reprobe_member_direct_refreshes_route_and_rejects_unknown_peer() {
    let mut relay_config = ServerConfig::default();
    relay_config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let relay = Server::spawn(relay_config).await.unwrap();
    let resources = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url: format!("http://{}/", relay.http_addr().unwrap()),
            uses: [ResourceUse::DataRelay].into(),
            limitation: "local reprobe test".into(),
        }],
    });

    let root = tempfile::tempdir().unwrap();
    let host = NativeClient::create_with_resources(
        root.path().join("host"),
        Ipv4Addr::LOCALHOST,
        resources.clone(),
    )
    .await
    .unwrap();
    host.export_recovery_card_to(root.path().join("card"), Some("test-passphrase"))
        .await
        .unwrap();
    host.acknowledge_recovery_saved().await.unwrap();
    let invite = host
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();

    let peer = NativeClient::join_with_resources(
        root.path().join("peer"),
        &invite,
        Ipv4Addr::LOCALHOST,
        resources,
    )
    .await
    .unwrap();
    assert_eq!(
        peer.request_admission(&invite).await.unwrap(),
        AdmissionStage::Complete
    );

    let target_id: EndpointId = host.address().id;
    let (ping, session) = peer.reprobe_member_direct(target_id).await.unwrap();
    assert!(
        ping.failure.is_none(),
        "reprobe_member_direct ping failed: {:?}",
        ping.failure
    );
    assert!(ping.response_time.is_some());
    assert!(ping.session_id.is_some());
    let session = session.expect("live session snapshot after reprobe");
    assert!(
        !session.paths.is_empty(),
        "expected at least one observed path after reprobe"
    );

    // Unknown/unadmitted peer returns Err cleanly without panicking.
    let unknown: EndpointId = SecretKey::generate().public();
    assert!(peer.reprobe_member_direct(unknown).await.is_err());

    peer.close().await.unwrap();
    host.close().await.unwrap();
}
