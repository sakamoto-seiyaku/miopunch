use super::*;

fn fixture_config(url: &str, uses: &[ResourceUse]) -> ResourceConfig {
    ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![Resource {
            url: url.into(),
            uses: uses.iter().copied().collect(),
            limitation: "permission fixture".into(),
        }],
    })
}

#[test]
fn prepared_permissions_match_origins_and_reject_credentials() {
    let config = fixture_config(
        "https://Relay.Example.:443/public?query=one",
        &[ResourceUse::DataRelay, ResourceUse::Lookup],
    );
    let permits = config.prepare_resource_permission();
    for (url, expected) in [
        ("https://relay.example/", true),
        ("https://RELAY.EXAMPLE.:443/other?query=two#fragment", true),
        ("https://relay.example:444/", false),
        ("http://relay.example/", false),
        ("https://relay.example.evil/", false),
        ("https://user@relay.example/", false),
        ("https://:password@relay.example/", false),
    ] {
        let url = url.parse().unwrap();
        assert_eq!(permits(&url, ResourceUse::DataRelay), expected, "{url}");
        assert_eq!(permits(&url, ResourceUse::Lookup), expected, "{url}");
        assert!(!permits(&url, ResourceUse::Observation), "{url}");
    }
    let ipv6 = fixture_config("https://[::1]:444/path", &[ResourceUse::DataRelay]);
    let permits = ipv6.prepare_resource_permission();
    assert!(permits(&"https://[0:0:0:0:0:0:0:1]:444/other".parse().unwrap(), ResourceUse::DataRelay));
    assert!(!permits(&"https://[::1]:445/".parse().unwrap(), ResourceUse::DataRelay));
}

#[test]
fn prepared_permissions_keep_replacement_disables_and_startup_snapshot() {
    let mut config = fixture_config("http://bundled.example/", &[ResourceUse::DataRelay]);
    config.replacement = Some(vec![Resource {
        url: "https://Local.Example./some/path".into(),
        uses: [ResourceUse::DataRelay, ResourceUse::Lookup].into(),
        limitation: "replacement fixture".into(),
    }]);
    config.disabled.insert(("https://local.example/other".into(), ResourceUse::Lookup));
    let initial = config.prepare_resource_permission();
    let local = "https://local.example/".parse().unwrap();
    assert!(initial(&local, ResourceUse::DataRelay));
    assert!(!initial(&local, ResourceUse::Lookup));
    assert!(!initial(&"http://bundled.example/".parse().unwrap(), ResourceUse::DataRelay));
    config.disabled_uses.insert(ResourceUse::DataRelay);
    let disabled = config.prepare_resource_permission();
    assert!(!disabled(&local, ResourceUse::DataRelay));
    assert!(initial(&local, ResourceUse::DataRelay), "running endpoints retain their startup consent snapshot");
    config.disabled_uses.clear();
    config.replacement = Some(vec![]);
    assert!(!config.prepare_resource_permission()(&local, ResourceUse::DataRelay));
}

#[test]
fn prepared_permissions_keep_contact_default_port_disable_semantics() {
    for (scheme, port) in [
        ("mqtt", 1883),
        ("mqtts", 8883),
        ("irc", 6667),
        ("ircs", 6697),
        ("stun", 3478),
        ("stun+tcp", 3478),
    ] {
        let explicit = format!("{scheme}://broker.example:{port}/topic");
        let implicit = format!("{scheme}://BROKER.EXAMPLE./other");
        let mut config = fixture_config(&explicit, &[ResourceUse::Signaling, ResourceUse::Lookup]);
        config.disabled.insert((implicit.clone(), ResourceUse::Signaling));
        let permits = config.prepare_resource_permission();
        let explicit = explicit.parse().unwrap();
        assert!(!permits(&explicit, ResourceUse::Signaling));
        assert!(permits(&explicit, ResourceUse::Lookup));
        assert!(!permits(&implicit.parse().unwrap(), ResourceUse::Lookup), "configured resource origin spelling keeps its existing explicit-port distinction");
    }
}

#[test]
fn stun_disable_without_explicit_port_matches_default_3478() {
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![
            Resource {
                url: "stun://stun.cloudflare.com:3478/".into(),
                uses: [ResourceUse::Observation].into(),
                limitation: "udp stun".into(),
            },
            Resource {
                url: "stun+tcp://turn.cloudflare.com:3478/".into(),
                uses: [ResourceUse::Observation].into(),
                limitation: "tcp stun".into(),
            },
            Resource {
                url: "stun://stun.cloudflare.com:5349/".into(),
                uses: [ResourceUse::Observation].into(),
                limitation: "non-default port".into(),
            },
        ],
    });
    config.disabled.insert((
        "stun://stun.cloudflare.com".into(),
        ResourceUse::Observation,
    ));
    config.disabled.insert((
        "stun+tcp://turn.cloudflare.com/".into(),
        ResourceUse::Observation,
    ));
    assert!(!config.allows(
        "stun://stun.cloudflare.com:3478/",
        ResourceUse::Observation
    ));
    assert!(!config.allows(
        "stun+tcp://turn.cloudflare.com:3478/",
        ResourceUse::Observation
    ));
    assert!(config.allows(
        "stun://stun.cloudflare.com:5349/",
        ResourceUse::Observation
    ));
    assert_eq!(config.udp_stun_resources().len(), 1);
    assert_eq!(config.udp_stun_resources()[0].port(), Some(5349));
    assert!(config.tcp_stun_resources().is_empty());
}
