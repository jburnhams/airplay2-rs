use airplay2::discovery::advertiser::{
    RaopAdvertisementProfile, RaopCapabilities, ReceiverStatusFlags, TxtRecordBuilder,
};

#[test]
fn observed_gen1_txt_is_exact_and_generic_stays_unchanged() {
    let capabilities = RaopCapabilities {
        model: "AirPort4,107".to_string(),
        ..Default::default()
    };
    let status = ReceiverStatusFlags::default();
    let records = TxtRecordBuilder::from_capabilities_for_profile(
        &capabilities,
        &status,
        RaopAdvertisementProfile::AirPortExpressGen1Draft,
    )
    .build_map();

    let observed = [
        ("txtvers", "1"),
        ("am", "AirPort4,107"),
        ("fv", "78100.3"),
        ("vs", "105.1"),
        ("vn", "65537"),
        ("ch", "2"),
        ("cn", "0,1"),
        ("et", "0,1"),
        ("da", "true"),
        ("ek", "1"),
        ("pw", "false"),
        ("sf", "0x5"),
        ("sr", "44100"),
        ("ss", "16"),
        ("sv", "false"),
        ("tp", "TCP,UDP"),
    ];
    assert_eq!(records.len(), observed.len());
    for (key, value) in observed {
        assert_eq!(
            records.get(key),
            Some(&value.to_string()),
            "unexpected {key}"
        );
    }
    assert!(!records.contains_key("ft"));
    assert!(!records.contains_key("md"));

    let generic = TxtRecordBuilder::from_capabilities(&capabilities, &status).build_map();
    assert_eq!(generic["tp"], "UDP");
    assert_eq!(generic["vn"], "1");
    assert_eq!(generic["am"], "AirPort4,107");
    assert!(generic.contains_key("md"));
    assert!(generic.contains_key("ft"));
}

#[test]
fn discovery_evidence_is_sanitized_and_explicitly_partial() {
    const FILE: &str =
        "tests/captures/airport-express-gen1/airtunes-105.1/discovery-observation.json";
    let text = std::fs::read_to_string(FILE).unwrap();
    let document: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(document["qualified_surrogate"], false);
    assert_eq!(document["txt"]["am"], "AirPort4,107");
    assert_eq!(document["txt"]["vs"], "105.1");
    assert_eq!(document["txt"]["tp"], "TCP,UDP");
    assert_eq!(document["txt"]["ek"], "1");
    assert_eq!(
        document["omitted_by_hardware"],
        serde_json::json!(["ft", "md"])
    );
    for forbidden in ["funkit", "BEGIN PRIVATE KEY", "192.168.", "cats", "@"] {
        assert!(
            !text.contains(forbidden),
            "excluded device material found: {forbidden}"
        );
    }
}
