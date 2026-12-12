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
        let parsed = url.parse().unwrap();
        for (usage, allowed) in [
            (ResourceUse::DataRelay, expected),
            (ResourceUse::Lookup, expected),
            (ResourceUse::Observation, false),
        ] {
            assert_eq!(config.allows(url, usage), allowed, "{url}");
            assert_eq!(permits(&parsed, usage), allowed, "{url}");
        }
    }
    let ipv6 = fixture_config("https://[::1]:444/path", &[ResourceUse::DataRelay]);
    let permits = ipv6.prepare_resource_permission();
    assert!(permits(
        &"https://[0:0:0:0:0:0:0:1]:444/other".parse().unwrap(),
        ResourceUse::DataRelay
    ));
    assert!(!permits(
        &"https://[::1]:445/".parse().unwrap(),
        ResourceUse::DataRelay
    ));
}

#[test]
fn prepared_permissions_keep_replacement_disables_and_startup_snapshot() {
    let mut config = fixture_config("http://bundled.example/", &[ResourceUse::DataRelay]);
    config.replacement = Some(vec![Resource {
        url: "https://Local.Example./some/path".into(),
        uses: [ResourceUse::DataRelay, ResourceUse::Lookup].into(),
        limitation: "replacement fixture".into(),
    }]);
    config
        .disabled
        .insert(("https://local.example/other".into(), ResourceUse::Lookup));
    let initial = config.prepare_resource_permission();
    let local = "https://local.example/".parse().unwrap();
    assert!(initial(&local, ResourceUse::DataRelay));
    assert!(!initial(&local, ResourceUse::Lookup));
    assert!(!initial(
        &"http://bundled.example/".parse().unwrap(),
        ResourceUse::DataRelay
    ));
    config.disabled_uses.insert(ResourceUse::DataRelay);
    let disabled = config.prepare_resource_permission();
    assert!(!disabled(&local, ResourceUse::DataRelay));
    assert!(
        initial(&local, ResourceUse::DataRelay),
        "running endpoints retain their startup consent snapshot"
    );
    config.disabled_uses.clear();
    config.replacement = Some(vec![]);
    assert!(!config.prepare_resource_permission()(
        &local,
        ResourceUse::DataRelay
    ));
}

#[test]
fn native_policy_and_startup_snapshot_agree_on_port_and_purpose() {
    use ResourceUse::{DataRelay, Lookup, Observation, Signaling};

    for scheme in ["stun", "stun+tcp"] {
        for grant in ["", ":3478", ":5349"] {
            let resource = format!("{scheme}://Observer.Example.{grant}/one");
            for deny in [None, Some(""), Some(":3478"), Some(":5349")] {
                let mut config = fixture_config(&resource, &[Observation, Signaling, Lookup]);
                config.disabled_uses.insert(Lookup);
                if let Some(port) = deny {
                    config
                        .disabled
                        .insert((format!("{scheme}://observer.example{port}"), Observation));
                }
                let snapshot = config.prepare_resource_permission();
                for port in ["", ":3478", ":5349"] {
                    let target = format!("{scheme}://observer.example{port}/other");
                    let relay = target.parse().unwrap();
                    let denied = deny.is_some_and(|p| (p == ":5349") == (port == ":5349"));
                    for (usage, expected) in [
                        (Observation, port == grant && !denied),
                        (Signaling, port == grant),
                        (Lookup, false),
                        (DataRelay, false),
                    ] {
                        assert_eq!(
                            config.allows(&target, usage),
                            expected,
                            "{target} {usage:?}"
                        );
                        assert_eq!(snapshot(&relay, usage), expected, "{target} {usage:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn numeric_host_alias_cannot_widen_a_send_grant_or_bypass_a_denial() {
    let unusual = "https://127.1../";
    let canonical = "https://127.0.0.1/";
    let mut config = fixture_config(unusual, &[ResourceUse::Lookup]);
    for deny in [false, true] {
        if deny {
            config
                .disabled
                .insert((canonical.into(), ResourceUse::Lookup));
        }
        let snapshot = config.prepare_resource_permission();
        for (target, allowed) in [(unusual, !deny), (canonical, false)] {
            assert_eq!(config.allows(target, ResourceUse::Lookup), allowed);
            assert_eq!(
                snapshot(&target.parse().unwrap(), ResourceUse::Lookup),
                allowed
            );
        }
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
    assert!(!config.allows("stun://stun.cloudflare.com:3478/", ResourceUse::Observation));
    assert!(!config.allows(
        "stun+tcp://turn.cloudflare.com:3478/",
        ResourceUse::Observation
    ));
    assert!(config.allows("stun://stun.cloudflare.com:5349/", ResourceUse::Observation));
    assert_eq!(config.udp_stun_resources().len(), 1);
    assert_eq!(config.udp_stun_resources()[0].port(), Some(5349));
    assert!(config.tcp_stun_resources().is_empty());
}
