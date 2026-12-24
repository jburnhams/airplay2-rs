// tests/raop_auth_integration.rs

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::protocol::raop::{build_response_message, generate_challenge, generate_response};

#[test]
fn test_simulated_airplay1_auth() {
    // Simulate client-server authentication

    // Server has private key
    let server_key = RaopRsaPrivateKey::generate().unwrap();
    let server_ip: std::net::IpAddr = "192.168.1.50".parse().unwrap();
    let server_mac = [0x00, 0x50, 0xC2, 0x12, 0xA2, 0x3F];

    // Client generates challenge
    let challenge = generate_challenge();

    // Server generates response
    let response = generate_response(&server_key, &challenge, &server_ip, &server_mac).unwrap();

    // In real scenario, client would verify with Apple's public key
    // Here we verify with the test server's public key
    let public = server_key.public_key();

    use base64::Engine;
    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::signature::Verifier;
    use sha1::Sha1;

    let sig_bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&response)
        .unwrap();
    let verifying_key = VerifyingKey::<Sha1>::new(public);
    let sig = Signature::try_from(sig_bytes.as_slice()).unwrap();

    let message = build_response_message(&challenge, &server_ip, &server_mac);

    verifying_key.verify(&message, &sig).unwrap();
}

#[test]
fn configured_peer_signature_is_verified_without_an_auth_fallback() {
    use airplay2::protocol::raop::{RaopRtspSession, generate_response_unprefixed};
    use airplay2::protocol::rtsp::{Headers, Method, RtspResponse, StatusCode};

    fn signed_options(
        receiver_key: &RaopRsaPrivateKey,
        signing_key: &RaopRsaPrivateKey,
    ) -> (RaopRtspSession, RtspResponse) {
        use base64::Engine as _;

        let ip = std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST);
        let mac = [0x02, 0, 0, 0, 0, 1];
        let mut session = RaopRtspSession::new("127.0.0.1", 5000)
            .with_rsa_public_key(receiver_key.public_key())
            .with_expected_server_mac(mac);
        let request = session.options_request();
        let header = request.headers.get("Apple-Challenge").unwrap();
        let challenge = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(header)
            .unwrap();
        let response_value =
            generate_response_unprefixed(signing_key, &challenge, &ip, &mac).unwrap();
        let mut headers = Headers::new();
        headers.insert("CSeq", request.headers.cseq().unwrap().to_string());
        headers.insert("Apple-Response", &response_value);
        (
            session,
            RtspResponse {
                version: "RTSP/1.0".into(),
                status: StatusCode::OK,
                reason: "OK".into(),
                headers,
                body: Vec::new(),
            },
        )
    }

    let receiver_key = RaopRsaPrivateKey::generate().unwrap();
    let (mut accepted, response) = signed_options(&receiver_key, &receiver_key);
    accepted
        .process_response(Method::Options, &response)
        .unwrap();

    let different_key = RaopRsaPrivateKey::generate().unwrap();
    let (mut rejected, response) = signed_options(&receiver_key, &different_key);
    assert!(
        rejected
            .process_response(Method::Options, &response)
            .is_err()
    );

    let (mut missing, mut response) = signed_options(&receiver_key, &receiver_key);
    response.headers.remove("Apple-Response");
    assert!(response.headers.get("Apple-Response").is_none());
    assert!(
        missing
            .process_response(Method::Options, &response)
            .is_err()
    );

    // Preserve the legacy behavior only when peer verification is not configured.
    let mut legacy = RaopRtspSession::new("127.0.0.1", 5000);
    let mut headers = Headers::new();
    headers.insert("Apple-Response", "legacy-unverified-value");
    let response = RtspResponse {
        version: "RTSP/1.0".into(),
        status: StatusCode::OK,
        reason: "OK".into(),
        headers,
        body: Vec::new(),
    };
    legacy.process_response(Method::Options, &response).unwrap();
}

#[test]
fn discovered_peer_identity_is_explicit_and_never_guessed() {
    use airplay2::AirPlayDevice;
    use airplay2::protocol::raop::RaopRtspSession;

    let mut device = AirPlayDevice {
        id: "02:01:02:03:04:05".to_string(),
        name: "Loopback reference".to_string(),
        model: Some("AirPort4,107".to_string()),
        addresses: vec![std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST)],
        port: 5000,
        capabilities: airplay2::DeviceCapabilities::default(),
        raop_port: Some(5000),
        raop_capabilities: None,
        txt_records: Default::default(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    assert_eq!(device.raop_peer_mac(), Some([2, 1, 2, 3, 4, 5]));
    RaopRtspSession::new("127.0.0.1", 5000)
        .with_discovered_peer(&device)
        .expect("a validated discovery identity must construct the strict verifier");

    device.id = "unnamed-local-service".to_string();
    assert!(device.raop_peer_mac().is_none());
    assert!(
        RaopRtspSession::new("127.0.0.1", 5000)
            .with_discovered_peer(&device)
            .is_err()
    );
}
