use std::collections::BTreeSet;

use serde_json::Value;

fn field<'a>(object: &'a Value, name: &str) -> &'a Value {
    object.get(name).unwrap_or_else(|| panic!("missing {name}"))
}

fn uint(object: &Value, name: &str) -> u64 {
    field(object, name)
        .as_u64()
        .unwrap_or_else(|| panic!("{name} is not a nonnegative integer"))
}

#[test]
fn gen1_semantic_profile_preserves_partial_evidence_and_secrets_are_absent() {
    let document = include_str!("captures/airport-express-gen1/airtunes-105.1/manifest.json");
    let manifest: Value = serde_json::from_str(document).expect("valid semantic profile");
    assert_eq!(field(&manifest, "schema"), "raop-semantic-profile-v1");
    assert_eq!(
        field(&manifest, "profile"),
        "airport-express-gen1-airtunes-105.1"
    );
    assert_eq!(field(&manifest, "qualification"), "partial");
    assert_eq!(
        field(&manifest, "requires_hardware_for_media_verification"),
        true
    );
    assert_eq!(
        field(&manifest, "provenance")["model"],
        Value::String("AirPort4,107".into())
    );
    assert_eq!(field(&manifest, "provenance")["firmware"], "78100.3");
    assert_eq!(field(&manifest, "provenance")["server"], "AirTunes/105.1");
    assert_eq!(
        field(&manifest, "provenance")["source_report_sha256"]
            .as_str()
            .map(str::len),
        Some(64)
    );
    assert!(!document.contains("authorization"));
    assert!(!document.contains("rsaaeskey"));
    assert!(!document.contains("aesiv"));
    assert!(!document.contains("password"));
    assert!(!document.contains("192.168."));
    assert!(!document.contains("capture_file"));

    let scenarios = field(&manifest, "scenarios")
        .as_array()
        .expect("scenario array");
    assert_eq!(scenarios.len(), 12);
    let mut seen = BTreeSet::new();
    let mut tone_passes = 0;
    let mut tone_failures = 0;
    for scenario in scenarios {
        let name = field(scenario, "case").as_str().expect("case name");
        assert!(seen.insert(name), "duplicate case {name}");
        let codec = field(scenario, "codec").as_str().expect("codec name");
        assert!(matches!(codec, "alac" | "pcm"));
        let pass = &scenario["tone_observation"];
        assert_eq!(
            pass["pass"].as_bool(),
            Some(name != "zero_start_latency" && name != "quarter_second_start_latency")
        );
        if pass["pass"].as_bool() == Some(true) {
            tone_passes += 1;
        } else {
            tone_failures += 1;
        }
        // An explicit bounded RECORD timeout never becomes an invented 200.
        if field(scenario, "record_timeout").as_bool() == Some(true) {
            assert!(
                field(scenario, "record_status").is_null(),
                "{name} invented RECORD acknowledgement"
            );
        }
        let _ = uint(scenario, "audio_frames");
        for (method, status) in field(scenario, "negotiation")
            .as_array()
            .expect("negotiation array")
            .iter()
            .map(|row| {
                let row = row.as_array().expect("negotiation tuple");
                (row[0].as_str().expect("method"), row[1].as_u64())
            })
        {
            assert!(matches!(
                method,
                "options" | "announce" | "setup" | "safe_volume" | "pause" | "flush" | "record"
            ));
            if let Some(status) = status {
                assert!((200..=599).contains(&status));
            }
        }
        for metric in ["left_440", "left_880", "right_440", "right_880"] {
            if let Some(value) = scenario["tone_observation"]["metrics"].get(metric) {
                assert!(
                    value
                        .as_f64()
                        .is_some_and(|value| value.is_finite() && value >= 0.0)
                );
            }
        }
        assert!(uint(scenario, "timing_responses") <= uint(scenario, "timing_requests"));
        for field_name in [
            "reordered_frames_sent",
            "duplicate_frames_sent",
            "recovery_responses_sent",
        ] {
            let value = field(scenario, field_name);
            if field_name == "reordered_frames_sent" {
                assert!(
                    value.is_boolean() || value.is_null(),
                    "invalid {name} boolean/{field_name}"
                );
            } else {
                assert!(
                    value.is_u64() || value.is_null(),
                    "invalid {name} counter/{field_name}"
                );
            }
        }
    }
    assert_eq!(tone_passes, 10);
    assert_eq!(tone_failures, 2);
}

#[test]
fn own_tone_reference_is_partial_and_does_not_invent_timing_or_secrets() {
    let document = include_str!("captures/airport-express-gen1/reference-own_tone29.4.json");
    let profile: Value = serde_json::from_str(document).expect("valid independent observation");
    assert_eq!(field(&profile, "qualification"), "partial");
    assert_eq!(field(&profile, "sender"), "owntone/29.4");
    assert_eq!(field(&profile, "audio_verified"), false);
    assert_eq!(profile["current_failure"]["record_status"], 500);
    assert!(
        profile["current_failure"]["record_response_ms"]
            .as_u64()
            .is_some_and(|milliseconds| milliseconds > 0 && milliseconds <= 180_000)
    );
    for response in profile["captured_rtsp"]
        .as_object()
        .expect("captured RTSP status map")
        .values()
        .flat_map(|comments| comments.as_array().expect("captured RTSP list"))
    {
        assert!((200..=599).contains(&uint(response, "status")));
        let milliseconds = &response["response_ms"];
        assert!(
            milliseconds.is_null() || milliseconds.as_u64().is_some_and(|value| value <= 180_000)
        );
    }
    for forbidden in [
        "authorization",
        "rsaaeskey",
        "aesiv",
        "private-key",
        "192.168.",
        "password",
    ] {
        assert!(!document.contains(forbidden));
    }
}

#[test]
fn third_party_reference_is_scoped_to_owned_loopback() {
    let profile: Value = serde_json::from_str(include_str!(
        "captures/owned-receiver/node-airtunes2-local.json"
    ))
    .expect("third-party semantic profile must parse");
    assert_eq!(profile["qualifier"], "owned_loopback_interop");
    assert_eq!(profile["physical_device_verified"], false);
    assert_eq!(profile["qualified_surrogate"], false);
    assert_eq!(profile["replayable_full_corpus"], false);
    assert_eq!(profile["mdns_advertisement"], false);
    assert_eq!(
        profile["source"]["commit"],
        "791e363aed08f7e6ed8024cf2ba3db3ba74d5310"
    );

    let cases = profile["cases"].as_array().expect("independent cases");
    assert_eq!(cases.len(), 3);
    for case in cases.iter().filter(|case| case["type"] == "positive") {
        let audio = &case["decoded_audio"];
        assert_eq!(audio["sample_rate"], 44_100);
        assert_eq!(audio["channels"], 2);
        assert!(audio["stereo_frames"].as_u64().unwrap() > 200_000);
        assert_eq!(audio["concealed_packets"], 0);
        assert!(audio["left_440_power"].as_f64().unwrap() > 1_000_000.0);
        assert!(audio["right_880_power"].as_f64().unwrap() > 1_000_000.0);
        assert!(audio["left_880_power"].as_f64().unwrap() < 100.0);
        assert_eq!(audio["verified_stereo"], true);
        for expected_cseq in 1..=5 {
            assert_eq!(case["responses"][expected_cseq - 1]["cseq"], expected_cseq);
            assert_eq!(case["responses"][expected_cseq - 1]["status"], 200);
        }
    }

    let failure = &cases[1];
    assert_eq!(failure["type"], "negative");
    assert_eq!(failure["responses"][0]["status"], 200);
    assert_eq!(failure["responses"][1]["method"], "ANNOUNCE");
    assert_eq!(failure["responses"][1]["status"], 400);
    assert_eq!(failure["fixed_legacy_device_key_qualification"], false);
    assert!(
        failure["outcome"]
            .as_str()
            .unwrap()
            .contains("decryption failed")
    );

    fn has_credential_keys(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().any(|(key, value)| {
                let key = key.to_ascii_lowercase();
                key.contains("password")
                    || key.contains("secret")
                    || key.contains("private_key")
                    || key.contains("rsaaeskey")
                    || key == "aesiv"
                    || has_credential_keys(value)
            }),
            Value::Array(items) => items.iter().any(has_credential_keys),
            _ => false,
        }
    }
    assert!(!has_credential_keys(&profile));
}

#[test]
fn semantic_source_corresponds_to_the_preserved_private_report_when_available() {
    let manifest: Value = serde_json::from_str(include_str!(
        "captures/airport-express-gen1/airtunes-105.1/manifest.json"
    ))
    .unwrap();
    let local = std::path::Path::new("target/raop-fuzz/1797773748458/results.json");
    if local.exists() {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(std::fs::read(local).unwrap()));
        assert_eq!(
            digest,
            field(&manifest, "provenance")["source_report_sha256"]
        );
    }
    // raw audio/reference availability is not inferred: it's explicitly outside this semantic
    // fixture.
    assert!(
        field(&manifest, "requires_hardware_for_media_verification")
            .as_bool()
            .unwrap()
    );
}

#[test]
fn measured_recovery_matrix_retains_negative_forms_and_audio_gate() {
    let artifact =
        include_str!("captures/airport-express-gen1/airtunes-105.1/recovery-calibration.json");
    assert!(
        artifact.contains("qualified_surrogate\": false")
            && !artifact.contains("qualified_surrogate\": true")
    );
    for forbidden in ["PRIVATE KEY", "192.168.", "capture_file", "rsaaeskey"] {
        assert!(
            !artifact.contains(forbidden),
            "private content: {forbidden}"
        );
    }
    let root: Value = serde_json::from_str(artifact).expect("recovery evidence must be valid");
    let hardware = field(&root, "hardware");
    assert_eq!(field(hardware, "qualified_surrogate"), false);
    let cases = field(hardware, "cases").as_array().unwrap();
    assert_eq!(cases.len(), 9);
    let mut requests = 0_u64;
    let mut full_original_requests = 0_u64;
    for case in cases {
        assert_eq!(field(case, "record_status"), 200);
        assert_eq!(field(case, "physical_tone_pass"), true);
        assert_eq!(
            field(case, "timing_responses"),
            field(case, "timing_requests")
        );
        assert!(uint(case, "timing_requests") > 0);
        assert_eq!(field(case, "malformed_recovery_requests"), 0);
        assert_eq!(field(case, "recovery_audio_verified"), false);
        assert_eq!(
            field(case, "measured")["recovery_marker"]["observed"],
            false
        );
        let count = uint(case, "recovery_request_count");
        requests += count;
        let observations = field(case, "recovery_request_observations")
            .as_array()
            .unwrap();
        assert_eq!(count as usize, observations.len());
        for request in observations {
            assert_eq!(field(request, "datagram_len"), 8);
            assert_eq!(field(request, "control_length_words"), 1);
            assert_eq!(field(request, "count"), 1);
            assert!(uint(request, "first_sequence") > 0);
            assert!(field(request, "optional_ntp_seconds").is_null());
            assert!(field(request, "optional_ntp_fraction").is_null());
        }
        if field(case, "recovery_response_format") == "full_original" {
            assert_eq!(uint(case, "recovery_responses_sent"), count);
            full_original_requests += count;
        }
    }
    assert_eq!(requests, 197);
    assert_eq!(full_original_requests, 21);
    for (name, count) in [
        ("recovery_gap_1_observe", 5),
        ("recovery_gap_4_observe", 20),
        ("recovery_gap_16_observe", 79),
        ("recovery_gap_1_full_original", 1),
        ("recovery_gap_4_full_original", 4),
        ("recovery_gap_16_full_original", 16),
        ("recovery_gap_1_suffix_original", 36),
        ("recovery_gap_4_suffix_original", 20),
        ("recovery_gap_16_suffix_original", 16),
    ] {
        assert_eq!(
            field(
                cases
                    .iter()
                    .find(|case| field(case, "name") == name)
                    .unwrap(),
                "recovery_request_count"
            ),
            count
        );
    }
}

#[test]
fn current_physical_and_draft_evidence_keeps_scope_and_faults() {
    let physical: Value = serde_json::from_str(include_str!(
        "captures/airport-express-gen1/airtunes-105.1/current-observations.json"
    ))
    .expect("the required current physical semantic corpus must exist");
    assert_eq!(physical["qualification"], "partial");
    assert_eq!(physical["qualified_surrogate"], false);
    assert_eq!(physical["source_kind"], "physical_reference");
    let cases = physical["scenarios"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    let audible = cases
        .iter()
        .filter(|scenario| scenario["physical_tone_verified"] == true)
        .collect::<Vec<_>>();
    assert_eq!(audible.len(), 4);
    for scenario in audible {
        let measured = &scenario["tone_metrics"];
        assert!(
            measured["left_440"].as_f64().unwrap() > 30.0 * measured["left_880"].as_f64().unwrap()
        );
        assert!(
            measured["right_880"].as_f64().unwrap()
                > 30.0 * measured["right_440"].as_f64().unwrap()
        );
    }
    for scenario in cases.iter().filter(|case| case["dropped_packet"] == true) {
        assert!(scenario["recovery_requests"].as_array().unwrap().is_empty());
        assert_eq!(scenario["recovery_responses_sent"], 0);
    }
    let controls = cases
        .iter()
        .map(|scenario| {
            (
                scenario["name"].as_str().unwrap(),
                &scenario["control_responses"],
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(controls["native_pause"]["pause"], 501);
    assert_eq!(controls["flush_then_record"]["flush"], 200);
    assert_eq!(controls["flush_then_record"]["resume_record"], 455);

    let draft: Value = serde_json::from_str(include_str!(
        "captures/airport-express-gen1/airtunes-105.1/draft-local-manifest.json"
    ))
    .expect("the required independent local interoperability evidence must exist");
    assert_eq!(draft["receiver_profile"], "airport_express_gen1_draft");
    assert_eq!(draft["qualified_surrogate"], false);
    assert_eq!(draft["physical_device_qualified"], false);
    assert_eq!(
        draft["sender"]["public_commit"],
        "791e363aed08f7e6ed8024cf2ba3db3ba74d5310"
    );
    let audio = &draft["scenario"]["decoded_audio"];
    assert!(audio["stereo_frames"].as_u64().unwrap() > 200_000);
    assert_eq!(audio["concealed_packets"], 0);
    assert!(audio["left_440_power"].as_f64().unwrap() > 1_000_000.0);
    assert!(audio["right_880_power"].as_f64().unwrap() > 1_000_000.0);
    assert_eq!(audio["left_880_power"], 0.0);
    assert_eq!(audio["verified_stereo"], true);
    for response in draft["scenario"]["response_sequence"].as_array().unwrap() {
        assert_eq!(response["status"], 200);
    }

    for text in [
        include_str!("captures/airport-express-gen1/airtunes-105.1/current-observations.json"),
        include_str!("captures/airport-express-gen1/airtunes-105.1/draft-local-manifest.json"),
    ] {
        for forbidden in ["rsaaeskey", "aesiv", "authorization", "192.168."] {
            assert!(
                !text.contains(forbidden),
                "sensitive profile material: {forbidden}"
            );
        }
    }
}

#[test]
fn differential_artifact_retains_actual_matches_and_the_audio_disagreement() {
    let report: Value = serde_json::from_str(include_str!(
        "captures/airport-express-gen1/airtunes-105.1/draft-differential.json"
    ))
    .expect("the required measured differential artifact must exist");
    assert_eq!(report["qualification"], "partial");
    assert_eq!(report["qualified_surrogate"], false);
    let cases = report["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 9);
    let matches = cases
        .iter()
        .filter(|case| case["normalized_control_comparison_matches"] == true)
        .count();
    assert_eq!(matches, 8);
    assert_eq!(report["matching_control_cases"], matches);
    assert_eq!(report["total_cases"], cases.len());

    for case in cases {
        assert_eq!(case["draft_decoded_audio"]["physical_line_in"], false);
        assert_eq!(case["draft_decoded_audio"]["verified_stereo"], true);
        assert!(
            case["draft_decoded_audio"]["stereo_frames"]
                .as_u64()
                .unwrap()
                >= 2_000
        );
        assert!(
            case["draft_decoded_audio"]["left_440_power"]
                .as_f64()
                .unwrap()
                > 1_000.0
        );
        assert!(
            case["draft_decoded_audio"]["right_880_power"]
                .as_f64()
                .unwrap()
                > 1_000.0
        );
        assert_eq!(case["physical"]["record_status"], 200);
        assert_eq!(case["draft"]["record_status"], 200);
        assert_eq!(case["physical"]["record_timeout"], false);
        assert_eq!(case["draft"]["record_timeout"], false);
    }

    let duplicates = cases
        .iter()
        .filter(|case| case["case"] == "duplicate_frame_with_clock")
        .collect::<Vec<_>>();
    assert_eq!(duplicates.len(), 2);
    assert!(duplicates.iter().any(|case| {
        case["physical_audio_verified"] == false
            && case["normalized_control_comparison_matches"] == false
    }));
    assert!(duplicates.iter().any(|case| {
        case["physical_audio_verified"] == true
            && case["normalized_control_comparison_matches"] == true
    }));

    for (name, expected) in [
        (
            "pause_resume_with_clock",
            serde_json::json!([["pause", 501]]),
        ),
        (
            "flush_resume_with_clock",
            serde_json::json!([["flush", 200], ["resume", 455]]),
        ),
    ] {
        let case = cases
            .iter()
            .find(|case| case["case"] == name)
            .expect("required control scenario must remain in the differential");
        for receiver in ["physical", "draft"] {
            assert_eq!(
                &case[receiver]["control_responses"], &expected,
                "{receiver}'s exact response sequence changed for {name}"
            );
        }
    }
    let text = std::fs::read_to_string(
        "tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json",
    )
    .unwrap();
    for forbidden in ["rsaaeskey", "aesiv", "192.168.", "BEGIN PRIVATE KEY"] {
        assert!(!text.contains(forbidden));
    }
}
