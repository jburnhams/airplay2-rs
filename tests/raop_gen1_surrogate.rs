//! Local draft-profile contract. These tests do not qualify a physical device.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use airplay2::protocol::raop::RaopRtspSession;
use airplay2::protocol::rtp::NtpTimestamp;
use airplay2::protocol::rtsp::{Method, RtspCodec, RtspRequest, RtspResponse};
use airplay2::receiver::{AirPlayReceiver, RaopReceiverProfile, ReceiverConfig, ReceiverEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

async fn receiver(
    profile: RaopReceiverProfile,
) -> Result<(AirPlayReceiver, u16), Box<dyn std::error::Error>> {
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        port: 0,
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise: false,
        device_mac: Some([0x02, 0, 0, 0, 0, 1]),
        raop_profile: profile,
        ..ReceiverConfig::default()
    });
    let mut events = receiver.subscribe();
    receiver.start().await?;
    let port = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let ReceiverEvent::Started { port, .. } = events.recv().await? {
                return Ok::<u16, tokio::sync::broadcast::error::RecvError>(port);
            }
        }
    })
    .await??;
    Ok((receiver, port))
}

async fn response(
    stream: &mut TcpStream,
    codec: &mut RtspCodec,
    request: &RtspRequest,
) -> Result<RtspResponse, Box<dyn std::error::Error>> {
    stream.write_all(&request.encode()).await?;
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(response) = codec.decode()? {
                return Ok::<RtspResponse, Box<dyn std::error::Error>>(response);
            }
            let mut buffer = [0u8; 4096];
            let count = stream.read(&mut buffer).await?;
            assert!(count > 0, "receiver closed before a complete response");
            codec.feed(&buffer[..count])?;
        }
    })
    .await??;
    Ok(result)
}

fn server_ports(response: &RtspResponse) -> Result<(u16, u16), Box<dyn std::error::Error>> {
    let header = response
        .headers
        .get("Transport")
        .ok_or("SETUP response omitted Transport")?;
    let value = |name: &str| -> Result<u16, Box<dyn std::error::Error>> {
        let text = header
            .split(';')
            .find_map(|part| part.strip_prefix(&format!("{name}=")))
            .ok_or_else(|| format!("missing {name}"))?;
        Ok(text.parse()?)
    };
    Ok((value("timing_port")?, value("server_port")?))
}

#[tokio::test]
async fn draft_initiates_clock_and_generic_remains_responder_only()
-> Result<(), Box<dyn std::error::Error>> {
    for (profile, expects_query) in [
        (RaopReceiverProfile::Generic, false),
        (RaopReceiverProfile::AirPortExpressGen1Draft, true),
    ] {
        let (mut server, port) = receiver(profile).await?;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut codec = RtspCodec::new();
        let mut session = RaopRtspSession::new_unencrypted_pcm("127.0.0.1", port);
        let local = stream.local_addr()?.ip();
        let ack = response(&mut stream, &mut codec, &session.options_request()).await?;
        assert!(ack.is_success());
        session.process_response(Method::Options, &ack)?;
        let sdp = session.prepare_announce_for_client(&local.to_string())?;
        let ack = response(&mut stream, &mut codec, &session.announce_request(&sdp)).await?;
        assert!(ack.is_success());
        session.process_response(Method::Announce, &ack)?;
        let control = UdpSocket::bind((local, 0)).await?;
        let timing = UdpSocket::bind((local, 0)).await?;
        let setup =
            session.setup_request(control.local_addr()?.port(), timing.local_addr()?.port());
        let ack = response(&mut stream, &mut codec, &setup).await?;
        assert!(ack.is_success());
        let (timing_port, _) = server_ports(&ack)?;
        timing
            .connect(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                timing_port,
            ))
            .await?;
        let mut packet = [0u8; 32];
        // Like the device: nothing until RECORD, and no queries at all unless
        // the sender has asked for the time first.
        if expects_query {
            let mut ask = [0u8; 32];
            ask[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
            ask[24..].copy_from_slice(&NtpTimestamp::now().encode());
            timing.send(&ask).await?;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), timing.recv(&mut packet))
                    .await
                    .is_err(),
                "no query before RECORD"
            );
        }
        let record = session.record_request(0, 66150);
        stream.write_all(&record.encode()).await?;
        let query =
            tokio::time::timeout(Duration::from_millis(150), timing.recv(&mut packet)).await;
        if expects_query {
            assert_eq!(query??, 32, "expected a timing query after RECORD");
            assert_eq!((packet[0], packet[1]), (0x80, 0xd2));
            assert!(packet[24..] != [0u8; 8]);
            // Echo sender transmit time and use a genuine current timestamp for
            // receive/transmit. Validate state independent of NTP values.
            let mut response = packet;
            response[1] = 0xd3;
            response[4..8].fill(0);
            response[8..16].copy_from_slice(&packet[24..]);
            let now = NtpTimestamp::now().encode();
            response[16..24].copy_from_slice(&now);
            response[24..].copy_from_slice(&now);
            timing.send(&response).await?;
            let mut reply = [0u8; 2048];
            let n = stream.read(&mut reply).await?;
            codec.feed(&reply[..n])?;
            let ack = codec.decode()?.expect("RECORD response is complete");
            assert_eq!(ack.status.as_u16(), 200);
        } else {
            assert!(
                query.is_err(),
                "generic receiver must not initiate a clock query"
            );
            // Avoid waiting to demonstrate no query when testing the default.
            // Tear down without attributing the draft profile's early clock
            // behavior to the ordinary receiver.
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                response(&mut stream, &mut codec, &session.teardown_request()),
            )
            .await;
        }
        stream.shutdown().await?;
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn draft_profile_succeeds_through_own_sender_and_stereo_decode()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut server, port) = receiver(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut events = server.subscribe();
    let decoded = tokio::spawn(async move {
        let mut decoded = Vec::new();
        let mut sample_rate = 0;
        let mut channels = 0;
        while let Ok(event) = events.recv().await {
            if let ReceiverEvent::AudioData {
                samples,
                sample_rate: rate,
                channels: count,
                ..
            } = event
            {
                decoded.extend(samples);
                sample_rate = rate;
                channels = count;
                if decoded.len() >= 24_000 {
                    break;
                }
            }
        }
        (decoded, sample_rate, channels)
    });
    let device = airplay2::AirPlayDevice {
        id: "draft-local-profile".into(),
        name: "draft local profile".into(),
        model: None,
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        capabilities: airplay2::DeviceCapabilities::default(),
        raop_port: Some(port),
        raop_capabilities: None,
        txt_records: Default::default(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let mut client = airplay2::UnifiedAirPlayClient::with_config(airplay2::ClientConfig {
        preferred_protocol: airplay2::PreferredProtocol::ForceRaop,
        raop: airplay2::RaopClientConfig {
            unencrypted_pcm: true,
            ..Default::default()
        },
        ..Default::default()
    });
    client.connect(device).await?;
    let (decoded, rate, channels) = tokio::time::timeout(Duration::from_secs(5), async {
        for frame_index in 0..100 {
            let mut frame = Vec::with_capacity(352 * 4);
            for index in 0..352 {
                let t = (frame_index * 352 + index) as f64 / 44_100.0;
                let left = ((t * 440.0 * std::f64::consts::TAU).sin() * 6000.0) as i16;
                let right = ((t * 880.0 * std::f64::consts::TAU).sin() * 6000.0) as i16;
                frame.extend_from_slice(&left.to_le_bytes());
                frame.extend_from_slice(&right.to_le_bytes());
            }
            client.stream_audio(&frame).await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        let decoded = decoded.await?;
        client.disconnect().await?;
        Ok::<_, Box<dyn std::error::Error>>(decoded)
    })
    .await??;
    assert_eq!((rate, channels), (44_100, 2));
    assert!(tone_power(&decoded, 0, 440.0) > 1_000_000.0);
    assert!(tone_power(&decoded, 1, 880.0) > 1_000_000.0);
    assert!(tone_power(&decoded, 0, 880.0) < 100.0);
    server.stop().await?;
    Ok(())
}

fn tone_power(samples: &[i16], channel: usize, frequency: f64) -> f64 {
    let coeff = 2.0 * (frequency * std::f64::consts::TAU / 44100.0).cos();
    let mut s1 = 0.0;
    let mut s2 = 0.0;
    let mut count = 0;
    for frame in samples.chunks_exact(2).skip(1_000) {
        let current = f64::from(frame[channel]) + coeff * s1 - s2;
        s2 = s1;
        s1 = current;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0) / (count as f64 * count as f64)
}

#[tokio::test]
async fn client_pauses_and_resumes_on_the_draft_profile() -> Result<(), Box<dyn std::error::Error>>
{
    let (mut server, port) = receiver(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let device = airplay2::AirPlayDevice {
        id: "draft-unsupported-pause".into(),
        name: "draft unsupported pause".into(),
        model: None,
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        capabilities: airplay2::DeviceCapabilities::default(),
        raop_port: Some(port),
        raop_capabilities: None,
        txt_records: Default::default(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let mut client = airplay2::UnifiedAirPlayClient::with_config(airplay2::ClientConfig {
        preferred_protocol: airplay2::PreferredProtocol::ForceRaop,
        raop: airplay2::RaopClientConfig {
            unencrypted_pcm: true,
            ..Default::default()
        },
        ..Default::default()
    });
    client.connect(device).await?;
    // The client pauses with FLUSH and resumes without RECORD, so both succeed.
    client.pause().await?;
    client.play().await?;
    client.disconnect().await?;
    // The profile still answers a raw PAUSE with 501, as the device does.
    let mut raw = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    raw.write_all(b"PAUSE rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 1\r\n\r\n")
        .await?;
    let mut reply = [0u8; 256];
    let length = raw.read(&mut reply).await?;
    assert!(reply[..length].starts_with(b"RTSP/1.0 501"));
    server.stop().await?;
    Ok(())
}

#[tokio::test]
async fn draft_profile_refuses_what_the_device_refused() -> Result<(), Box<dyn std::error::Error>> {
    let (mut server, port) = receiver(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    let announce = |rate: u32| {
        let sdp = format!(
            "v=0\r\no=iTunes 1 0 IN IP4 127.0.0.1\r\ns=iTunes\r\nc=IN IP4 127.0.0.1\r\nt=0 \
             0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 L16/{rate}/2\r\n"
        );
        format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        )
    };
    let parameter = |kind: &str, body: &str| {
        format!(
            "Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let none = "\r\n".to_string();
    let clock = UdpSocket::bind("127.0.0.1:0").await?;
    let transport = format!(
        "Transport: RTP/AVP/UDP;unicast;mode=record;control_port=6001;timing_port={}\r\n\r\n",
        clock.local_addr()?.port()
    );
    let mut clock = Some(clock);
    let steps = [
        ("SET_PARAMETER", none.clone(), "455"),
        ("GET_PARAMETER", none.clone(), "455"),
        ("PLAY", none.clone(), "501"),
        ("GET", none.clone(), "400"),
        ("ANNOUNCE", announce(48_000), "406"),
        ("ANNOUNCE", announce(44_100), "200"),
        ("ANNOUNCE", announce(44_100), "200"),
        ("SETUP", "Transport: RTP/AVP\r\n\r\n".to_string(), "456"),
        ("SETUP", transport.clone(), "200"),
        ("ANNOUNCE", announce(44_100), "455"),
        ("SETUP", transport.clone(), "455"),
        ("RECORD", none.clone(), "200"),
        ("FLUSH", none.clone(), "400"),
        (
            "FLUSH",
            "RTP-Info: seq=1;rtptime=2\r\n\r\n".to_string(),
            "200",
        ),
        ("SET_PARAMETER", none.clone(), "400"),
        ("GET_PARAMETER", none.clone(), "400"),
        (
            "SET_PARAMETER",
            parameter("application/octet-stream", "1234"),
            "456",
        ),
        (
            "GET_PARAMETER",
            parameter("text/parameters", "frobnicate\r\n"),
            "451",
        ),
        (
            "GET_PARAMETER",
            parameter("text/parameters", "volume\r\n"),
            "200",
        ),
    ];
    for (cseq, (method, rest, expected)) in steps.iter().enumerate() {
        let request = format!("{method} rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: {cseq}\r\n{rest}");
        stream.write_all(request.as_bytes()).await?;
        let mut reply = [0u8; 1024];
        let length = stream.read(&mut reply).await?;
        let reply = String::from_utf8_lossy(&reply[..length]);
        if *method == "SETUP" && *expected == "200" {
            let port: u16 = reply
                .split("timing_port=")
                .nth(1)
                .and_then(|rest| rest.split([';', '\r']).next())
                .ok_or("no timing port")?
                .parse()?;
            tokio::spawn(run_sender_clock(clock.take().ok_or("one SETUP")?, port));
        }
        assert!(
            reply.starts_with(&format!("RTSP/1.0 {expected}")),
            "step {cseq} {method}: {reply}"
        );
    }
    drop(stream);
    server.stop().await?;
    Ok(())
}

/// Ask the receiver for the time once, then answer all of its queries.
async fn run_sender_clock(socket: UdpSocket, port: u16) -> std::io::Result<()> {
    let mut ask = [0u8; 32];
    ask[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
    ask[24..].copy_from_slice(&NtpTimestamp::now().encode());
    socket.send_to(&ask, ("127.0.0.1", port)).await?;
    let mut packet = [0u8; 32];
    loop {
        let (_, peer) = socket.recv_from(&mut packet).await?;
        let mut reply = packet;
        reply[1] = 0xd3;
        reply[8..16].copy_from_slice(&packet[24..]);
        let now = NtpTimestamp::now().encode();
        reply[16..24].copy_from_slice(&now);
        reply[24..].copy_from_slice(&now);
        socket.send_to(&reply, peer).await?;
    }
}
