use miocube_types::{
    MemberAccess, NodeId, VerifyingKeyId,
    host_ipc::{ServiceUiSnapshot, UserControlRequest},
};
use serde_json::{json, to_value};

#[test]
fn member_access_uses_native_grant_shape() {
    for (access, level) in [
        (MemberAccess::<()>::pull(), "Pull"),
        (MemberAccess::read(), "Read"),
        (MemberAccess::write(), "Write"),
        (MemberAccess::manage(), "Manage"),
    ] {
        let wire = json!({"conditions": null, "level": level});
        assert_eq!(to_value(access).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<MemberAccess>(wire).unwrap(),
            access
        );
    }

    let wire = json!({"conditions": {"path": "/shared"}, "level": "Read"});
    let access = serde_json::from_value::<MemberAccess<serde_json::Value>>(wire.clone()).unwrap();
    assert_eq!(to_value(access).unwrap(), wire);
}

#[test]
fn ids_serialize_as_lowercase_hex() {
    let bytes = [0xff; 32];
    let lower = "ff".repeat(32);
    let node = NodeId::from_bytes(bytes);
    let key = VerifyingKeyId::from_bytes(bytes);
    assert_eq!(node.to_string(), lower);
    assert_eq!(key.to_string(), lower);
    assert_eq!(to_value(node).unwrap(), json!(lower));
    assert_eq!(to_value(key).unwrap(), json!(lower));
    assert_eq!(lower.to_uppercase().parse::<VerifyingKeyId>().unwrap(), key);
    assert!(lower.to_uppercase().parse::<NodeId>().is_err());

    let base32 = format!("{}Q", "7".repeat(51));
    assert_eq!(base32.parse::<NodeId>().unwrap(), node);
    assert_eq!(base32.to_lowercase().parse::<NodeId>().unwrap(), node);
    assert!(format!("{}R", "7".repeat(51)).parse::<NodeId>().is_err());
    assert!("01".parse::<VerifyingKeyId>().is_err());
}

#[test]
fn desktop_layout_and_network_keep_the_existing_json_shape() {
    let key = "ab".repeat(32);
    let request = json!({
        "op": "save_desktop_input_layout",
        "placements": [{
            "node": key,
            "offset": {"x": -1920, "y": 0},
            "monitors": [{"left": 0, "top": 0, "right": 1920, "bottom": 1080}]
        }],
        "version": [5, key]
    });

    let dto = serde_json::from_value::<UserControlRequest>(request.clone()).unwrap();
    assert_eq!(to_value(dto).unwrap(), request);

    let mut snapshot = to_value(ServiceUiSnapshot::default()).unwrap();
    snapshot["network_anchor"] = json!({"root": key, "genesis": "13".repeat(32)});
    snapshot["desktop_input"] =
        to_value(miocube_types::host_ipc::DesktopInputStatusDto::default()).unwrap();
    snapshot["desktop_input"]["arrangement"] = request["placements"].clone();
    let dto = serde_json::from_value::<ServiceUiSnapshot>(snapshot.clone()).unwrap();
    assert_eq!(to_value(dto).unwrap(), snapshot);
}

#[test]
fn link_probe_wire_uses_hex_for_peer_and_relay_endpoints() {
    let wire = json!({
        "status": "ping_result",
        "ping": {
            "request_id": 7,
            "network": {"root": "11".repeat(32), "genesis": "22".repeat(32)},
            "session_id": "session-7",
            "total_time_us": 1200,
            "response_time_us": 900,
            "failure": null
        },
        "links": {
            "network": {"root": "11".repeat(32), "genesis": "22".repeat(32)},
            "peers": [{
                "peer": "33".repeat(32),
                "display_name": "Office",
                "session": {"id": "session-7", "paths": [{
                    "id": "relay-1",
                    "kind": "relay",
                    "selected": true,
                    "address_scope": null,
                    "relay_via": "44".repeat(32),
                    "rtt_us": 900,
                    "lost_packets": 0
                }]}
            }],
            "member_data_relay_enabled": true,
            "member_data_relay_available": true
        }
    });
    let dto = serde_json::from_value::<miocube_types::host_ipc::UserControlResponse>(wire.clone())
        .unwrap();
    assert_eq!(to_value(dto).unwrap(), wire);
}
