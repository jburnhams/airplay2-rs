#![cfg(feature = "decoders")]

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airplay2::audio::alac_encoder::{AlacEncoder, FormatDescription};
use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::protocol::raop::{RaopRtspSession, RaopSessionState, RaopTcpTransport};
use airplay2::protocol::rtp::NtpTimestamp;
use airplay2::protocol::rtp::raop::SyncPacket;
use airplay2::protocol::rtsp::{Method, RtspCodec, RtspRequest, RtspResponse, StatusCode};
use airplay2::receiver::{RaopReceiverProfile, ReceiverConfig, ReceiverEvent};
use airplay2::streaming::{RaopStreamConfig, RaopStreamer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
const FIRST_SEQUENCE: u16 = 791;
const FIRST_TIMESTAMP: u32 = 11_000;
const WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decoded {
    timestamp: u32,
    samples: Vec<i16>,
}

struct LocalReceiver {
    receiver: airplay2::receiver::AirPlayReceiver,
    address: SocketAddr,
    private_key: RaopRsaPrivateKey,
    events: broadcast::Receiver<ReceiverEvent>,
}

impl LocalReceiver {
    async fn start(profile: RaopReceiverProfile) -> Result<Self, Box<dyn std::error::Error>> {
        let private_key = RaopRsaPrivateKey::generate()?;
        let config = ReceiverConfig {
            name: "local gen1 TCP spike".to_string(),
            bind_addr: HOST.into(),
            port: 0,
            advertise: false,
            device_mac: Some([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
            raop_profile: profile,
            rsa_private_key: Some(private_key.clone()),
            ..ReceiverConfig::default()
        };
        let mut receiver = airplay2::receiver::AirPlayReceiver::new(config);
        let mut events = receiver.subscribe();
        receiver.start().await?;
        let (port_tx, port_rx) = tokio::sync::oneshot::channel();
        let mut ready = port_rx;
        let mut port_tx = Some(port_tx);
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if let ReceiverEvent::Started { port, .. } = event {
                    if let Some(tx) = port_tx.take() {
                        let _ = tx.send(port);
                    }
                    break;
                }
            }
        });
        let events = receiver.subscribe();
        let address = SocketAddr::new(HOST.into(), timeout(WAIT, &mut ready).await??);
        assert_ne!(address.port(), 0);
        Ok(Self {
            receiver,
            address,
            private_key,
            events,
        })
    }

    fn session(&self) -> RaopRtspSession {
        RaopRtspSession::new(&HOST.to_string(), self.address.port())
            .with_rsa_public_key(self.private_key.public_key())
            .with_strict_response_cseq(true)
    }

    async fn stop(mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.receiver.stop().await?;
        Ok(())
    }
}

struct Control {
    stream: TcpStream,
    session: RaopRtspSession,
    codec: RtspCodec,
}

impl Control {
    async fn connect(receiver: &LocalReceiver) -> Result<Self, Box<dyn std::error::Error>> {
        // The requested negotiation may deliberately split/coalesce RTSP bytes.
        let stream = timeout(WAIT, TcpStream::connect(receiver.address)).await??;
        Ok(Self {
            stream,
            session: receiver.session(),
            codec: RtspCodec::new().with_max_size(64 * 1024),
        })
    }

    async fn exchange(
        &mut self,
        method: Method,
    ) -> Result<RtspResponse, Box<dyn std::error::Error>> {
        let request = match method {
            Method::Options => self.session.options_request(),
            Method::Record => self.session.record_request(FIRST_SEQUENCE, FIRST_TIMESTAMP),
            Method::Flush => self.session.flush_request(FIRST_SEQUENCE, FIRST_TIMESTAMP),
            Method::Teardown => self.session.teardown_request(),
            other => return Err(format!("unsupported harness method {other:?}").into()),
        };
        self.request(request, method).await
    }

    async fn request(
        &mut self,
        request: RtspRequest,
        method: Method,
    ) -> Result<RtspResponse, Box<dyn std::error::Error>> {
        self.request_with_process(request, Some(method)).await
    }

    async fn request_with_process(
        &mut self,
        request: RtspRequest,
        method: Option<Method>,
    ) -> Result<RtspResponse, Box<dyn std::error::Error>> {
        let label = format!("{method:?}");
        self.send_bytes(&request.encode()).await?;
        let response = self
            .response(method)
            .await
            .map_err(|error| format!("control {label} response failed: {error}"))?;
        Ok(response)
    }

    async fn response(
        &mut self,
        method: Option<Method>,
    ) -> Result<RtspResponse, Box<dyn std::error::Error>> {
        let response = timeout(WAIT, async {
            loop {
                if let Some(response) = self.codec.decode()? {
                    return Ok::<_, Box<dyn std::error::Error>>(response);
                }
                let mut buffer = [0u8; 97];
                let n = self.stream.read(&mut buffer).await?;
                if n == 0 {
                    return Err("RTSP closed before response".into());
                }
                self.codec.feed(&buffer[..n])?;
            }
        })
        .await??;
        if let Some(method) = method {
            self.session.process_response(method, &response)?;
        }
        Ok(response)
    }

    async fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        for chunk in bytes.chunks(3) {
            timeout(WAIT, self.stream.write_all(chunk)).await??;
        }
        self.stream.flush().await?;
        Ok(())
    }
}

struct UdpServices {
    control: Arc<UdpSocket>,
    timing: Arc<UdpSocket>,
    control_address: SocketAddr,
    timing_address: SocketAddr,
}

impl UdpServices {
    async fn control_timing_queries(&self) -> Result<(), Box<dyn std::error::Error>> {
        use airplay2::protocol::rtp::raop_timing::{RaopTimingRequest, RaopTimingResponse};
        let mut expected_references = std::collections::BTreeMap::new();
        for sequence in 48..52u16 {
            let mut request = RaopTimingRequest::new().encode(sequence);
            let reference = NtpTimestamp::now();
            request[24..32].copy_from_slice(&reference.encode());
            expected_references.insert(sequence, reference.encode());
            self.control.send_to(&request, self.control_address).await?;
        }
        let mut received = Vec::new();
        for _ in 0..4 {
            let mut response = [0; 32];
            let (len, peer) = timeout(WAIT, self.timing.recv_from(&mut response)).await??;
            assert_eq!(peer.port(), self.timing_address.port());
            assert_eq!(len, 32);
            let packet = RaopTimingResponse::decode(&response)?;
            let sequence = u16::from_be_bytes(response[2..4].try_into()?);
            received.push(sequence);
            assert_eq!(
                packet.reference_time.encode(),
                expected_references
                    .remove(&sequence)
                    .ok_or("unexpected timing response sequence")?
            );
            assert_ne!(packet.receive_time.encode(), [0u8; 8]);
            assert_ne!(packet.send_time.encode(), [0u8; 8]);
        }
        assert!(expected_references.is_empty());
        received.sort_unstable();
        assert_eq!(received, vec![48, 49, 50, 51]);
        Ok(())
    }

    async fn connect(transport: &RaopTcpTransport) -> Result<Self, Box<dyn std::error::Error>> {
        // Legacy RAOP uses the sender's single UDP 521 control/timing socket
        // for both directions. Forwarded queries return to its bound port,
        // not to an invented second sender port absent from SETUP.
        // Both sender roles share the bound UDP port used for replies; each
        // request explicitly selects receiver control 821 or receiver timing 521.
        let socket = Arc::new(UdpSocket::bind((HOST, 0)).await?);
        Ok(Self {
            control_address: (HOST, transport.control_port.ok_or("missing control port")?).into(),
            timing_address: (HOST, transport.timing_port.ok_or("missing timing port")?).into(),
            control: socket.clone(),
            timing: socket,
        })
    }

    async fn timing_exchange(&self) -> Result<(), Box<dyn std::error::Error>> {
        let request = airplay2::protocol::rtp::raop_timing::RaopTimingRequest {
            reference_time: NtpTimestamp::now(),
        }
        .encode(9);
        self.timing.send_to(&request, self.timing_address).await?;
        let mut response = [0u8; 32];
        let (count, peer) = timeout(WAIT, self.timing.recv_from(&mut response)).await??;
        assert_eq!(peer, self.timing_address);
        assert_eq!(count, 32);
        assert_eq!(&response[..4], &[0x80, 0xd3, 0, 9]);
        assert_eq!(&response[8..16], &request[8..16]);
        assert_ne!(&response[16..24], &[0; 8]);
        assert_ne!(&response[24..32], &[0; 8]);
        Ok(())
    }

    async fn sync(
        &self,
        rtp_timestamp: u32,
        next_timestamp: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.control
            .send_to(
                &SyncPacket::new(rtp_timestamp, NtpTimestamp::now(), next_timestamp, true).encode(),
                self.control_address,
            )
            .await?;
        Ok(())
    }
}

struct Negotiated {
    control: Control,
    audio: TcpStream,
    udp: UdpServices,
    transport: RaopTcpTransport,
    streamer: RaopStreamer,
}

async fn announce(
    _receiver: &LocalReceiver,
    control: &mut Control,
) -> Result<(), Box<dyn std::error::Error>> {
    let sdp = control
        .session
        .prepare_announce_for_client(&HOST.to_string())
        .map_err(std::io::Error::other)?;
    let request = control.session.announce_request(&sdp);
    let response = control.request(request, Method::Announce).await?;
    assert_eq!(response.status, StatusCode::OK);
    Ok(())
}

async fn negotiate(
    receiver: &LocalReceiver,
    record: bool,
    send_udp_sync: bool,
) -> Result<Negotiated, Box<dyn std::error::Error>> {
    let mut control = Control::connect(receiver).await?;
    control.exchange(Method::Options).await?;
    announce(receiver, &mut control).await?;
    let streamer = make_streamer(&control.session)?;
    let request = control.session.setup_tcp_request(0, 0);
    // SETUP is split at every few bytes, while the data connection is wholly
    // separate. The requested source transport has no mock UDP parameters.
    let response = control.request(request, Method::Setup).await?;
    assert_eq!(response.status, StatusCode::OK);
    let transport = control
        .session
        .tcp_transport()
        .cloned()
        .ok_or("did not negotiate TCP without a UDP fallback")?;
    assert_ne!(transport.server_port, 0);
    assert_ne!(transport.server_port, receiver.address.port());
    let udp = UdpServices::connect(&transport).await?;
    udp.timing_exchange()
        .await
        .map_err(|error| format!("timing before accept failed: {error}"))?;
    let audio = timeout(WAIT, TcpStream::connect((HOST, transport.server_port))).await??;
    assert_eq!(audio.peer_addr()?.ip(), receiver.address.ip());
    // The separately accepted audio socket, not the RTSP connection, carries RTP.
    assert_eq!(audio.peer_addr()?.port(), transport.server_port);
    assert_ne!(audio.peer_addr()?.port(), receiver.address.port());
    assert_ne!(control.stream.peer_addr()?, audio.peer_addr()?);
    if send_udp_sync {
        udp.sync(FIRST_TIMESTAMP, FIRST_TIMESTAMP + 352).await?;
    }
    if record {
        let response = control.exchange(Method::Record).await?;
        assert_eq!(response.status, StatusCode::OK);
        udp.timing_exchange()
            .await
            .map_err(|error| format!("timing after RECORD failed: {error}"))?;
    }
    // The accepted audio socket must be a real live TCP stream.
    audio.set_nodelay(true)?;
    Ok(Negotiated {
        control,
        audio,
        udp,
        transport,
        streamer,
    })
}

fn make_streamer(session: &RaopRtspSession) -> Result<RaopStreamer, Box<dyn std::error::Error>> {
    let keys = session
        .session_keys()
        .ok_or("missing generated RSA/ALAC key")?;
    Ok(RaopStreamer::new(
        keys,
        RaopStreamConfig {
            initial_sequence: FIRST_SEQUENCE,
            initial_timestamp: Some(FIRST_TIMESTAMP),
            ssrc: session.stream_id(),
            ..RaopStreamConfig::default()
        },
    ))
}

fn alac(sequence: usize) -> Result<(Vec<u8>, Vec<i16>), Box<dyn std::error::Error>> {
    let format = FormatDescription::alac(44_100.0, 352, 2);
    let mut encoder = AlacEncoder::new(&format);
    let mut pcm = Vec::with_capacity(352 * 4);
    let mut expected = Vec::with_capacity(352 * 2);
    for frame in 0..352i32 {
        let left = i16::try_from((frame + i32::try_from(sequence)? * 31) % 2_001 - 1_000)?;
        let right = -left / 3;
        pcm.extend_from_slice(&left.to_le_bytes());
        pcm.extend_from_slice(&right.to_le_bytes());
        expected.push(left);
        expected.push(right);
    }
    let mut encoded = vec![0u8; 4096];
    let bytes = encoder.encode(
        &FormatDescription::pcm::<i16>(44_100.0, 2),
        &pcm,
        &mut encoded,
    );
    assert!(bytes > 16, "not a real encoded ALAC frame: {bytes}");
    encoded.truncate(bytes);
    Ok((encoded, expected))
}

async fn encode_packet(
    negotiated: &mut Negotiated,
    sequence: usize,
) -> Result<(Vec<u8>, Decoded), Box<dyn std::error::Error>> {
    encode_stream_packet(&mut negotiated.streamer, sequence).await
}

async fn encode_stream_packet(
    streamer: &mut RaopStreamer,
    sequence: usize,
) -> Result<(Vec<u8>, Decoded), Box<dyn std::error::Error>> {
    let (encoded, samples) = alac(sequence)?;
    encode_payload_packet(streamer, sequence, &encoded, samples).await
}

async fn encode_pulse_escape_packet(
    streamer: &mut RaopStreamer,
    sequence: usize,
) -> Result<(Vec<u8>, Decoded), Box<dyn std::error::Error>> {
    // Reuse the same PCM fixture: only this ALAC representation differs.
    let (_, samples) = alac(sequence)?;
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for value in samples.iter().copied() {
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    let encoded = airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&pcm)?;
    encode_payload_packet(streamer, sequence, &encoded, samples).await
}

async fn encode_payload_packet(
    streamer: &mut RaopStreamer,
    sequence: usize,
    encoded: &[u8],
    samples: Vec<i16>,
) -> Result<(Vec<u8>, Decoded), Box<dyn std::error::Error>> {
    let packet = streamer.encode_frame(encoded).to_vec();
    let timestamp = u32::from_be_bytes(packet[4..8].try_into()?);
    assert_eq!(packet[1] & 0x7f, 96);
    assert_eq!(
        u16::from_be_bytes(packet[2..4].try_into()?),
        FIRST_SEQUENCE.wrapping_add(u16::try_from(sequence)?)
    );
    let mut framed = vec![b'$', 0];
    framed.extend_from_slice(&u16::try_from(packet.len())?.to_be_bytes());
    framed.extend_from_slice(&packet);
    Ok((framed, Decoded { timestamp, samples }))
}

async fn decoded_for(
    events: &mut broadcast::Receiver<ReceiverEvent>,
    duration: Duration,
) -> Result<Vec<Decoded>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + duration;
    let mut decoded = Vec::new();
    while Instant::now() < deadline {
        let event = timeout(
            deadline.saturating_duration_since(Instant::now()),
            events.recv(),
        )
        .await;
        match event {
            Ok(Ok(ReceiverEvent::AudioData {
                timestamp,
                samples,
                concealed: false,
                ..
            })) => decoded.push(Decoded { timestamp, samples }),
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    Ok(decoded)
}

async fn drain_no_audio(
    events: &mut broadcast::Receiver<ReceiverEvent>,
) -> Result<(), Box<dyn std::error::Error>> {
    let decoded = decoded_for(events, Duration::from_millis(150)).await?;
    assert!(decoded.is_empty(), "unexpected decoded audio: {decoded:?}");
    Ok(())
}

async fn expect_eof(audio: &mut TcpStream) -> Result<(), Box<dyn std::error::Error>> {
    match timeout(WAIT, audio.read(&mut [0u8; 32])).await? {
        Ok(0) => {}
        Ok(bytes) => return Err(format!("audio socket did not close ({bytes} bytes)").into()),
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

async fn ports_closed(negotiated: &Negotiated) -> Result<(), Box<dyn std::error::Error>> {
    for (port, name) in [
        (negotiated.udp.control_address.port(), "control"),
        (negotiated.udp.timing_address.port(), "timing"),
    ] {
        timeout(WAIT, async {
            loop {
                match UdpSocket::bind((HOST, port)).await {
                    Ok(socket) => {
                        drop(socket);
                        break;
                    }
                    Err(error) if error.kind() == ErrorKind::AddrInUse => {
                        sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("{name} port cleanup failed: {error}"),
                }
            }
        })
        .await?;
    }
    timeout(WAIT, async {
        loop {
            match TcpStream::connect((HOST, negotiated.transport.server_port)).await {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => break,
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                Ok(_) => sleep(Duration::from_millis(10)).await,
                Err(_) => break,
            }
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn tcp_without_udp_sync_decodes() -> Result<(), Box<dyn std::error::Error>> {
    // PulseAudio's ordinary TCP audio path does not send the UDP control and
    // synchronization packets used for UDP audio. Only valid negotiated data,
    // not a UDP sync, may enable decoding after RECORD.
    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, false, false).await?;
    let response = negotiated.control.exchange(Method::Record).await?;
    assert_eq!(response.status, StatusCode::OK);

    let (packet, expected) = encode_pulse_escape_packet(&mut negotiated.streamer, 0).await?;
    negotiated.audio.write_all(&packet).await?;
    let decoded = decoded_for(&mut receiver.events, Duration::from_millis(750)).await?;
    assert_eq!(decoded, vec![expected]);

    let response = negotiated.control.exchange(Method::Teardown).await?;
    assert_eq!(response.status, StatusCode::OK);
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn unencrypted_tcp_media_decodes() -> Result<(), Box<dyn std::error::Error>> {
    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut control = Control::connect(&receiver).await?;
    let no_keys = format!(
        "v=0\r\no=- 0 0 IN IP4 {HOST}\r\ns=AirTunes\r\nc=IN IP4 {HOST}\r\nt=0 0\r\nm=audio 0 \
         RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 \
         44100\r\n"
    );
    let request = control.session.announce_request(&no_keys);
    assert_eq!(
        control.request(request, Method::Announce).await?.status,
        StatusCode::OK
    );
    let request = control.session.setup_tcp_request(0, 0);
    assert_eq!(
        control.request(request, Method::Setup).await?.status,
        StatusCode::OK
    );
    let port = control
        .session
        .tcp_transport()
        .ok_or("no TCP transport")?
        .server_port;
    let mut audio = timeout(WAIT, TcpStream::connect((HOST, port))).await??;
    assert_eq!(
        control.exchange(Method::Record).await?.status,
        StatusCode::OK
    );

    // Take the RTP framing from an encrypting streamer and put the plaintext
    // payload back; AES-CBC here never changes the length.
    let mut streamer = RaopStreamer::new(
        &airplay2::protocol::raop::RaopSessionKeys::generate()?,
        RaopStreamConfig {
            initial_sequence: FIRST_SEQUENCE,
            initial_timestamp: Some(FIRST_TIMESTAMP),
            ..RaopStreamConfig::default()
        },
    );
    let (_, samples) = alac(0)?;
    let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let encoded = airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&pcm)?;
    let (mut packet, expected) = encode_payload_packet(&mut streamer, 0, &encoded, samples).await?;
    let payload = packet.len() - encoded.len();
    packet[payload..].copy_from_slice(&encoded);
    audio.write_all(&packet).await?;
    let decoded = decoded_for(&mut receiver.events, Duration::from_millis(750)).await?;
    assert_eq!(decoded, vec![expected]);
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn real_rsa_alac_separate_tcp_receiver_round_trip() -> Result<(), Box<dyn std::error::Error>>
{
    let _ = tracing_subscriber::fmt()
        .with_env_filter("airplay2=debug")
        .with_test_writer()
        .try_init();
    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, false, true).await?;
    let mut pre_record = make_streamer(&negotiated.control.session)?;
    let (before_record, _) = encode_stream_packet(&mut pre_record, 0).await?;
    negotiated.audio.write_all(&before_record).await?;
    drain_no_audio(&mut receiver.events).await?;

    let response = negotiated.control.exchange(Method::Record).await?;
    assert_eq!(response.status, StatusCode::OK);
    negotiated
        .udp
        .timing_exchange()
        .await
        .map_err(|error| format!("post-RECORD timing failed: {error}"))?;
    negotiated
        .udp
        .control_timing_queries()
        .await
        .map_err(|error| format!("control to timing queries failed: {error}"))?;
    negotiated
        .udp
        .sync(FIRST_TIMESTAMP, FIRST_TIMESTAMP + 1056)
        .await?;
    let mut expected = BTreeMap::new();
    let mut framed = Vec::new();
    for sequence in 0..8 {
        let (packet, decoded) = encode_packet(&mut negotiated, sequence).await?;
        expected.insert(decoded.timestamp, decoded);
        framed.push(packet);
    }
    // Split one RTP header across reads and coalesce/reverse four TCP frames.
    let fourth = framed.pop().ok_or("missing frame")?;
    for chunk in fourth[..13].chunks(2) {
        negotiated.audio.write_all(chunk).await?;
    }
    negotiated.audio.write_all(&fourth[13..]).await?;
    let mut coalesced = framed.pop().ok_or("missing coalesced frame")?;
    coalesced.extend(framed.pop().ok_or("missing coalesced frame")?);
    negotiated.audio.write_all(&coalesced).await?;
    negotiated
        .audio
        .write_all(&framed.pop().ok_or("missing final frame")?)
        .await?;
    // Subsequent TCP packets advance the native reorder cursor and drain the
    // previously out-of-order range; the last packet stays queued by design.
    for packet in std::mem::take(&mut framed) {
        for chunk in packet.chunks(11) {
            negotiated.audio.write_all(chunk).await?;
        }
    }
    let decoded = decoded_for(&mut receiver.events, Duration::from_millis(500)).await?;
    let actual: BTreeMap<_, _> = decoded
        .into_iter()
        .map(|frame| (frame.timestamp, frame))
        .collect();
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "exact stereo ALAC/RTP packet round trip"
    );
    assert_eq!(actual, expected, "exact stereo ALAC decode");
    negotiated.udp.timing_exchange().await?;

    let response = negotiated.control.exchange(Method::Teardown).await?;
    assert_eq!(response.status, StatusCode::OK);
    expect_eof(&mut negotiated.audio).await?;
    ports_closed(&negotiated).await?;
    negotiated
        .udp
        .timing_exchange()
        .await
        .expect_err("timing survived teardown");
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn generic_profile_refuses_tcp_and_draft_takes_it_unencrypted()
-> Result<(), Box<dyn std::error::Error>> {
    let receiver = LocalReceiver::start(RaopReceiverProfile::Generic).await?;
    let session = receiver.session();
    let mut control = Control {
        stream: TcpStream::connect(receiver.address).await?,
        session,
        codec: RtspCodec::new().with_max_size(64 * 1024),
    };
    let request = control.session.options_request();
    assert_eq!(
        control.request(request, Method::Options).await?.status,
        StatusCode::OK
    );
    let sdp = control
        .session
        .prepare_announce_for_client(&HOST.to_string())
        .map_err(std::io::Error::other)?;
    let request = control.session.announce_request(&sdp);
    assert_eq!(
        control.request(request, Method::Announce).await?.status,
        StatusCode::OK
    );
    let request = control.session.setup_tcp_request(0, 0);
    let response = control.request_with_process(request, None).await?;
    assert_eq!(response.status.as_u16(), 461);
    receiver.stop().await?;

    let receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut control = Control::connect(&receiver).await?;
    let no_keys = format!(
        "v=0\r\no=- 0 0 IN IP4 {HOST}\r\ns=AirTunes\r\nc=IN IP4 {HOST}\r\nt=0 0\r\nm=audio 0 \
         RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 352 0 16 40 10 14 2 255 0 0 \
         44100\r\n"
    );
    // A gen 1 accepts TCP SETUP after an unencrypted ANNOUNCE.
    let request = control.session.announce_request(&no_keys);
    assert_eq!(
        control.request(request, Method::Announce).await?.status,
        StatusCode::OK
    );
    let request = control.session.setup_tcp_request(0, 0);
    assert_eq!(
        control.request_with_process(request, None).await?.status,
        StatusCode::OK
    );
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn partial_and_coalesced_rtsp_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
    let receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut first = Control::connect(&receiver).await?;
    let mut request = Vec::new();
    request.extend_from_slice(b"OPTIONS rtsp://127.0.0.1/one RTSP/1.0\r\nCSeq: 51\r\n");
    first.send_bytes(&request).await?;
    assert!(
        tokio::select! {
            result = first.response(None) => {
                panic!("partial RTSP unexpectedly produced a response or error: {result:?}");
            }
            () = sleep(Duration::from_millis(100)) => None::<()>,
        }
        .is_none(),
        "partial RTSP response arrived before the header terminator"
    );
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(b"OPTIONS rtsp://127.0.0.1/two RTSP/1.0\r\nCSeq: 52\r\n\r\n");
    first.send_bytes(&request).await?;
    for expected in [51, 52] {
        let response = first.response(None).await?;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.headers.cseq(), Some(expected));
    }
    drop(first);

    let receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut other = Control::connect(&receiver).await?;
    other
        .send_bytes(
            b"OPTIONS rtsp://127.0.0.1/bad RTSP/1.0\r\nCSeq: 53\r\nContent-Length: 16777217\r\n\r\n",
        )
        .await?;
    // Like the device, the draft profile answers nothing while it waits for a
    // body it will never buffer in full.
    assert!(
        timeout(Duration::from_millis(200), other.response(None))
            .await
            .is_err(),
        "oversized RTSP input must not be answered"
    );
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn malformed_frames_and_partial_eof_cancel_owned_sockets()
-> Result<(), Box<dyn std::error::Error>> {
    for (label, bad_bytes) in [
        ("wrong channel", vec![b'$', 1, 0, 12]),
        ("truncated RTP", vec![b'$', 0, 0, 11, 0x80]),
        ("oversized total queue", {
            let mut bytes = vec![b'$', 0, 0xff, 0xff];
            bytes.resize(70_000, 0x80);
            bytes
        }),
    ] {
        let mut receiver =
            LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
        let mut negotiated = negotiate(&receiver, true, true).await?;
        negotiated.audio.write_all(&bad_bytes).await?;
        if label != "truncated RTP" {
            expect_eof(&mut negotiated.audio).await?;
        } else {
            negotiated.audio.shutdown().await?;
            let mut response = [0u8; 2];
            let count = timeout(WAIT, negotiated.audio.read(&mut response)).await??;
            assert_eq!(count, 0);
        }
        drain_no_audio(&mut receiver.events).await?;
        ports_closed(&negotiated).await?;
        receiver.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn wrong_key_and_unacknowledged_record_publish_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, false, true).await?;
    let (before, _) = encode_packet(&mut negotiated, 0).await?;
    negotiated.audio.write_all(&before).await?;
    drain_no_audio(&mut receiver.events).await?;
    // Obtain the actual RECORD reply, then remove its mandatory CSeq. The real
    // source session must refuse this acknowledgement before changing state.
    let request = negotiated
        .control
        .session
        .record_request(FIRST_SEQUENCE, FIRST_TIMESTAMP);
    negotiated.control.send_bytes(&request.encode()).await?;
    let mut response = negotiated.control.response(None).await?;
    assert_eq!(response.status, StatusCode::OK);
    response.headers.remove("cseq");
    assert!(response.headers.cseq().is_none());
    let error = negotiated
        .control
        .session
        .process_response(Method::Record, &response);
    assert!(error.is_err(), "formal RECORD without CSeq was accepted");
    assert_eq!(
        negotiated.control.session.state(),
        RaopSessionState::SettingUp
    );
    receiver.stop().await?;
    ports_closed(&negotiated).await?;

    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, true, true).await?;
    let keys = airplay2::protocol::raop::RaopSessionKeys::generate()?;
    negotiated.streamer = RaopStreamer::new(
        &keys,
        RaopStreamConfig {
            initial_sequence: FIRST_SEQUENCE,
            initial_timestamp: Some(FIRST_TIMESTAMP),
            ssrc: negotiated.control.session.stream_id(),
            ..RaopStreamConfig::default()
        },
    );
    let (wrong_key, _) = encode_packet(&mut negotiated, 0).await?;
    negotiated.audio.write_all(&wrong_key).await?;
    let decoded = decoded_for(&mut receiver.events, Duration::from_millis(250)).await?;
    assert!(
        decoded.is_empty(),
        "wrong negotiated key published: {decoded:?}"
    );
    receiver.stop().await?;
    ports_closed(&negotiated).await?;

    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, true, true).await?;
    let (partial, _) = encode_packet(&mut negotiated, 0).await?;
    negotiated
        .audio
        .write_all(&partial[..partial.len() - 3])
        .await?;
    let response = negotiated.control.exchange(Method::Teardown).await?;
    assert_eq!(response.status, StatusCode::OK);
    expect_eof(&mut negotiated.audio).await?;
    drain_no_audio(&mut receiver.events).await?;
    ports_closed(&negotiated).await?;
    receiver.stop().await?;
    Ok(())
}

#[tokio::test]
async fn preemption_stops_a_listener_that_never_connected() -> Result<(), Box<dyn std::error::Error>>
{
    let receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut first = Control::connect(&receiver).await?;
    announce(&receiver, &mut first).await?;
    let request = first.session.setup_tcp_request(0, 0);
    assert_eq!(
        first.request(request, Method::Setup).await?.status,
        StatusCode::OK
    );
    let transport = first
        .session
        .tcp_transport()
        .cloned()
        .ok_or("no TCP setup")?;
    // No outgoing media socket is opened for this first negotiated setup.
    let second = negotiate(&receiver, false, true).await?;
    timeout(WAIT, async {
        loop {
            if TcpStream::connect((HOST, transport.server_port))
                .await
                .is_err()
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    receiver.stop().await?;
    drop(second);
    Ok(())
}

#[tokio::test]
async fn gap_survives_regular_packets_and_full_original_recovery_decodes()
-> Result<(), Box<dyn std::error::Error>> {
    let mut receiver = LocalReceiver::start(RaopReceiverProfile::AirPortExpressGen1Draft).await?;
    let mut negotiated = negotiate(&receiver, true, true).await?;
    negotiated.udp.control_timing_queries().await?;
    let mut packets = Vec::new();
    let mut expected = BTreeMap::new();
    for sequence in 0..20 {
        let (packet, decoded) = encode_packet(&mut negotiated, sequence).await?;
        expected.insert(decoded.timestamp, decoded);
        packets.push(packet);
    }
    // Only a few regular packets precede the recovery: Windows rounds each 8 ms
    // sleep up to its ~16 ms timer tick, and the receiver conceals the gap 100 ms
    // after it opens.
    for index in [0usize, 2, 3] {
        negotiated.audio.write_all(&packets[index]).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    let mut request = [0u8; 16];
    let size = timeout(
        Duration::from_millis(160),
        negotiated.udp.control.recv(&mut request),
    )
    .await??;
    assert_eq!(&request[..4], &[0x80, 0xd5, 0, 1]);
    assert_eq!(
        u16::from_be_bytes([request[4], request[5]]),
        FIRST_SEQUENCE + 1
    );
    assert_eq!(u16::from_be_bytes([request[6], request[7]]), 1);
    let mut recovered = vec![0x80, 0xd6];
    recovered.extend_from_slice(&(FIRST_SEQUENCE + 1).to_be_bytes());
    recovered.extend_from_slice(&packets[1][4..]);
    negotiated
        .udp
        .control
        .send_to(&recovered, negotiated.udp.control_address)
        .await?;
    for packet in &packets[4..20] {
        negotiated.audio.write_all(packet).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    assert!(size == 8);
    let decoded = decoded_for(&mut receiver.events, Duration::from_millis(500)).await?;
    for frame in &decoded {
        assert_eq!(frame, &expected[&frame.timestamp]);
    }
    assert!(
        decoded
            .iter()
            .any(|frame| frame.timestamp == FIRST_TIMESTAMP + 352)
    );
    negotiated.control.exchange(Method::Teardown).await?;
    expect_eof(&mut negotiated.audio).await?;
    ports_closed(&negotiated).await?;
    receiver.stop().await?;
    Ok(())
}
