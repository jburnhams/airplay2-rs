use std::time::Duration;

use super::*;
use crate::protocol::rtp::raop_timing::{RaopTimingRequest, RaopTimingResponse};

async fn socket_pair() -> Result<(Arc<UdpSocket>, UdpSocket), std::io::Error> {
    let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let receiver = UdpSocket::bind("127.0.0.1:0").await?;
    sender.connect(receiver.local_addr()?).await?;
    receiver.connect(sender.local_addr()?).await?;
    Ok((sender, receiver))
}

#[tokio::test]
async fn initial_timing_request_is_sent_to_the_negotiated_server() {
    let (timing, receiver) = socket_pair().await.expect("timing socket pair");
    let unsupported_context = RaopSessionImpl::new("127.0.0.1", 5000);
    assert!(
        unsupported_context.send_initial_timing().await.is_err(),
        "an uninitialized session must not send startup timing"
    );

    let keys = crate::protocol::raop::RaopSessionKeys {
        aes_key: [7; 16],
        aes_iv: [9; 16],
        encrypted_key: Vec::new(),
    };
    let streamer = crate::streaming::raop_streamer::RaopStreamer::new(
        &keys,
        crate::streaming::raop_streamer::RaopStreamConfig::default(),
    );
    let mut session = RaopSessionImpl::new("127.0.0.1", 5000);
    session.streamer = Some(Arc::new(Mutex::new(streamer)));
    session.timing_socket = Some(timing);
    session
        .send_initial_timing()
        .await
        .expect("initial RAOP timing packet");

    let mut request = [0u8; 32];
    let bytes_read = tokio::time::timeout(Duration::from_secs(1), receiver.recv(&mut request))
        .await
        .expect("startup timing response timeout")
        .expect("timing socket read");
    assert_eq!(bytes_read, request.len());
    assert_eq!(request[1], 0xd2);
    session.disconnect().await.expect("join startup service");
}

#[tokio::test]
async fn media_service_answers_timing_and_recovers_cached_audio_while_idle() {
    let (audio, _audio_rx) = socket_pair().await.expect("audio socket pair");
    let (control, control_rx) = socket_pair().await.expect("control socket pair");
    let (timing, timing_rx) = socket_pair().await.expect("timing socket pair");
    let keys = crate::protocol::raop::RaopSessionKeys {
        aes_key: [7; 16],
        aes_iv: [9; 16],
        encrypted_key: Vec::new(),
    };
    let config = crate::streaming::raop_streamer::RaopStreamConfig {
        encrypt: false,
        ..Default::default()
    };
    let mut streamer = crate::streaming::raop_streamer::RaopStreamer::new(&keys, config);
    let cached = streamer.encode_frame(&[0x12, 0x34]);
    let service = RaopMediaService::new(
        streamer,
        Arc::clone(&audio),
        Arc::clone(&control),
        Arc::clone(&timing),
    );
    service.sync_enabled.store(true, Ordering::Release);

    // Let the former 100 ms polling loop pass its first tick before this query.
    // Receiving a late-clock request must not wait for the next control tick.
    tokio::time::sleep(Duration::from_millis(25)).await;
    let request = RaopTimingRequest::new().encode(41);
    // The pair is connected: macOS rejects send_to on a connected UDP socket.
    timing_rx.send(&request).await.expect("send timing query");
    let mut response = [0u8; 256];
    let size = tokio::time::timeout(Duration::from_millis(250), timing_rx.recv(&mut response))
        .await
        .expect("timing reply")
        .expect("timing receive");
    let reply = RaopTimingResponse::decode(&response[..size]).expect("valid timing reply");
    assert_eq!(reply.reference_time.encode(), request[24..32]);
    assert_ne!(reply.receive_time.encode(), [0u8; 8]);
    assert_ne!(reply.send_time.encode(), [0u8; 8]);
    assert!(!service.task.is_finished());
    assert!(!service.clock_task.is_finished());

    let mut sync = [0u8; 128];
    let sync_size = tokio::time::timeout(Duration::from_secs(1), control_rx.recv(&mut sync))
        .await
        .expect("first sync")
        .expect("sync receive");
    assert!(
        crate::protocol::rtp::raop::SyncPacket::decode(&sync[..sync_size])
            .expect("valid sync")
            .extension
    );
    control_rx
        .send(&[0x80, 0xd5, 1])
        .await
        .expect("short malformed control input");
    // The 8-byte request a gen 1 AirPort Express sends.
    let mut request = vec![0x80, 0xd5, 0, 1];
    request.extend_from_slice(&0u16.to_be_bytes());
    request.extend_from_slice(&1u16.to_be_bytes());
    control_rx
        .send(&request)
        .await
        .expect("send recovery request");
    let mut recovered = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let n = control_rx.recv(&mut recovered).await?;
            // Periodic sync packets share this channel.
            if recovered[1] == 0xd6 {
                return std::io::Result::Ok(n);
            }
        }
    })
    .await
    .expect("recovered RTP")
    .expect("audio receive");
    assert_eq!(&recovered[..4], &[0x80, 0xd6, 0, 0]);
    assert_eq!(&recovered[4..n], cached.as_ref());

    service.shutdown().await;
    assert_eq!(Arc::strong_count(&audio), 1);
    assert_eq!(Arc::strong_count(&control), 1);
    assert_eq!(Arc::strong_count(&timing), 1);
}
