//! A password-protected receiver and the sender's side of RAOP Digest.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::receiver::{AirPlayReceiver, RaopReceiverProfile, ReceiverConfig, ReceiverEvent};

async fn receiver(profile: RaopReceiverProfile) -> (AirPlayReceiver, u16) {
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        port: 0,
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise: false,
        device_mac: Some([0x02, 0, 0, 0, 0, 1]),
        raop_profile: profile,
        password: Some("open sesame".to_string()),
        ..ReceiverConfig::default()
    });
    let mut events = receiver.subscribe();
    receiver.start().await.expect("start");
    let port = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ReceiverEvent::Started { port, .. } = events.recv().await.expect("event") {
                return port;
            }
        }
    })
    .await
    .expect("started");
    (receiver, port)
}

async fn connect(port: u16, password: Option<&str>) -> Result<(), airplay2::AirPlayError> {
    let device = airplay2::AirPlayDevice {
        id: "protected".into(),
        name: "protected".into(),
        model: None,
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        capabilities: airplay2::DeviceCapabilities::default(),
        raop_port: Some(port),
        raop_capabilities: None,
        txt_records: std::collections::HashMap::new(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let mut client = airplay2::UnifiedAirPlayClient::with_config(airplay2::ClientConfig {
        preferred_protocol: airplay2::PreferredProtocol::ForceRaop,
        raop: airplay2::RaopClientConfig {
            unencrypted_pcm: true,
            password: password.map(str::to_string),
            ..Default::default()
        },
        ..Default::default()
    });
    client.connect(device).await?;
    client.set_volume(0.5).await?;
    client.disconnect().await
}

#[tokio::test]
async fn only_the_right_password_gets_in() {
    for profile in [
        RaopReceiverProfile::Generic,
        RaopReceiverProfile::AirPortExpressGen1Draft,
    ] {
        let (mut server, port) = receiver(profile).await;
        for wrong in [None, Some("guess")] {
            let error = connect(port, wrong).await.expect_err("refused");
            assert!(
                matches!(error, airplay2::AirPlayError::AuthenticationFailed { .. }),
                "{profile:?}: {error}"
            );
        }
        connect(port, Some("open sesame"))
            .await
            .unwrap_or_else(|error| panic!("{profile:?}: {error}"));
        server.stop().await.expect("stop");
    }
}
