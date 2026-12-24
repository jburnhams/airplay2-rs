mod client_tests;
mod protocol_tests;
mod raop_streaming_test;
mod unified_tests;

#[test]
fn unencrypted_pcm_is_dropped_only_for_devices_which_rule_it_out() {
    use crate::types::raop::{RaopCapabilities, RaopCodec, RaopEncryption};
    use crate::types::{AirPlayDevice, DeviceCapabilities};

    let device = |capabilities: Option<RaopCapabilities>| AirPlayDevice {
        id: "test".into(),
        name: "test".into(),
        model: None,
        addresses: Vec::new(),
        port: 5000,
        capabilities: DeviceCapabilities::default(),
        raop_port: Some(5000),
        raop_capabilities: capabilities,
        txt_records: std::collections::HashMap::new(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let caps = |codecs: &[RaopCodec], encryption: &[RaopEncryption]| {
        device(Some(RaopCapabilities {
            codecs: codecs.to_vec(),
            encryption_types: encryption.to_vec(),
            ..RaopCapabilities::default()
        }))
    };
    let accepts = super::accepts_unencrypted_pcm;

    assert!(super::RaopClientConfig::default().unencrypted_pcm);
    assert!(accepts(&device(None)));
    assert!(accepts(&caps(
        &[RaopCodec::Pcm, RaopCodec::Alac],
        &[RaopEncryption::None, RaopEncryption::Rsa],
    )));
    assert!(!accepts(&caps(&[RaopCodec::Pcm], &[RaopEncryption::Rsa])));
    assert!(!accepts(&caps(&[RaopCodec::Alac], &[RaopEncryption::None])));
}
