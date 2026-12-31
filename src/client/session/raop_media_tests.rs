use std::time::Duration;

use super::*;
use crate::protocol::rtp::raop_timing::{RaopTimingRequest, RaopTimingResponse};
use crate::streaming::raop_streamer::{RaopStreamConfig, RaopStreamer};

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
    let (audio, audio_rx) = socket_pair().await.expect("audio socket pair");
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
        vec![0; 1408],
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
    let sync_size = tokio::time::timeout(Duration::from_millis(1500), control_rx.recv(&mut sync))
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

    let mut stray = [0u8; 256];
    assert!(
        audio_rx.try_recv(&mut stray).is_err(),
        "resends must use the control port"
    );

    service.shutdown().await;
    assert_eq!(Arc::strong_count(&audio), 1);
    assert_eq!(Arc::strong_count(&control), 1);
    assert_eq!(Arc::strong_count(&timing), 1);
}

#[tokio::test]
async fn volume_is_clamped_and_refused_parameters_are_errors() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let address = listener.local_addr().expect("address");
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut bodies = Vec::new();
        for (cseq, status) in ["200 OK", "200 OK", "453 Not Enough Bandwidth"]
            .iter()
            .enumerate()
        {
            let mut buffer = [0u8; 4096];
            let length = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
                .await
                .expect("request");
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let sent = request
                .lines()
                .find(|line| line.starts_with("CSeq"))
                .map_or_else(|| format!("CSeq: {cseq}"), str::to_string);
            let reply = format!("RTSP/1.0 {status}\r\n{sent}\r\n\r\n");
            tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                .await
                .expect("reply");
            bodies.push(request);
        }
        bodies
    });

    let mut session = RaopSessionImpl::new("127.0.0.1", address.port());
    session.stream = Some(
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect"),
    );
    session.set_volume(0.02).await.expect("quiet volume");
    let floor = session.get_volume().await.expect("volume");
    assert!((floor - 10f32.powf(-1.5)).abs() < 1e-6);
    session.set_volume(0.0).await.expect("mute");
    let refused = session.set_volume(0.5).await.expect_err("refusal");
    assert!(matches!(
        refused,
        AirPlayError::RtspError {
            status_code: Some(453),
            ..
        }
    ));

    let bodies = receiver.await.expect("receiver");
    assert!(bodies[0].contains("volume: -30.000000"));
    assert!(bodies[1].contains("volume: -144.000000"));
}

#[tokio::test]
async fn progress_is_sent_as_rtp_timestamps() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let address = listener.local_addr().expect("address");
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buffer = [0u8; 4096];
        let length = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
            .await
            .expect("request");
        let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
        let cseq = request
            .lines()
            .find(|line| line.starts_with("CSeq"))
            .expect("CSeq")
            .to_string();
        let reply = format!("RTSP/1.0 200 OK\r\n{cseq}\r\n\r\n");
        tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
            .await
            .expect("reply");
        request
    });

    let mut session = RaopSessionImpl::new("127.0.0.1", address.port());
    session.stream = Some(
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect"),
    );
    session
        .set_progress(Duration::from_secs(1), Duration::from_secs(3))
        .await
        .expect("progress");

    // With no stream yet "now" is zero, so the track start wraps below it.
    let start = 0u32.wrapping_sub(44_100);
    let expected = format!("progress: {start}/0/88200");
    assert!(receiver.await.expect("receiver").contains(&expected));
}

#[tokio::test]
async fn track_details_carry_the_stream_time() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let address = listener.local_addr().expect("address");
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut requests = Vec::new();
        for _ in 0..3 {
            let mut buffer = [0u8; 4096];
            let length = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
                .await
                .expect("request");
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let cseq = request
                .lines()
                .find(|line| line.starts_with("CSeq"))
                .expect("CSeq")
                .to_string();
            let reply = format!("RTSP/1.0 200 OK\r\n{cseq}\r\n\r\n");
            tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                .await
                .expect("reply");
            requests.push(request);
        }
        requests
    });

    let mut session = RaopSessionImpl::new("127.0.0.1", address.port());
    session.stream = Some(
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect"),
    );
    let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
    assert_eq!(session.output_latency().await, None);
    // The lead a real connection configures, then the default of none.
    session.streamer = Some(Arc::new(Mutex::new(RaopStreamer::new(
        &keys,
        RaopStreamConfig {
            start_latency: 66_150,
            ..RaopStreamConfig::default()
        },
    ))));
    assert_eq!(
        session.output_latency().await,
        Some(Duration::from_millis(1750))
    );
    session.streamer = Some(Arc::new(Mutex::new(RaopStreamer::new(
        &keys,
        RaopStreamConfig {
            initial_timestamp: Some(500_000),
            ..RaopStreamConfig::default()
        },
    ))));
    // 500 000 is only the first timestamp; the default config has no lead.
    assert_eq!(
        session.output_latency().await,
        Some(Duration::from_millis(250))
    );
    let track = TrackInfo {
        title: "Title".to_string(),
        ..TrackInfo::default()
    };
    session.set_metadata(&track).await.expect("metadata");
    session
        .set_artwork(&[0xFF, 0xD8, 0xFF, 0xD9])
        .await
        .expect("artwork");
    session
        .set_progress(Duration::from_secs(1), Duration::from_secs(3))
        .await
        .expect("progress");

    let requests = receiver.await.expect("receiver");
    assert!(requests[0].contains("rtptime=500000"));
    assert!(requests[1].contains("rtptime=500000"));
    assert!(requests[2].contains("progress: 455900/500000/588200"));
}

#[tokio::test]
async fn flush_tells_the_device_and_keeps_the_stream_if_refused() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let address = listener.local_addr().expect("address");
    let device = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut requests = Vec::new();
        for status in ["453 Not Enough Bandwidth", "200 OK"] {
            let mut buffer = [0u8; 4096];
            let length = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
                .await
                .expect("request");
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let cseq = request
                .lines()
                .find(|line| line.starts_with("CSeq"))
                .expect("CSeq")
                .to_string();
            let reply = format!("RTSP/1.0 {status}\r\n{cseq}\r\n\r\n");
            tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                .await
                .expect("reply");
            requests.push(request);
        }
        requests
    });

    let mut session = RaopSessionImpl::new("127.0.0.1", address.port());
    session.stream = Some(
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect"),
    );
    session.connected = true;
    let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
    let mut streamer = RaopStreamer::new(&keys, RaopStreamConfig::default());
    streamer.encode_frame(&[0; 4]);
    let expected = format!(
        "RTP-Info: seq={};rtptime={}",
        streamer.sequence(),
        streamer.timestamp()
    );
    let streamer = Arc::new(Mutex::new(streamer));
    session.streamer = Some(streamer.clone());
    // The marker bit says a packet is the first of a restarted stream.
    let restarted = || async { streamer.lock().await.encode_frame(&[0; 4])[1] & 0x80 != 0 };

    assert!(session.flush().await.is_err());
    assert!(!restarted().await);
    session.streamer = Some(streamer.clone());
    session.flush().await.expect("flush");
    assert!(restarted().await);

    let requests = device.await.expect("device");
    assert!(requests[0].starts_with("FLUSH "));
    assert!(requests[0].contains(&expected), "{}", requests[0]);
}

/// Some devices only accept the later digest spelling, and may ask again at
/// `RECORD`.
async fn requests_until_accepted(accepts: fn(&str) -> bool) -> usize {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let address = listener.local_addr().expect("address");
    let device = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut requests = 0;
        loop {
            let mut buffer = [0u8; 4096];
            let length = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer)
                .await
                .expect("request");
            requests += 1;
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let cseq = request
                .lines()
                .find(|line| line.starts_with("CSeq"))
                .expect("CSeq")
                .to_string();
            let accepted = accepts(&request);
            let status = if accepted {
                "200 OK"
            } else {
                "401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"raop\", nonce=\"n\""
            };
            let reply = format!("RTSP/1.0 {status}\r\n{cseq}\r\n\r\n");
            tokio::io::AsyncWriteExt::write_all(&mut stream, reply.as_bytes())
                .await
                .expect("reply");
            if accepted {
                return requests;
            }
        }
    });

    let mut session = RaopSessionImpl::new("127.0.0.1", address.port());
    session.password = Some("secret".into());
    session.stream = Some(
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect"),
    );
    let request = session.rtsp_session.record_request(0, 0);
    let response = session.exchange(request, true).await.expect("signed in");
    assert!(response.status.is_success());
    device.await.expect("device")
}

#[tokio::test]
async fn falls_back_to_the_plain_digest_on_record_too() {
    // Unsigned, the iTunes spelling, then the plain one.
    let requests = requests_until_accepted(|request| request.contains("username=\"\"")).await;
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn falls_back_to_the_uppercase_digest_last() {
    let requests = requests_until_accepted(|request| {
        request.split("response=\"").nth(1).is_some_and(|rest| {
            request.contains("username=\"iTunes\"")
                && !rest.chars().take(32).any(|c| c.is_ascii_lowercase())
        })
    })
    .await;
    assert_eq!(requests, 4);
}

/// The device drops a session which gets no audio, paused or not.
#[tokio::test]
async fn an_idle_recording_session_is_sent_silence() {
    let (audio, audio_rx) = socket_pair().await.expect("audio sockets");
    let (control, control_rx) = socket_pair().await.expect("control sockets");
    let (timing, _timing_rx) = socket_pair().await.expect("timing sockets");
    let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
    let streamer = crate::streaming::raop_streamer::RaopStreamer::new(
        &keys,
        crate::streaming::raop_streamer::RaopStreamConfig {
            encrypt: false,
            ..Default::default()
        },
    );
    let service = RaopMediaService::new(streamer, audio, control, timing, vec![0; 1408]);
    // Recording, with sync off as a pause leaves it.
    service.recording.store(true, Ordering::Release);

    let mut buffer = [0u8; 2048];
    let wait = Duration::from_secs(8);
    let size = tokio::time::timeout(wait, control_rx.recv(&mut buffer))
        .await
        .expect("sync in time")
        .expect("sync");
    assert_eq!((size, buffer[1] & 0x7f), (20, 0x54));
    let size = tokio::time::timeout(wait, audio_rx.recv(&mut buffer))
        .await
        .expect("silence in time")
        .expect("silence");
    assert_eq!(size, 12 + 1408);
    assert!(buffer[12..size].iter().all(|&byte| byte == 0));
}
