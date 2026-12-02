use base64::Engine;

use crate::receiver::ap2::advertisement::{Ap2TxtRecord, txt_keys};
use crate::receiver::ap2::config::Ap2Config;

#[test]
fn test_txt_record_contains_required_fields() {
    let config = Ap2Config::new("Test Speaker");
    let public_key = [0x42u8; 32];
    let txt = Ap2TxtRecord::from_config(&config, &public_key);

    // Required fields
    assert!(txt.get(txt_keys::DEVICE_ID).is_some());
    assert!(txt.get(txt_keys::FEATURES).is_some());
    assert!(txt.get(txt_keys::STATUS_FLAGS).is_some());
    assert!(txt.get(txt_keys::PUBLIC_KEY).is_some());
    assert!(txt.get(txt_keys::PAIRING_IDENTITY).is_some());
    assert!(txt.get(txt_keys::MODEL).is_some());
}

#[test]
fn test_feature_flags_in_txt() {
    let mut config = Ap2Config::new("Test Speaker");
    config.multi_room_enabled = true;

    let txt = Ap2TxtRecord::from_config(&config, &[0u8; 32]);
    let features = txt.get(txt_keys::FEATURES).unwrap();

    // Should have two hex values
    assert!(features.contains(','));
    assert!(features.starts_with("0x") || features.starts_with("0X"));
}

#[test]
fn test_password_flag_in_status() {
    let mut config = Ap2Config::new("Test Speaker");
    config.password = Some("secret".to_string());

    let txt = Ap2TxtRecord::from_config(&config, &[0u8; 32]);
    let flags_str = txt.get(txt_keys::STATUS_FLAGS).unwrap();

    // Parse flags and check password bit (bit 4)
    let flags = u32::from_str_radix(flags_str.trim_start_matches("0x"), 16).unwrap();
    assert!((flags & (1 << 4)) != 0, "Password flag should be set");
}

#[test]
fn test_public_key_base64_encoded() {
    let config = Ap2Config::new("Test Speaker");
    let public_key = [0xAB; 32];
    let txt = Ap2TxtRecord::from_config(&config, &public_key);

    let pk_b64 = txt.get(txt_keys::PUBLIC_KEY).unwrap();

    // Verify it's valid base64 and decodes to 32 bytes
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(pk_b64)
        .expect("Should be valid base64");

    assert_eq!(decoded.len(), 32);
    assert_eq!(decoded, public_key.to_vec());
}

#[test]
fn test_airport_express_gen2_mdns_airplay_and_raop_txt_match_hardware() {
    let config = Ap2Config::airport_express_gen2("bedroom");
    let public_key = [0xCDu8; 32];

    let ap2_txt = Ap2TxtRecord::from_config(&config, &public_key);
    assert_eq!(ap2_txt.get(txt_keys::MODEL), Some("AirPort10,115"));
    assert_eq!(ap2_txt.get(txt_keys::MANUFACTURER), Some("Apple Inc."));
    assert_eq!(ap2_txt.get(txt_keys::FIRMWARE_VERSION), Some("p20.78100.3"));
    assert_eq!(ap2_txt.get(txt_keys::SOURCE_VERSION), Some("366.0"));
    assert_eq!(ap2_txt.get(txt_keys::FEATURES), Some("0x445D0A00,0x1C340"));
    assert_eq!(ap2_txt.get(txt_keys::REQUIRED_SENDER), Some("0x0"));
    assert_eq!(ap2_txt.get(txt_keys::GROUP_CONTAINS_LEADER), Some("0"));
    assert_eq!(
        ap2_txt.get(txt_keys::PUBLIC_KEY),
        Some(hex::encode(public_key).as_str())
    );

    let raop_txt = Ap2TxtRecord::raop_from_config(&config, &public_key);
    assert_eq!(raop_txt.get("cn"), Some("0,1"));
    assert_eq!(raop_txt.get("et"), Some("0,4"));
    assert_eq!(raop_txt.get("ft"), Some("0x445D0A00,0x1C340"));
    assert_eq!(raop_txt.get("fv"), Some("p20.78100.3"));
    assert_eq!(raop_txt.get("am"), Some("AirPort10,115"));
    assert_eq!(raop_txt.get("vs"), Some("366.0"));
    assert_eq!(raop_txt.get("pk"), Some(hex::encode(public_key).as_str()));
}
