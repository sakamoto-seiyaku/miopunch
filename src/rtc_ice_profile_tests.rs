use crate::resources::{Resource, ResourceConfig, ResourceUse};
use crate::rtc_ice_profile::RtcIceProfile;

#[test]
fn explicit_observer_uses_existing_resource_identity_and_cannot_bypass_disabled_aliases() {
    let profile = RtcIceProfile {
        stun_servers: vec!["stun:198.18.0.10:3478".into()],
        candidate_addresses: vec![],
        ..Default::default()
    };
    assert_eq!(
        profile.observation_resources().unwrap(),
        ["stun://198.18.0.10:3478/".to_string()]
    );
    let mut configuration = ResourceConfig::default();
    configuration
        .import_trusted_replacement(vec![Resource {
            url: "stun://198.18.0.10:3478/".into(),
            uses: [ResourceUse::Observation].into(),
            limitation: "owned observation component".into(),
        }])
        .unwrap();
    assert!(configuration.allows("stun://198.18.0.10:3478/", ResourceUse::Observation));
    assert!(
        profile
            .check_allowed(&["stun://198.18.0.10:3478/".into()])
            .is_err()
    );
    assert!(
        profile
            .check_allowed(&["stun://198.18.0.10/ignored-path".into()])
            .is_err()
    );
}
