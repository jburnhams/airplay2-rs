use std::time::Duration;

use airplay2::discovery::advertiser::format_mac_for_service;
use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::receiver::{AirPlayReceiver, RaopReceiverProfile, ReceiverConfig};
use futures::StreamExt;

/// Opt-in local discovery qualification. Ordinary CI uses the deterministic TXT
/// and semantic-profile tests instead of depending on host multicast behavior.
#[tokio::test]
async fn selected_discovery_profile_is_actually_advertised()
-> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("RAOP_TEST_MDNS").as_deref() != Ok("1") {
        return Ok(());
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter("airplay2=debug")
        .with_test_writer()
        .try_init();

    const MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0xfa];
    let name = "gen1-discovery-validation";
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let mut receiver_events = daemon.browse("_raop._tcp.local.")?.into_stream();
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        name: name.to_string(),
        bind_addr: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        port: 0,
        device_mac: Some(MAC),
        rsa_private_key: Some(RaopRsaPrivateKey::generate()?),
        advertise: true,
        raop_profile: RaopReceiverProfile::AirPortExpressGen1Draft,
        ..Default::default()
    });
    receiver.start().await?;

    let expected_fullname = format!("{}@{name}._raop._tcp.local.", format_mac_for_service(&MAC));
    let discovery = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match receiver_events.next().await {
                Some(mdns_sd::ServiceEvent::ServiceResolved(info))
                    if info.get_fullname() == expected_fullname =>
                {
                    let records = info
                        .get_properties()
                        .iter()
                        .map(|entry| (entry.key().to_string(), entry.val_str().to_string()))
                        .collect::<std::collections::HashMap<_, _>>();
                    let expected = [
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
                    assert_eq!(records.len(), expected.len());
                    for (key, value) in expected {
                        assert_eq!(records.get(key).map(String::as_str), Some(value));
                    }
                    assert!(info.get_port() > 0);
                    return Ok::<(), String>(());
                }
                Some(_) => {}
                None => return Err("discovery stream closed".to_string()),
            }
        }
    })
    .await;

    receiver.stop().await?;
    let _ = daemon.stop_browse("_raop._tcp.local.");
    let _ = daemon.shutdown();
    discovery.map_err(|error| format!("local discovery timed out: {error}"))??;
    Ok(())
}
