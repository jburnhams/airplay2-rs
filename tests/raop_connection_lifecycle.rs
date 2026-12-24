use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};
use airplay2::{
    AirPlayDevice, ClientConfig, DeviceCapabilities, PreferredProtocol, RaopClientConfig,
    UnifiedAirPlayClient,
};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn live_receiver(config: ReceiverConfig) -> TestResult<(AirPlayReceiver, u16)> {
    let mut receiver = AirPlayReceiver::new(config);
    let mut events = receiver.subscribe();
    receiver.start().await?;
    let port = loop {
        if let ReceiverEvent::Started { port, .. } = events.recv().await? {
            break port;
        }
    };
    Ok((receiver, port))
}

fn unencrypted_client() -> UnifiedAirPlayClient {
    UnifiedAirPlayClient::with_config(ClientConfig {
        preferred_protocol: PreferredProtocol::ForceRaop,
        raop: RaopClientConfig {
            unencrypted_pcm: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn connect_client(port: u16) -> TestResult<UnifiedAirPlayClient> {
    let mut client = unencrypted_client();
    client
        .connect(AirPlayDevice {
            id: "loopback".into(),
            name: "loopback".into(),
            model: None,
            addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port,
            capabilities: DeviceCapabilities::default(),
            raop_port: Some(port),
            raop_capabilities: None,
            txt_records: HashMap::new(),
            last_seen: None,
            ipv6_scope_id: None,
        })
        .await?;
    Ok(client)
}

async fn audio_event(
    events: &mut tokio::sync::broadcast::Receiver<ReceiverEvent>,
) -> TestResult<Vec<i16>> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), events.recv()).await? {
            Ok(ReceiverEvent::AudioData { samples, .. }) => return Ok(samples),
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_empty_connection_does_not_preempt_active_audio() -> TestResult {
    let (mut receiver, port) = live_receiver(ReceiverConfig {
        port: 0,
        allow_preemption: false,
        ..Default::default()
    })
    .await?;
    let mut events = receiver.subscribe();
    let mut client = connect_client(port).await?;
    client.stream_audio(&[0x12, 0x34]).await?;
    assert!(!audio_event(&mut events).await?.is_empty());
    let rejected = TcpStream::connect(("127.0.0.1", port)).await?;
    drop(rejected);
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.stream_audio(&[0x13, 0x24]).await?;
    assert_eq!(
        audio_event(&mut events).await?,
        vec![i16::from_le_bytes([0x13, 0x24])]
    );
    client.disconnect().await?;
    receiver.stop().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_session_is_released_and_a_new_session_can_start() -> TestResult {
    let (mut receiver, port) = live_receiver(ReceiverConfig {
        port: 0,
        allow_preemption: false,
        // Long enough that a slow instrumented run can still deliver its first
        // audio before the session counts as idle.
        session_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .await?;
    let mut events = receiver.subscribe();
    let mut client = connect_client(port).await?;
    client.stream_audio(&[0x12, 0x34]).await?;
    assert!(!audio_event(&mut events).await?.is_empty());
    // Keep the old TCP socket open: release must come from the timeout, not EOF.
    tokio::time::timeout(Duration::from_secs(10), async {
        while receiver.current_playback_controls().await.is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let mut next = connect_client(port).await?;
    next.stream_audio(&[0x12, 0x34]).await?;
    assert!(!audio_event(&mut events).await?.is_empty());
    next.disconnect().await?;
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn malformed_and_oversized_rtsp_are_rejected_and_release_the_session() -> TestResult {
    for (body, expected) in [
        ("BOGUS * RTSP/1.0\r\nContent-Length: nope\r\n\r\n", "400"),
        (
            "ANNOUNCE rtp://example/1 RTSP/1.0\r\nContent-Length: 16777217\r\n\r\n",
            "413",
        ),
    ] {
        let (mut receiver, port) = live_receiver(ReceiverConfig {
            port: 0,
            ..Default::default()
        })
        .await?;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        tokio::io::AsyncWriteExt::write_all(&mut stream, body.as_bytes()).await?;
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut response)).await??;
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with(&format!("RTSP/1.0 {expected} ")),
            "{response}"
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while receiver.current_playback_controls().await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        receiver.stop().await?;
    }
    Ok(())
}
