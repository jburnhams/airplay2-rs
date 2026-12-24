//! Isolated gen 1 TCP-spike tests. All sockets bind explicitly to loopback.

#[path = "../examples/raop_tcp_probe.rs"]
mod tcp_probe;

use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::protocol::raop::{
    RaopRtspSession, RaopSessionState, RaopTcpTransport, parse_session_keys,
};
use airplay2::protocol::rtp::NtpTimestamp;
use airplay2::protocol::rtp::raop::RaopAudioPacket;
use airplay2::protocol::rtp::tcp::{
    FRAME_HEADER_LEN, FramedRaopPacket, PulseRaopSync, RaopTcpDecoder, TcpFramingError,
    frame_raop_audio, frame_raop_audio_with_limit, recover_original_retransmission,
};
use airplay2::protocol::rtsp::server_codec::{ResponseBuilder, RtspServerCodec, encode_response};
use airplay2::protocol::rtsp::{Headers, Method, RtspRequest, RtspResponse, StatusCode};
use airplay2::{AirPlaySession, RaopClientConfig, RaopSessionImpl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const TIMEOUT: Duration = Duration::from_secs(5);

fn rtp(len: usize, sequence: u16, timestamp: u32) -> Vec<u8> {
    assert!(len >= 12);
    let mut packet = vec![0x5a; len];
    packet[0] = 0x80;
    packet[1] = 0xe0;
    packet[2..4].copy_from_slice(&sequence.to_be_bytes());
    packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
    packet[8..12].copy_from_slice(&0x1020_3040u32.to_be_bytes());
    packet
}

fn assert_contents(decoded: &FramedRaopPacket, packet: &[u8]) {
    assert_eq!(decoded.channel(), 0);
    assert_eq!(decoded.framed_len(), packet.len());
    assert_eq!(
        decoded.header().sequence,
        u16::from_be_bytes([packet[2], packet[3]])
    );
    assert_eq!(
        decoded.header().timestamp,
        u32::from_be_bytes(packet[4..8].try_into().unwrap())
    );
    assert_eq!(decoded.complete_packet(), packet);
}

#[test]
fn prefix_counts_the_complete_1420_byte_rtp_packet() {
    let packet = rtp(1420, 0xdead, 0xbeef_1234);
    let framed = frame_raop_audio(&packet).unwrap();
    assert_eq!(&framed[..4], &[0x24, 0x00, 0x05, 0x8c]);
    assert_eq!(framed.len(), 1424);
    assert!(frame_raop_audio_with_limit(&packet, 1419).is_err());

    let mut decoder = RaopTcpDecoder::new();
    let chunks = framed.chunks(13).collect::<Vec<_>>();
    for (index, fragment) in chunks.iter().enumerate() {
        decoder.push(fragment).unwrap();
        if index + 1 < chunks.len() {
            assert!(
                decoder.next_packet().unwrap().is_none(),
                "premature packet at fragment {index}"
            );
        }
    }
    assert_contents(&decoder.next_packet().unwrap().unwrap(), &packet);
    assert!(decoder.next_packet().unwrap().is_none());
}

#[test]
fn arbitrary_fragment_boundaries_and_coalesced_frames_preserve_packets() {
    let first = rtp(340, 0x5345, 120_000);
    let second = rtp(12, 0x5346, 120_352);
    let first_frame = frame_raop_audio(&first).unwrap();
    let encoded = [first_frame.clone(), frame_raop_audio(&second).unwrap()].concat();

    for split in 0..=encoded.len() {
        let mut decoder = RaopTcpDecoder::with_limit(1024);
        decoder.push(&encoded[..split]).unwrap();
        let mut input = &encoded[split..];
        let mut decoded = Vec::new();
        loop {
            while let Some(packet) = decoder.next_packet().unwrap() {
                decoded.push(packet.into_complete_packet());
            }
            if input.is_empty() {
                break;
            }
            let count = input.len().min(2);
            decoder.push(&input[..count]).unwrap_or_else(|error| {
                panic!("fragment split={split}, decoder={decoder:?}: {error}")
            });
            input = &input[count..];
        }
        assert_eq!(decoded, [first.clone(), second.clone()], "split {split}");
        assert_eq!(decoder.buffered_len(), 0);
    }

    let mut decoder = RaopTcpDecoder::with_limit(first.len());
    decoder.push(&encoded).unwrap();
    assert!(decoder.buffered_len() <= FRAME_HEADER_LEN + first.len());
    assert_contents(&decoder.next_packet().unwrap().unwrap(), &first);
    decoder.push(&encoded[first_frame.len()..]).unwrap();
    assert_contents(&decoder.next_packet().unwrap().unwrap(), &second);
}

#[test]
fn queue_budget_counts_all_wire_bytes_and_survives_coalesced_input() {
    for limit in [12, 1024] {
        let packets = (0..4)
            .map(|sequence| frame_raop_audio(&rtp(limit, sequence, 0)).unwrap())
            .collect::<Vec<_>>();
        let three = packets[..3].concat();
        let mut decoder = RaopTcpDecoder::with_limit(limit);
        decoder.push(&three).unwrap();
        // Two complete frames plus a complete-but-undrained third are retained.
        assert_eq!(decoder.buffered_len(), FRAME_HEADER_LEN + limit);
        assert!(matches!(
            decoder.push(&[0]),
            Err(TcpFramingError::ReadBudgetExceeded { .. })
        ));
        for (index, packet) in packets[..3].iter().enumerate() {
            assert_contents(
                &decoder.next_packet().unwrap().unwrap(),
                &packet[FRAME_HEADER_LEN..],
            );
            if index == 0 {
                decoder.push(&packets[3]).unwrap();
            }
        }
        assert_contents(
            &decoder.next_packet().unwrap().unwrap(),
            &packets[3][FRAME_HEADER_LEN..],
        );
        assert!(decoder.next_packet().unwrap().is_none());
    }

    // Seven tiny coalesced frames exceed a deliberately tiny wire budget,
    // never triggering a retained-buffer assertion. Under the standard larger
    // budget, accepting and draining those frames is legitimate.
    let tiny = frame_raop_audio(&rtp(12, 0, 0)).unwrap();
    let seven = std::iter::repeat_n(tiny, 7).flatten().collect::<Vec<_>>();
    let mut bounded = RaopTcpDecoder::with_limit(12);
    assert!(matches!(
        bounded.push(&seven),
        Err(TcpFramingError::ReadBudgetExceeded { .. })
    ));
    assert!(bounded.next_packet().unwrap().is_none());

    let mut decoder = RaopTcpDecoder::new();
    decoder.push(&seven).unwrap();
    for _ in 0..7 {
        assert_contents(&decoder.next_packet().unwrap().unwrap(), &rtp(12, 0, 0));
    }
    assert!(decoder.next_packet().unwrap().is_none());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientRecordReply {
    MissingCSeq,
    WrongCSeq,
    Delay,
    Success,
}

/// Inert generic-client peer. Only these fixed legacy RTSP behaviors are
/// supported; no request text, command, or arbitrary script is executed.
async fn run_udp_client_mock(
    listener: TcpListener,
    reply: ClientRecordReply,
    first_record_succeeds: bool,
) -> (std::io::Result<()>, UdpSocket) {
    let audio = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let control = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let timing = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let audio_port = audio.local_addr().unwrap().port();
    let result = async {
        let (mut stream, _) = listener.accept().await?;
        let mut codec = RtspServerCodec::new();
        for expected in [Method::Options, Method::Announce, Method::Setup] {
            let request = next_request(&mut stream, &mut codec).await?;
            assert_eq!(request.method, expected);
            let transport = if expected == Method::Setup {
                Some(format!(
                    "RTP/AVP/UDP;unicast;mode=record;server_port={};control_port={};timing_port={}",
                    audio_port,
                    control.local_addr()?.port(),
                    timing.local_addr()?.port(),
                ))
            } else {
                None
            };
            acknowledge(&mut stream, &request, StatusCode::OK, transport.as_deref()).await?;
        }
        let mut records = 0usize;
        loop {
            let request = next_request(&mut stream, &mut codec).await?;
            if request.method == Method::Record {
                records += 1;
                let behavior = if first_record_succeeds && records == 1 {
                    ClientRecordReply::Success
                } else {
                    reply
                };
                match behavior {
                    ClientRecordReply::Success => {
                        acknowledge(&mut stream, &request, StatusCode::OK, None).await?;
                    }
                    ClientRecordReply::Delay => {
                        // An unacknowledged RECORD, never a fabricated 200.
                        tokio::time::sleep(Duration::from_secs(6)).await;
                        if !first_record_succeeds {
                            return Ok(());
                        }
                    }
                    ClientRecordReply::MissingCSeq | ClientRecordReply::WrongCSeq => {
                        let cseq = request.headers.cseq().unwrap()
                            + u32::from(behavior == ClientRecordReply::WrongCSeq);
                        let cseq = (behavior == ClientRecordReply::WrongCSeq).then_some(cseq);
                        let response = response(cseq, StatusCode::OK, &[]);
                        stream.write_all(&encode_response(&response)).await?;
                        return Ok(());
                    }
                }
            } else {
                assert!(matches!(
                    request.method,
                    Method::Flush | Method::SetParameter | Method::Teardown
                ));
                acknowledge(&mut stream, &request, StatusCode::OK, None).await?;
                if request.method == Method::Teardown {
                    return Ok(());
                }
            }
        }
    }
    .await;
    (result, audio)
}

fn new_udp_client(address: SocketAddr, allow_record_timeout: bool) -> RaopSessionImpl {
    RaopSessionImpl::with_config(
        &address.ip().to_string(),
        address.port(),
        &RaopClientConfig {
            // Exercise an actual UDP media socket without external audio or ALAC.
            unencrypted_pcm: true,
            allow_record_timeout,
            ..Default::default()
        },
    )
}

async fn assert_no_audio(socket: &UdpSocket) {
    let mut buffer = [0u8; 2048];
    assert!(
        tokio::time::timeout(Duration::from_millis(100), socket.recv(&mut buffer))
            .await
            .is_err(),
        "unacknowledged RECORD must not put media on the audio socket",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_client_rejects_bad_record_cseq_and_stays_not_playing() {
    for reply in [ClientRecordReply::MissingCSeq, ClientRecordReply::WrongCSeq] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(run_udp_client_mock(listener, reply, false));
        let mut client = new_udp_client(address, false);
        let error = client.connect().await.unwrap_err();
        assert!(error.to_string().contains("CSeq"));
        assert!(!client.is_connected());
        assert!(!client.playback_state().await.is_playing);
        client.stream_audio(&[0, 0, 0, 0]).await.unwrap();
        let (result, audio) = mock.await.unwrap();
        result.unwrap();
        assert_no_audio(&audio).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_timeout_never_allows_media() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mock = tokio::spawn(run_udp_client_mock(
        listener,
        ClientRecordReply::Delay,
        false,
    ));
    let mut client = new_udp_client(address, true);
    let error = client.connect().await.unwrap_err();
    assert!(matches!(error, airplay2::error::AirPlayError::Timeout));
    assert!(!client.playback_state().await.is_playing);
    client.play().await.unwrap();
    assert!(!client.playback_state().await.is_playing);
    client.stream_audio(&[0, 0, 0, 0]).await.unwrap();
    client.disconnect().await.unwrap();
    let (result, audio) = mock.await.unwrap();
    result.unwrap();
    assert_no_audio(&audio).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_flushes_and_never_records_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The mock rejects PAUSE, and a second RECORD would time out.
    let mock = tokio::spawn(run_udp_client_mock(
        listener,
        ClientRecordReply::Delay,
        true,
    ));
    let mut client = new_udp_client(address, false);
    client.connect().await.unwrap();
    client.pause().await.unwrap();
    assert!(!client.playback_state().await.is_playing);
    client.play().await.unwrap();
    assert!(client.playback_state().await.is_playing);
    client.disconnect().await.unwrap();
    mock.await.unwrap().0.unwrap();
}

struct OneByteReader<'a>(&'a [u8]);

impl Read for OneByteReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let Some((&byte, remainder)) = self.0.split_first() else {
            return Ok(0);
        };
        out[0] = byte;
        self.0 = remainder;
        Ok(1)
    }
}

#[test]
fn partial_socket_reads_and_truncated_eof_are_distinct() {
    let packet = rtp(1420, 7, 9001);
    let framed = frame_raop_audio(&packet).unwrap();
    let mut decoder = RaopTcpDecoder::new();
    let decoded = decoder
        .read_framed_packet(&mut OneByteReader(&framed))
        .unwrap()
        .unwrap();
    assert_contents(&decoded, &packet);
    assert!(
        decoder
            .read_framed_packet(&mut OneByteReader(&[]))
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        decoder.read_framed_packet(&mut OneByteReader(&framed[..framed.len() - 1])),
        Err(TcpFramingError::UnexpectedEof(1423))
    ));
}

#[test]
fn invalid_and_oversized_frames_fail_before_payload_allocation() {
    let mut too_short = rtp(12, 0, 0);
    too_short.truncate(11);
    assert!(matches!(
        frame_raop_audio(&too_short),
        Err(TcpFramingError::PacketTooShort(11))
    ));
    assert!(matches!(
        frame_raop_audio_with_limit(&rtp(1025, 0, 0), 1024),
        Err(TcpFramingError::PacketTooLong {
            length: 1025,
            limit: 1024
        })
    ));
    assert!(frame_raop_audio(&vec![0; u16::MAX as usize + 1]).is_err());
    assert!(RaopTcpDecoder::try_with_limit(11).is_err());
    assert!(RaopTcpDecoder::try_with_limit(u16::MAX as usize + 1).is_err());

    for (input, expected) in [
        (&[0x25, 0, 0, 12][..], "marker"),
        (&[0x24, 1, 0, 12][..], "channel"),
        (&[0x24, 0, 0, 11][..], "header"),
        (&[0x24, 0, 0x04, 0x01][..], "limit"),
    ] {
        let error = RaopTcpDecoder::with_limit(1024).push(input).unwrap_err();
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }

    let mut invalid = rtp(12, 0, 0);
    invalid[0] = 0x40;
    assert!(frame_raop_audio(&invalid).is_err());
    let mut wire = vec![0x24, 0, 0, 12];
    wire.extend_from_slice(&invalid);
    let mut decoder = RaopTcpDecoder::new();
    // A complete malformed packet can be rejected during push or next_packet.
    let result = decoder.push(&wire).and_then(|()| decoder.next_packet());
    assert!(result.is_err());
    let mut control = rtp(12, 0, 0);
    control[1] = 0xd4;
    assert!(frame_raop_audio(&control).is_err());

    // UDP 0x56 recovery cannot enter the ordinary framed audio decoder.
    let original = rtp(60, 0x5345, 120_000);
    let mut recovered = vec![0x80, 0xd6, 0x53, 0x45];
    recovered.extend_from_slice(&original);
    let framed = recover_original_retransmission(&recovered)
        .and_then(frame_raop_audio)
        .unwrap();
    assert_eq!(&framed[..4], &[0x24, 0, 0, 60]);
    assert_eq!(&framed[4..], original);

    let mut direct_wrapper = vec![0x24, 0, 0, recovered.len() as u8];
    direct_wrapper.extend_from_slice(&recovered);
    let mut decoder = RaopTcpDecoder::new();
    let error = decoder.push(&direct_wrapper).unwrap_err();
    assert!(error.to_string().contains("RetransmitResponse"));
    let mut wrong_sequence = recovered.clone();
    wrong_sequence[3] ^= 1;
    assert!(recover_original_retransmission(&wrong_sequence).is_err());
    assert!(recover_original_retransmission(&recovered[..14]).is_err());
    recovered[1] = 0x60;
    assert!(recover_original_retransmission(&recovered).is_err());
}

#[test]
fn pulse_sync_uses_standard_length_and_28_byte_layout() {
    let sync = PulseRaopSync {
        first: true,
        extended_sequence: 0x0102_0304,
        next_rtp_timestamp: 0x1122_3344,
        ntp_time: NtpTimestamp {
            seconds: 0xaa00_0102,
            fraction: 0x0304_0506,
        },
        latency_seconds: 0x0708_090a,
        latency_fraction: 0x0b0c_0d0e,
    };
    assert_eq!(
        sync.encode(),
        [
            0x90, 0xd4, 0x00, 0x07, 0x01, 0x02, 0x03, 0x04, 0xaa, 0x00, 0x01, 0x02, 0x03, 0x04,
            0x05, 0x06, 0x11, 0x22, 0x33, 0x44, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        ]
    );
    assert_eq!(sync.encode().len(), 28);
    assert_eq!(
        PulseRaopSync {
            first: false,
            ..sync
        }
        .encode()[0],
        0x80
    );
}

fn response(cseq: Option<u32>, status: StatusCode, headers: &[(&str, &str)]) -> RtspResponse {
    let mut collection = Headers::new();
    if let Some(cseq) = cseq {
        collection.insert("CSeq", cseq.to_string());
    }
    for (name, value) in headers {
        collection.insert(*name, *value);
    }
    RtspResponse {
        version: "RTSP/1.0".to_string(),
        status,
        reason: if status.is_success() {
            "OK"
        } else {
            "Rejected"
        }
        .to_string(),
        headers: collection,
        body: Vec::new(),
    }
}

#[test]
fn tcp_and_udp_offers_remain_separate_from_real_sdp() {
    let mut session = RaopRtspSession::new("127.0.0.1", 5000);
    assert_eq!(
        session
            .setup_tcp_request(40_001, 40_002)
            .headers
            .get("Transport")
            .unwrap(),
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record"
    );
    assert_eq!(
        session
            .setup_request(40_001, 40_002)
            .headers
            .get("Transport")
            .unwrap(),
        "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=40001;timing_port=40002"
    );
    let setup = session.setup_tcp_request(40_001, 40_002);
    assert_eq!(setup.headers.cseq(), Some(3));
    let sdp = session.prepare_announce_for_client("127.0.0.1").unwrap();
    assert!(sdp.contains("m=audio 0 RTP/AVP 96"));
    assert!(!sdp.contains("m=audio 0 RTP/AVP/TCP"));

    session
        .process_response(
            Method::Setup,
            &response(
                Some(3),
                StatusCode::OK,
                &[
                    (
                        "Transport",
                        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=\"record\";SErver_Port=6100;\
                         CONTROL_port=6101;Timing_Port=6102",
                    ),
                    ("Session", "loopback-session;timeout=60"),
                ],
            ),
        )
        .unwrap();
    assert_eq!(session.session_id(), Some("loopback-session"));
    assert!(
        session.transport().is_none(),
        "TCP must not activate UDP audio"
    );
    assert_eq!(
        session.tcp_transport(),
        Some(&RaopTcpTransport {
            server_port: 6100,
            control_port: Some(6101),
            timing_port: Some(6102),
            interleaved: (0, 1),
        })
    );

    let _request = session.setup_tcp_request(40_001, 40_002);
    session
        .process_response(
            Method::Setup,
            &response(
                Some(4),
                StatusCode::OK,
                &[(
                    "Transport",
                    "RTP/AVP/TCP;unicast;mode=record;server_port=6100;control_port=6101;\
                     timing_port=6102",
                )],
            ),
        )
        .unwrap();
    assert_eq!(session.tcp_transport().unwrap().interleaved, (0, 1));
}

#[test]
fn invalid_tcp_transports_never_change_selection_or_state() {
    for transport in [
        None,
        Some("RTP/AVP/TCP;unicast;control_port=6001;timing_port=6002"),
        Some("RTP/AVP/TCP;unicast;server_port=0;control_port=6001;timing_port=6002"),
        Some("RTP/AVP/TCP;unicast;server_port=6000;control_port=6001;timing_port=70000"),
        Some(
            "RTP/AVP/TCP;unicast;server_port=6000;control_port=6001;timing_port=6002;\
             interleaved=1-2",
        ),
        Some(
            "RTP/AVP/TCP;unicast;server_port=6000;control_port=6001;timing_port=6002;\
             interleaved=1-1",
        ),
        Some("RTP/AVP/TCP;multicast;server_port=6000;control_port=6001;timing_port=6002"),
        Some("RTP/AVP/UDP;unicast;server_port=6000;control_port=6001;timing_port=6002"),
        Some("RTP/AVP/TCP;unicast;server_port=6000;control_port=6001;timing_port=6002;mode=play"),
    ] {
        let mut session = RaopRtspSession::new("127.0.0.1", 5000);
        let _request = session.setup_tcp_request(0, 0);
        let parsed = session.process_response(
            Method::Setup,
            &response(
                None,
                StatusCode::OK,
                transport.map(|value| ("Transport", value)).as_slice(),
            ),
        );
        assert!(parsed.is_err(), "{transport:?}");
        assert!(session.tcp_transport().is_none());
        assert_ne!(session.state(), RaopSessionState::SettingUp);
    }
}

#[test]
fn strict_cseq_rejects_bad_record_responses_without_recording() {
    let mut session = RaopRtspSession::new("127.0.0.1", 5000).with_strict_response_cseq(true);
    let request = session.record_request(0x5345, 120_000);
    assert_eq!(
        request.headers.get("RTP-Info").unwrap(),
        "seq=21317;rtptime=120000"
    );
    assert!(
        session
            .process_response(Method::Record, &response(None, StatusCode::OK, &[]))
            .unwrap_err()
            .contains("required CSeq")
    );
    assert!(
        session
            .process_response(Method::Record, &response(Some(99), StatusCode::OK, &[]))
            .unwrap_err()
            .contains("mismatch")
    );
    assert!(
        session
            .process_response(
                Method::Record,
                &response(Some(1), StatusCode::NOT_ACCEPTABLE, &[]),
            )
            .is_err()
    );
    assert_ne!(session.state(), RaopSessionState::Recording);
    session
        .process_response(Method::Record, &response(Some(1), StatusCode::OK, &[]))
        .unwrap();
    assert_eq!(session.state(), RaopSessionState::Recording);

    let mut legacy = RaopRtspSession::new("127.0.0.1", 5000);
    let _request = legacy.options_request();
    legacy
        .process_response(Method::Options, &response(None, StatusCode::OK, &[]))
        .unwrap();
}

async fn next_request(
    stream: &mut TcpStream,
    codec: &mut RtspServerCodec,
) -> std::io::Result<RtspRequest> {
    loop {
        if let Some(request) = codec.decode().map_err(std::io::Error::other)? {
            return Ok(request);
        }
        let mut chunk = [0u8; 1031];
        let size = stream.read(&mut chunk).await?;
        if size == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request stream ended",
            ));
        }
        codec.feed(&chunk[..size]);
    }
}

async fn acknowledge(
    stream: &mut TcpStream,
    request: &RtspRequest,
    status: StatusCode,
    transport: Option<&str>,
) -> std::io::Result<()> {
    let mut builder =
        ResponseBuilder::new(status).cseq(request.headers.cseq().expect("numeric request CSeq"));
    if transport.is_some() {
        builder = builder.session("loopback-session");
    }
    if let Some(transport) = transport {
        builder = builder.header("Transport", transport);
    }
    stream.write_all(&encode_response(&builder.build())).await
}

async fn read_media(stream: &mut TcpStream) -> std::io::Result<FramedRaopPacket> {
    let mut decoder = RaopTcpDecoder::with_limit(4096);
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await?;
        decoder.push(&byte).map_err(std::io::Error::other)?;
        if let Some(packet) = decoder.next_packet().map_err(std::io::Error::other)? {
            return Ok(packet);
        }
    }
}

fn sdp_attribute<'a>(sdp: &'a str, name: &str) -> &'a str {
    sdp.lines()
        .find_map(|line| {
            for separator in [':', '='] {
                if let Some(value) = line.trim().strip_prefix(&format!("a={name}{separator}")) {
                    return Some(value.trim());
                }
            }
            None
        })
        .unwrap_or_else(|| panic!("missing real SDP {name}"))
}

#[derive(Clone, Copy)]
struct TimingExpectation {
    peer: SocketAddr,
    sequence: u16,
}

struct Observation {
    control_peer: SocketAddr,
    audio_peer: SocketAddr,
    timing_before_record: bool,
    record_rtp_info: Option<String>,
    sync: Option<Vec<u8>>,
    first: Option<FramedRaopPacket>,
    retransmitted: Option<Vec<u8>>,
    key: Option<[u8; 16]>,
    iv: Option<[u8; 16]>,
}

impl std::fmt::Debug for Observation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // This error-path witness can contain real one-off keys and audio.
        // Diagnostics include no key material, SDP, IV or media payload bytes.
        formatter
            .debug_struct("Observation")
            .field("control_peer", &self.control_peer)
            .field("audio_peer", &self.audio_peer)
            .field("timing_before_record", &self.timing_before_record)
            .field("has_record_rtp_info", &self.record_rtp_info.is_some())
            .field("sync_bytes", &self.sync.as_ref().map(Vec::len))
            .field(
                "rtp_bytes",
                &self
                    .first
                    .as_ref()
                    .map(|packet| packet.complete_packet().len()),
            )
            .field(
                "retransmitted_bytes",
                &self.retransmitted.as_ref().map(Vec::len),
            )
            .field("has_key", &self.key.is_some())
            .field("has_iv", &self.iv.is_some())
            .finish()
    }
}

async fn mock_timing_exchange(
    socket: &UdpSocket,
    preceding: &mut Vec<TimingExpectation>,
) -> std::io::Result<()> {
    let mut input = [0u8; 64];
    let (size, from) = tokio::time::timeout(TIMEOUT, socket.recv_from(&mut input))
        .await
        .map_err(|_| std::io::Error::other("pre-RECORD UDP timing timed out"))??;
    assert_eq!(size, 32);
    assert_eq!(input[1] & 0x7f, 0x52);
    for expected in preceding.iter() {
        assert_ne!(input[2..4], expected.sequence.to_be_bytes());
        assert_eq!(from, expected.peer, "same UDP socket before/after RECORD");
    }
    preceding.push(TimingExpectation {
        peer: from,
        sequence: u16::from_be_bytes(input[2..4].try_into().unwrap()),
    });
    let now = NtpTimestamp::now();
    let reply = airplay2::protocol::rtp::raop_timing::RaopTimingResponse::respond_to(
        &input[..size],
        now,
        now,
    )
    .map_err(std::io::Error::other)?;

    // Even a well-formed 32-byte response from a different full sender is
    // unrelated to this outstanding request and must not advance RECORD.
    let other_sender = UdpSocket::bind("127.0.0.1:0").await?;
    other_sender.send_to(&reply, from).await?;
    // Correct full sender, wrong outstanding sequence: valid but unrelated.
    let mut wrong_sequence = reply.clone();
    wrong_sequence[3] ^= 1;
    socket.send_to(&wrong_sequence, from).await?;
    // Correct sender and sequence, wrong echoed request reference. TimingSync
    // never advances on this unpaired response.
    let mut wrong_reference = reply.clone();
    wrong_reference[8..16].copy_from_slice(&[0x81; 8]);
    socket.send_to(&wrong_reference, from).await?;
    socket.send_to(&reply, from).await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    Ok(())
}

#[test]
fn observation_debug_and_error_output_redacts_keys_iv_and_payloads() {
    let key = *b"KEY_MATERIAL_001";
    let iv = *b"IV_MATERIAL_0001";
    let mut packet = rtp(28, 0x1234, 99);
    packet[12..].copy_from_slice(b"UNIQUE_ALAC_DATA");
    let framed = frame_raop_audio(&packet).unwrap();
    let mut decoder = RaopTcpDecoder::new();
    decoder.push(&framed).unwrap();
    let first = decoder.next_packet().unwrap().unwrap();
    for debug in [format!("{decoder:?}"), format!("{first:?}")] {
        assert!(!debug.contains("UNIQUE_ALAC_DATA"));
    }
    let observation = Observation {
        control_peer: "127.0.0.1:5000".parse().unwrap(),
        audio_peer: "127.0.0.1:6000".parse().unwrap(),
        timing_before_record: true,
        record_rtp_info: Some("seq=4660;rtptime=99".to_string()),
        sync: Some(b"DO_NOT_PRINT_SYNC".to_vec()),
        first: Some(first),
        retransmitted: Some(packet),
        key: Some(key),
        iv: Some(iv),
    };
    let debug = format!("{observation:?}");
    let error = format!("probe failed: observation={observation:?}");
    for sentinel in [
        "KEY_MATERIAL_001",
        "IV_MATERIAL_0001",
        "UNIQUE_ALAC_DATA",
        "DO_NOT_PRINT_SYNC",
    ] {
        assert!(!debug.contains(sentinel));
        assert!(!error.contains(sentinel));
    }
    assert!(debug.contains("has_key: true"));
    assert!(debug.contains("has_iv: true"));
    assert!(debug.contains("rtp_bytes: Some(28)"));
}

#[test]
fn diagnostic_redaction_denies_bytes_even_when_key_and_payload_are_absent() {
    for has_keys in [false, true] {
        for has_payload in [false, true] {
            let packet = rtp(28, 0x1234, 99);
            let framed = frame_raop_audio(&packet).unwrap();
            let mut decoder = RaopTcpDecoder::new();
            decoder.push(&framed).unwrap();
            let first = decoder.next_packet().unwrap();
            let observation = Observation {
                control_peer: "127.0.0.1:5000".parse().unwrap(),
                audio_peer: "127.0.0.1:6000".parse().unwrap(),
                timing_before_record: true,
                record_rtp_info: None,
                sync: has_payload.then(|| b"DO_NOT_PRINT_SYNC".to_vec()),
                first: has_payload.then(|| first.clone().unwrap()),
                retransmitted: has_payload.then_some(packet),
                key: has_keys.then_some(*b"KEY_MATERIAL_001"),
                iv: has_keys.then_some(*b"IV_MATERIAL_0001"),
            };
            // Formatting alone is always safe; denormalized or absent optional
            // fields must not select a different diagnostic representation.
            let outputs = [
                format!("{observation:?}"),
                format!("{observation:#?}"),
                format!("probe failed: observation={observation:?}"),
                format!("decoder={decoder:?}; packet={first:?}"),
            ];
            for output in outputs {
                assert!(!output.contains("KEY_MATERIAL_001"));
                assert!(!output.contains("IV_MATERIAL_0001"));
                assert!(!output.contains("DO_NOT_PRINT_SYNC"));
                assert!(!output.contains("[128, 224,"));
                assert!(output.contains("Observation") || output.contains("decoder="));
            }
        }
    }
}

async fn run_mock(
    private_key: RaopRsaPrivateKey,
    control_listener: TcpListener,
    audio_listener: TcpListener,
    audio_address: SocketAddr,
    reject_record: bool,
) -> std::io::Result<Observation> {
    let control_clock = UdpSocket::bind("127.0.0.1:0").await?;
    let timing_clock = UdpSocket::bind("127.0.0.1:0").await?;
    let (mut control, control_peer) = control_listener.accept().await?;
    let mut codec = RtspServerCodec::new();

    let options = next_request(&mut control, &mut codec)
        .await
        .map_err(|error| {
            std::io::Error::new(error.kind(), format!("mock awaiting OPTIONS: {error}"))
        })?;
    assert_eq!(options.method, Method::Options);
    assert!(options.headers.get("Apple-Challenge").is_some());
    acknowledge(&mut control, &options, StatusCode::OK, None).await?;

    let announce = next_request(&mut control, &mut codec)
        .await
        .map_err(|error| {
            std::io::Error::new(error.kind(), format!("mock awaiting ANNOUNCE: {error}"))
        })?;
    let sdp = std::str::from_utf8(&announce.body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    assert!(sdp.contains("m=audio 0 RTP/AVP 96"));
    let (key, iv) = parse_session_keys(
        sdp_attribute(sdp, "rsaaeskey"),
        sdp_attribute(sdp, "aesiv"),
        &private_key,
    )
    .expect("real SDP must wrap the generated AES key with RSA-OAEP");
    acknowledge(&mut control, &announce, StatusCode::OK, None).await?;

    let setup = next_request(&mut control, &mut codec)
        .await
        .map_err(|error| {
            std::io::Error::new(error.kind(), format!("mock awaiting SETUP: {error}"))
        })?;
    assert_eq!(
        setup.headers.get("Transport").unwrap(),
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record"
    );
    let transport = format!(
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;server_port={};control_port={};\
         timing_port={}",
        audio_address.port(),
        control_clock.local_addr()?.port(),
        timing_clock.local_addr()?.port(),
    );
    acknowledge(&mut control, &setup, StatusCode::OK, Some(&transport)).await?;
    let (mut audio, audio_peer) = tokio::time::timeout(TIMEOUT, audio_listener.accept())
        .await
        .map_err(|_| std::io::Error::other("audio connect after SETUP timed out"))??;

    let mut timing_exchanges = Vec::new();
    mock_timing_exchange(&timing_clock, &mut timing_exchanges).await?;

    // Accepting the incoming audio connection and completing UDP timing happen
    // before RECORD. Without a real 2xx/transport acknowledgment no media follows.
    let record = next_request(&mut control, &mut codec)
        .await
        .map_err(|error| {
            std::io::Error::new(error.kind(), format!("mock awaiting RECORD: {error}"))
        })?;
    assert_eq!(record.method, Method::Record);
    let record_status = if reject_record {
        StatusCode::NOT_ACCEPTABLE
    } else {
        StatusCode::OK
    };
    let record_rtp_info = record.headers.get("RTP-Info").map(ToString::to_string);
    acknowledge(&mut control, &record, record_status, None).await?;
    if reject_record {
        let mut byte = [0u8; 1];
        let count = tokio::time::timeout(TIMEOUT, audio.read(&mut byte))
            .await
            .map_err(|_| std::io::Error::other("rejected RECORD still holds open I/O"))??;
        assert_eq!(count, 0, "no audio can be written after rejected RECORD");
        return Ok(Observation {
            control_peer,
            audio_peer,
            timing_before_record: true,
            record_rtp_info,
            sync: None,
            first: None,
            retransmitted: None,
            key: None,
            iv: None,
        });
    }

    let (sequence, timestamp) = if let Some(rtp_info) = &record_rtp_info {
        let mut values = rtp_info.split(';');
        let sequence = values
            .next()
            .and_then(|s| s.strip_prefix("seq="))
            .expect("RECORD actual sequence")
            .parse::<u16>()
            .unwrap();
        let timestamp = values
            .next()
            .and_then(|s| s.strip_prefix("rtptime="))
            .expect("RECORD actual timestamp")
            .parse::<u32>()
            .unwrap();
        (sequence, timestamp)
    } else {
        panic!("RECORD must contain RTP-Info")
    };

    mock_timing_exchange(&timing_clock, &mut timing_exchanges).await?;

    let mut retransmit = vec![0x80, 0xd5, 0, 1];
    retransmit.extend_from_slice(&sequence.to_be_bytes());
    retransmit.extend_from_slice(&1u16.to_be_bytes());
    let media = async {
        let first = read_media(&mut audio).await?;
        let retransmitted = tokio::time::timeout(TIMEOUT, read_media(&mut audio))
            .await
            .map_err(|_| std::io::Error::other("UDP-triggered TCP retransmit timed out"))??;
        Ok::<_, std::io::Error>((first, retransmitted))
    };
    let controls = async {
        let mut sync_input = [0u8; 64];
        let (sync_count, control_clock_peer) =
            tokio::time::timeout(TIMEOUT, control_clock.recv_from(&mut sync_input))
                .await
                .map_err(|_| std::io::Error::other("UDP sync timed out"))??;
        assert_eq!(sync_count, 28);
        control_clock
            .send_to(&retransmit, control_clock_peer)
            .await?;
        // Media/socket ownership is independent: this request is serviced on
        // the original connection while the separate audio reader is pending.
        let teardown = next_request(&mut control, &mut codec)
            .await
            .map_err(|error| {
                std::io::Error::new(error.kind(), format!("mock awaiting TEARDOWN: {error}"))
            })?;
        assert_eq!(teardown.method, Method::Teardown);
        acknowledge(&mut control, &teardown, StatusCode::OK, None).await?;
        Ok::<_, std::io::Error>(sync_input[..sync_count].to_vec())
    };
    let ((first, retransmitted), sync) = tokio::try_join!(media, controls)?;
    assert_eq!(first.header().sequence, sequence);
    assert_eq!(first.header().timestamp, timestamp);
    Ok(Observation {
        control_peer,
        audio_peer,
        timing_before_record: true,
        record_rtp_info,
        sync: Some(sync),
        first: Some(first),
        retransmitted: Some(retransmitted.complete_packet().to_vec()),
        key: Some(key),
        iv: Some(iv),
    })
}

async fn spawn_mock(
    reject_record: bool,
) -> std::io::Result<(
    SocketAddr,
    rsa::RsaPublicKey,
    tokio::task::JoinHandle<std::io::Result<Observation>>,
)> {
    let private_key = RaopRsaPrivateKey::generate()
        .map_err(|error| std::io::Error::other(format!("inert key generation: {error}")))?;
    let public_key = private_key.public_key();
    let control_listener = TcpListener::bind("127.0.0.1:0").await?;
    let control_address = control_listener.local_addr()?;
    let audio_listener = TcpListener::bind("127.0.0.1:0").await?;
    let audio_address = audio_listener.local_addr()?;
    let task = tokio::spawn(async move {
        run_mock(
            private_key,
            control_listener,
            audio_listener,
            audio_address,
            reject_record,
        )
        .await
    });
    Ok((control_address, public_key, task))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn separate_tcp_media_udp_timing_and_real_key_path_work_on_loopback() {
    let (address, public_key, mock) = spawn_mock(false).await.unwrap();
    let (result, observation) = tokio::join!(
        tcp_probe::probe_with_retransmission_handshake(address, Some(public_key), true),
        mock,
    );
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            eprintln!("probe error: {error}");
            let observation = observation
                .expect("mock task")
                .unwrap_or_else(|mock_error| panic!("mock failed: {mock_error}"));
            panic!("probe failed: {error}; observation={observation:?}");
        }
    };
    let observation = observation
        .expect("mock task")
        .unwrap_or_else(|error| panic!("mock failed: {error}"));
    assert!(!report.qualified_surrogate);
    assert_ne!(report.control_peer, report.media_peer);
    assert_ne!(report.control_local, report.media_local);
    assert_ne!(observation.control_peer, observation.audio_peer);
    assert_eq!(report.control_peer, address);
    assert_eq!(report.media_peer.port(), report.transport.server_port);
    assert_eq!(report.media_local, observation.audio_peer);
    assert_eq!(report.control_local, observation.control_peer);
    assert!(observation.timing_before_record);
    assert_eq!(report.timing_round_trips, 2);
    assert_eq!(report.first_sequence, 0x5345);
    assert_eq!(report.first_timestamp, 120_000);
    assert_eq!(
        observation.record_rtp_info.as_deref(),
        Some("seq=21317;rtptime=120000")
    );
    let sync = observation.sync.unwrap();
    assert_eq!(sync.len(), 28);
    assert_eq!(report.sync_len, 28);
    assert_eq!(&sync[..4], &[0x90, 0xd4, 0, 7]);
    let first = observation.first.unwrap();
    let raw = first.complete_packet();
    let decoded = RaopAudioPacket::decode(raw).unwrap();
    assert_eq!(decoded.sequence, report.first_sequence);
    assert_eq!(decoded.timestamp, report.first_timestamp);
    assert_eq!(first.framed_len(), report.first_rtp_len);
    assert_eq!(
        report.first_audio_prefix,
        [
            0x24,
            0,
            (report.first_rtp_len >> 8) as u8,
            report.first_rtp_len as u8,
        ]
    );
    assert_eq!(observation.retransmitted.unwrap(), raw);
    assert_eq!(report.control_requests, 1);
    assert_eq!(report.retransmissions, 1);

    // Decrypt in memory with the key unwrapped from actual SDP. Do not emit or
    // retain key material, packet bodies, or setup credentials in evidence.
    let mut plaintext = decoded.payload;
    airplay2::protocol::raop::encryption::cbc_decrypt_payload(
        &observation.key.unwrap(),
        &observation.iv.unwrap(),
        &mut plaintext,
    );
    assert_eq!(plaintext, tcp_probe::alac_silence().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_record_cannot_start_media_even_with_a_second_socket() {
    let (address, public_key, mock) = spawn_mock(true).await.unwrap();
    let (result, observation) = tokio::join!(tcp_probe::probe(address, Some(public_key)), mock,);
    let error = result.expect_err("rejected RECORD must fail");
    assert!(error.to_string().contains("RECORD was not acknowledged"));
    let observation = observation
        .expect("mock task")
        .unwrap_or_else(|error| panic!("mock failed: {error}"));
    assert!(observation.timing_before_record);
    assert!(observation.first.is_none());
    assert!(observation.retransmitted.is_none());
}

#[test]
fn receiver_clock_queries_require_exact_peer_structure_and_source() {
    use std::net::{IpAddr, Ipv4Addr};

    let server_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let from = "127.0.0.1:39127".parse().unwrap();
    let mut query = vec![0u8; 32];
    query[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
    assert!(tcp_probe::receiver_timing_query(&query, from, server_ip));
    assert!(!tcp_probe::receiver_timing_query(
        &query,
        "127.0.0.2:39127".parse().unwrap(),
        server_ip,
    ));
    assert!(!tcp_probe::receiver_timing_query(
        &query,
        "[::1]:39127".parse().unwrap(),
        server_ip,
    ));
    for invalid in [
        &query[..31],
        &[0x80, 0xd3, 0, 7][..],
        &[0x90, 0xd2, 0, 7][..],
        &[0x80, 0xd2, 0, 6][..],
    ] {
        assert!(!tcp_probe::receiver_timing_query(invalid, from, server_ip));
    }
}

struct NullPortObservation {
    control_peer: SocketAddr,
    audio_peer: SocketAddr,
    no_media_before_record: bool,
    teardown_acked: bool,
    timing_replies_validated: u64,
    timing_source: Option<SocketAddr>,
    first: Option<FramedRaopPacket>,
    key: Option<[u8; 16]>,
    iv: Option<[u8; 16]>,
    /// Returned only for an explicit post-cleanup socket-closure assertion.
    closed_clock_fixture: Option<(UdpSocket, SocketAddr)>,
}

impl std::fmt::Debug for NullPortObservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NullPortObservation")
            .field("control_peer", &self.control_peer)
            .field("audio_peer", &self.audio_peer)
            .field("no_media_before_record", &self.no_media_before_record)
            .field("teardown_acked", &self.teardown_acked)
            .field("timing_replies_validated", &self.timing_replies_validated)
            .field("timing_source", &self.timing_source)
            .field(
                "first_rtp_len",
                &self.first.as_ref().map(FramedRaopPacket::framed_len),
            )
            .field("has_key", &self.key.is_some())
            .field("has_iv", &self.iv.is_some())
            .field(
                "has_closed_clock_fixture",
                &self.closed_clock_fixture.is_some(),
            )
            .finish()
    }
}

/// Validate a mock query -> actual-datagram-source reply relation without
/// declaring a timing port or claiming a client-originated NTP exchange.
async fn mock_source_timing_query(
    source: &UdpSocket,
    destination: SocketAddr,
    extended_sequence: u32,
    origin: NtpTimestamp,
) -> std::io::Result<()> {
    let mut query = [0u8; 32];
    query[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
    query[4..8].copy_from_slice(&extended_sequence.to_be_bytes());
    query[8..16].copy_from_slice(&origin.encode());
    // A valid mock request supplies its origin in both origin and transmit;
    // the legacy reply specifically uses the transmitted reference at 24..32.
    query[24..32].copy_from_slice(&origin.encode());
    source.send_to(&query, destination).await?;
    let mut response = [0u8; 64];
    let (count, reply_source) = tokio::time::timeout(TIMEOUT, source.recv_from(&mut response))
        .await
        .map_err(|_| std::io::Error::other("mock source timing reply timed out"))??;
    assert_eq!(
        reply_source, destination,
        "reply uses actual UDP source address"
    );
    assert_eq!(count, query.len());
    // The pinned Pulse server rebuilds the unused extended field as zero.
    // It is not treated as an opaque sequence nonce. Preserve and verify the
    // exact 0xd3/length-7 role and the actual request's transmit reference.
    assert_eq!(&response[..8], &[0x80, 0xd3, 0, 7, 0, 0, 0, 0]);
    assert_eq!(&response[2..4], &query[2..4]);
    assert_eq!(&response[8..16], &query[24..32]);
    assert!(
        response[16..32].iter().any(|byte| *byte != 0),
        "reply has actual receive/transmit times, not an echo-only clock success"
    );
    Ok(())
}

async fn run_null_port_mock(
    private_key: RaopRsaPrivateKey,
    control_listener: TcpListener,
    audio_listener: TcpListener,
    audio_address: SocketAddr,
    reject_record: bool,
    send_queries: bool,
    timing_ready: Option<tokio::sync::oneshot::Receiver<SocketAddr>>,
) -> std::io::Result<NullPortObservation> {
    let (mut control, control_peer) = control_listener.accept().await?;
    let mut codec = RtspServerCodec::new();
    let options = next_request(&mut control, &mut codec).await?;
    assert_eq!(options.method, Method::Options);
    acknowledge(&mut control, &options, StatusCode::OK, None).await?;

    let announce = next_request(&mut control, &mut codec).await?;
    let sdp = std::str::from_utf8(&announce.body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    assert!(sdp.contains("m=audio 0 RTP/AVP 96"));
    let (key, iv) = parse_session_keys(
        sdp_attribute(sdp, "rsaaeskey"),
        sdp_attribute(sdp, "aesiv"),
        &private_key,
    )
    .expect("real SDP keys for the null-port route");
    acknowledge(&mut control, &announce, StatusCode::OK, None).await?;

    let setup = next_request(&mut control, &mut codec).await?;
    assert_eq!(
        setup.headers.get("Transport").unwrap(),
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record"
    );
    // No control_port/timing_port is returned. There is no inferred 6001/6002
    // and no reuse of server_port as a guessed UDP destination.
    let transport = format!(
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;server_port={}",
        audio_address.port()
    );
    acknowledge(&mut control, &setup, StatusCode::OK, Some(&transport)).await?;
    let (mut audio, audio_peer) = tokio::time::timeout(TIMEOUT, audio_listener.accept())
        .await
        .map_err(|_| std::io::Error::other("null-port audio connect timed out"))??;

    // A test attaches the actual bound UDP endpoint explicitly. This side channel
    // is not negotiation and does not nominate a peer for outbound clock traffic.
    let (clock_source, timing_endpoint) = if let Some(receiver) = timing_ready {
        let endpoint = tokio::time::timeout(TIMEOUT, receiver)
            .await
            .map_err(|_| std::io::Error::other("mock clock endpoint notification timed out"))?
            .map_err(std::io::Error::other)?;
        (Some(UdpSocket::bind("127.0.0.1:0").await?), Some(endpoint))
    } else {
        (None, None)
    };
    let mut validated_timing_replies = 0u64;
    let mut timing_source = None;

    if send_queries {
        let source = clock_source.as_ref().expect("query fixture");
        let endpoint = timing_endpoint.expect("explicitly attached mock endpoint");
        timing_source = Some(source.local_addr()?);
        let invalid = [
            vec![0u8; 31],
            [&[0x80, 0xd3, 0, 7][..], &[0u8; 28]].concat(),
            [&[0x90, 0xd2, 0, 7][..], &[0u8; 28]].concat(),
            [&[0x80, 0xd2, 0, 6][..], &[0u8; 28]].concat(),
        ];
        for datagram in invalid {
            source.send_to(&datagram, endpoint).await?;
            let mut response = [0u8; 64];
            assert!(
                tokio::time::timeout(Duration::from_millis(25), source.recv_from(&mut response))
                    .await
                    .is_err(),
                "malformed/unrelated input must not count as a clock response"
            );
        }
        // This occurs before RECORD but is never its prerequisite.
        mock_source_timing_query(
            source,
            endpoint,
            0x1234_5678,
            NtpTimestamp {
                seconds: 0x0102_0304,
                fraction: 0x0506_0708,
            },
        )
        .await?;
        validated_timing_replies += 1;
    }

    let record = next_request(&mut control, &mut codec).await?;
    assert_eq!(record.method, Method::Record);
    assert_eq!(
        record.headers.get("RTP-Info"),
        Some("seq=21317;rtptime=120000")
    );
    assert!(
        record
            .headers
            .get("Session")
            .is_some_and(|session| session.starts_with("loopback-session")),
        "original RTSP session is retained"
    );
    let mut byte = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), audio.read(&mut byte))
            .await
            .is_err(),
        "the separate TCP socket is silent before the RECORD acknowledgement"
    );
    let no_media_before_record = true;
    let status = if reject_record {
        StatusCode::NOT_ACCEPTABLE
    } else {
        StatusCode::OK
    };
    acknowledge(&mut control, &record, status, None).await?;
    let mut first = None;
    let mut teardown_acked = false;
    if reject_record {
        assert_eq!(
            tokio::time::timeout(TIMEOUT, audio.read(&mut byte))
                .await
                .map_err(|_| std::io::Error::other("rejected null-port RECORD did not close"))??,
            0,
            "no audio may follow rejected RECORD"
        );
    } else {
        if send_queries {
            let source = clock_source.as_ref().expect("query fixture");
            let endpoint = timing_endpoint.expect("explicitly attached mock endpoint");
            // A distinct sequence and origin must retain full matching after RECORD.
            mock_source_timing_query(
                source,
                endpoint,
                0x9abc_def0,
                NtpTimestamp {
                    seconds: 0x1122_3344,
                    fraction: 0x5566_7788,
                },
            )
            .await?;
            validated_timing_replies += 1;
        }
        first = Some(read_media(&mut audio).await?);
        let teardown = next_request(&mut control, &mut codec).await?;
        assert_eq!(teardown.method, Method::Teardown);
        assert!(
            teardown
                .headers
                .get("Session")
                .is_some_and(|session| session.starts_with("loopback-session")),
            "TEARDOWN uses the original RTSP control connection"
        );
        acknowledge(&mut control, &teardown, StatusCode::OK, None).await?;
        teardown_acked = true;
    }

    Ok(NullPortObservation {
        control_peer,
        audio_peer,
        no_media_before_record,
        teardown_acked,
        timing_replies_validated: validated_timing_replies,
        timing_source,
        first,
        key: Some(key),
        iv: Some(iv),
        closed_clock_fixture: timing_endpoint.map(|endpoint| {
            (
                clock_source.expect("explicit mock clock source retained"),
                endpoint,
            )
        }),
    })
}

async fn spawn_null_port_mock(
    reject_record: bool,
    send_queries: bool,
) -> std::io::Result<(
    SocketAddr,
    rsa::RsaPublicKey,
    tokio::sync::oneshot::Sender<SocketAddr>,
    tokio::task::JoinHandle<std::io::Result<NullPortObservation>>,
)> {
    let private_key = RaopRsaPrivateKey::generate()
        .map_err(|error| std::io::Error::other(format!("inert key generation: {error}")))?;
    let public_key = private_key.public_key();
    let control_listener = TcpListener::bind("127.0.0.1:0").await?;
    let control_address = control_listener.local_addr()?;
    let audio_listener = TcpListener::bind("127.0.0.1:0").await?;
    let audio_address = audio_listener.local_addr()?;
    let (timing_ready, receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        run_null_port_mock(
            private_key,
            control_listener,
            audio_listener,
            audio_address,
            reject_record,
            send_queries,
            Some(receiver),
        )
        .await
    });
    Ok((control_address, public_key, timing_ready, task))
}

async fn assert_udp_clock_closed(observation: &mut NullPortObservation) {
    let (source, endpoint) = observation
        .closed_clock_fixture
        .take()
        .expect("clock fixture");
    let mut query = [0u8; 32];
    query[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
    source.send_to(&query, endpoint).await.unwrap();
    let mut response = [0u8; 64];
    // Windows reports a closed peer as an immediate connection-reset error
    // rather than silence, so only a received datagram counts as survival.
    assert!(
        !matches!(
            tokio::time::timeout(Duration::from_millis(100), source.recv_from(&mut response)).await,
            Ok(Ok(_))
        ),
        "owned diagnostic UDP listener must not survive cleanup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_ports_use_separate_tcp_and_only_observed_receiver_clock_replies() {
    let (address, public_key, timing_ready, mock) =
        spawn_null_port_mock(false, true).await.unwrap();
    let (result, observation) = tokio::join!(
        tcp_probe::probe_with_mock_clock_endpoint(address, Some(public_key), timing_ready),
        mock,
    );
    let observation = observation.expect("mock task").unwrap_or_else(|error| {
        panic!(
            "null-port mock failed: {error}; probe result: {:?}",
            result.as_ref().map(|report| &report.transport)
        );
    });
    let report = result.expect("null-port TCP must not require undeclared UDP ports");
    assert_eq!(report.transport.control_port, None);
    assert_eq!(report.transport.timing_port, None);
    assert_ne!(report.control_peer, report.media_peer);
    assert_ne!(report.control_local, report.media_local);
    assert_eq!(report.control_peer, address);
    assert_eq!(report.media_peer.port(), report.transport.server_port);
    assert_eq!(observation.control_peer, report.control_local);
    assert_eq!(observation.audio_peer, report.media_local);
    assert!(observation.no_media_before_record);
    assert!(observation.teardown_acked);
    assert_eq!(report.first_sequence, 0x5345);
    assert_eq!(report.first_timestamp, 120_000);
    assert_eq!(
        report.timing_round_trips, 0,
        "no invented outgoing timing request"
    );
    assert_eq!(report.sync_packets_sent, 0);
    assert_eq!(report.sync_len, 0, "no inferred UDP sync endpoint");
    assert_eq!(report.control_requests, 0);
    assert_eq!(report.retransmissions, 0);
    assert_eq!(report.receiver_timing_queries, 2);
    assert_eq!(report.receiver_timing_replies, 2);
    assert_eq!(report.receiver_timing_peer, observation.timing_source);
    assert_eq!(report.receiver_timing_observation_expired, Some(false));
    assert_eq!(
        report.udp_timing_datagrams, 6,
        "four ignored packets and two real queries"
    );
    assert_eq!(observation.timing_replies_validated, 2);
    assert!(report.udp_tasks_stopped);
    assert!(!report.qualified_surrogate);

    let first = observation.first.clone().expect("one encrypted RTP packet");
    let mut plaintext = RaopAudioPacket::decode(first.complete_packet())
        .unwrap()
        .payload;
    airplay2::protocol::raop::encryption::cbc_decrypt_payload(
        &observation.key.unwrap(),
        &observation.iv.unwrap(),
        &mut plaintext,
    );
    assert_eq!(plaintext, tcp_probe::alac_silence().unwrap());
    let mut observation = observation;
    assert_udp_clock_closed(&mut observation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_ports_without_clock_queries_report_only_bounded_absence() {
    let (address, public_key, timing_ready, mock) =
        spawn_null_port_mock(false, false).await.unwrap();
    let (result, observation) = tokio::join!(
        tcp_probe::probe_with_mock_clock_endpoint(address, Some(public_key), timing_ready),
        mock,
    );
    let mut observation = observation
        .expect("mock task")
        .unwrap_or_else(|error| panic!("silent null-port mock failed: {error}"));
    let report = result.expect("no required UDP clock gate on normal TCP");
    assert_eq!(report.transport.control_port, None);
    assert_eq!(report.transport.timing_port, None);
    assert!(observation.no_media_before_record);
    assert!(observation.teardown_acked);
    assert_eq!(report.timing_round_trips, 0);
    assert_eq!(report.sync_packets_sent, 0);
    assert_eq!(report.udp_timing_datagrams, 0);
    assert_eq!(report.receiver_timing_queries, 0);
    assert_eq!(report.receiver_timing_replies, 0);
    assert_eq!(report.receiver_timing_peer, None);
    assert_eq!(report.receiver_timing_observation_expired, Some(true));
    assert_eq!(report.control_requests, 0);
    assert_eq!(report.retransmissions, 0);
    assert!(report.udp_tasks_stopped);
    assert!(!report.qualified_surrogate);
    assert!(
        observation.first.is_some(),
        "absence did not fabricate an audio/clock failure"
    );
    assert_udp_clock_closed(&mut observation).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_ports_still_reject_media_before_record_acknowledgement() {
    let (address, public_key, timing_ready, mock) =
        spawn_null_port_mock(true, false).await.unwrap();
    let (result, observation) = tokio::join!(
        tcp_probe::probe_with_mock_clock_endpoint(address, Some(public_key), timing_ready),
        mock,
    );
    let error = result.expect_err("rejected RECORD remains fatal without UDP ports");
    assert!(error.to_string().contains("RECORD was not acknowledged"));
    let mut observation = observation
        .expect("mock task")
        .unwrap_or_else(|error| panic!("rejected null-port mock failed: {error}"));
    assert!(observation.no_media_before_record);
    assert!(!observation.teardown_acked);
    assert!(observation.first.is_none());
    assert_eq!(observation.timing_replies_validated, 0);
    assert_udp_clock_closed(&mut observation).await;
}

#[test]
fn bounded_tone_arguments_and_whole_block_limits() {
    assert_eq!(tcp_probe::parse_tone_seconds_arg(None), Ok(None));
    for seconds in 1..=5u8 {
        assert_eq!(
            tcp_probe::parse_tone_seconds_arg(Some(&format!("--tone-seconds={seconds}"))),
            Ok(Some(seconds))
        );
        let count = usize::from(seconds) * 44_100 / 352;
        let mut source = tcp_probe::ToneSource::new(seconds).unwrap();
        assert_eq!(source.packet_count(), count);
        for index in 0..count {
            let payload = source.next_frame().unwrap().unwrap();
            assert!(!payload.is_empty());
            let pcm = tcp_probe::stereo_tone_pcm(index).unwrap();
            assert_eq!(pcm.len(), 352 * 4);
        }
        assert!(source.next_frame().unwrap().is_none());
        assert!(source.next_frame().unwrap().is_none());
    }
    for invalid in [0, 6, u8::MAX] {
        assert!(tcp_probe::ToneSource::new(invalid).is_err());
        assert!(
            tcp_probe::parse_tone_seconds_arg(Some(&format!("--tone-seconds={invalid}"))).is_err()
        );
    }
    for invalid in [
        "--tone-seconds=-1",
        "--tone-seconds=1.5",
        "--tone-seconds=1 --tone-seconds=5",
        "--audio-seconds=3",
        "",
    ] {
        assert!(tcp_probe::parse_tone_seconds_arg(Some(invalid)).is_err());
    }
    assert_eq!(tcp_probe::stereo_tone_pcm(0).unwrap()[..4], [0, 0, 0, 0]);
}

#[test]
fn decoded_stereo_tone_reuses_existing_200ms_analyzer() {
    let mut source = tcp_probe::ToneSource::new(1).unwrap();
    let mut decoder = airplay2::receiver::ap2::Ap2AudioDecoder::new(2, 44_100, 16, 352, None);
    let mut decoded_pcm = Vec::new();
    for index in 0..source.packet_count() {
        let pcm = tcp_probe::stereo_tone_pcm(index).unwrap();
        let expected: Vec<i16> = pcm
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes(sample.try_into().unwrap()))
            .collect();
        let encoded = source.next_frame().unwrap().unwrap();
        assert_eq!(
            encoded,
            airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&pcm).unwrap()
        );
        let decoded = decoder.decode(&encoded).unwrap();
        assert_eq!(decoded, expected, "lossless ALAC block {index}");
        decoded_pcm.extend(decoded.iter().flat_map(|sample| sample.to_le_bytes()));
    }
    assert!(source.next_frame().unwrap().is_none());

    let scratch = tempfile::TempDir::new().expect("private generated-audio scratch");
    let samples = decoded_pcm.len() / 4;
    let windows = samples / 8_820;
    assert_eq!(windows, 4, "only whole 200 ms windows may be analyzed");
    let expected_frames = windows * 8_820;
    let analyzer = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/verify_raop_audio.py");
    let raw = scratch.path().join("generated-tone.raw");
    std::fs::write(&raw, &decoded_pcm[..expected_frames * 4]).unwrap();
    let result = std::process::Command::new("python3")
        .arg(analyzer)
        .arg(&raw)
        .arg("--expected-frames")
        .arg(expected_frames.to_string())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "actual generated/decoded audio failed existing analyzer"
    );
    for (name, bad) in [
        ("silent.raw", vec![0u8; expected_frames * 4]),
        (
            "truncated.raw",
            decoded_pcm[..expected_frames * 4 - 4].to_vec(),
        ),
    ] {
        let raw = scratch.path().join(name);
        std::fs::write(&raw, bad).unwrap();
        let result = std::process::Command::new("python3")
            .arg(analyzer)
            .arg(&raw)
            .arg("--expected-frames")
            .arg(expected_frames.to_string())
            .output()
            .unwrap();
        assert!(!result.status.success(), "{name} must not be promoted");
    }
}

#[test]
fn physical_capture_plan_is_bounded_private_fixed_target_and_inert() {
    let scratch = tempfile::TempDir::new().expect("private measurement scratch");
    let raw = scratch.path().join("line-in.raw");
    let plan = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tools/capture_raop_tcp_tone.py"
        ))
        .args([
            "--plan",
            "--seconds=3",
            "--address=127.0.0.1:5000",
            "--output",
        ])
        .arg(&raw)
        .output()
        .unwrap();
    assert!(plan.status.success());
    let argv: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert!(!raw.exists(), "--plan never starts capture or a source");
    let capture = argv["capture_command"].as_array().unwrap();
    for necessary in ["pw-record", "--target", "57", "--sample-count", "220500"] {
        assert!(capture.contains(&serde_json::Value::String(necessary.to_owned())));
    }
    let probe = argv["probe_command"].as_array().unwrap();
    for necessary in [
        "timeout",
        "--signal=TERM",
        "--kill-after=3s",
        "30s",
        "--tone-seconds=3",
    ] {
        assert!(probe.contains(&serde_json::Value::String(necessary.to_owned())));
    }
    assert_eq!(argv["capture_bytes"], (3 + 2) * 44_100 * 4);
    assert_eq!(argv["capture_is_playback_verification"], false);
    assert_eq!(argv["qualified_surrogate"], false);
    // No grant is accepted implicitly: the executable-test fixture is never
    // launched, even if it already exists and the address is a loopback port.
    let denied = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tools/capture_raop_tcp_tone.py"
        ))
        .args(["--seconds=1", "--address=127.0.0.1:9", "--output"])
        .arg(&raw)
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(!raw.exists(), "missing grant cannot start a subprocess");
    let denied_text = String::from_utf8_lossy(&denied.stderr);
    assert!(denied_text.contains("--hardware-grant tcp-stereo-tone"));
    for seconds in ["0", "4", "-1", "1.5"] {
        let rejected = std::process::Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tools/capture_raop_tcp_tone.py"
            ))
            .args(["--plan", "--seconds"])
            .arg(seconds)
            .args(["--address=127.0.0.1:5000", "--output"])
            .arg(&raw)
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        assert!(!raw.exists());
    }
}

// The tone mock deliberately retains no secret-bearing or payload-bearing
// Debug output. Generated/decoded PCM persists only in local test memory.
struct ToneObservation {
    packet_count: usize,
    last_sequence: u16,
    last_timestamp: u32,
    audio_elapsed: Duration,
    maximum_delivery_gap: Duration,
    decoded_pcm: Vec<i16>,
    wrong_key_rejected: bool,
    control_local: SocketAddr,
    media_local: SocketAddr,
    timing_fixture: (Arc<UdpSocket>, SocketAddr, SocketAddr),
}

async fn run_tone_mock(
    listener: TcpListener,
    audio_listener: TcpListener,
    audio_address: SocketAddr,
    private_key: RaopRsaPrivateKey,
    timing_ready: tokio::sync::oneshot::Receiver<SocketAddr>,
) -> std::io::Result<ToneObservation> {
    let (mut control, control_local) = listener.accept().await?;
    let mut codec = RtspServerCodec::new();
    let options = next_request(&mut control, &mut codec).await?;
    assert_eq!(options.method, Method::Options);
    acknowledge(&mut control, &options, StatusCode::OK, None).await?;

    let announce = next_request(&mut control, &mut codec).await?;
    assert_eq!(announce.method, Method::Announce);
    let sdp = std::str::from_utf8(&announce.body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let (key, iv) = parse_session_keys(
        sdp_attribute(sdp, "rsaaeskey"),
        sdp_attribute(sdp, "aesiv"),
        &private_key,
    )
    .expect("tone loopback requires the real negotiated RSA-wrapped session key");
    acknowledge(&mut control, &announce, StatusCode::OK, None).await?;

    let setup = next_request(&mut control, &mut codec).await?;
    assert_eq!(setup.method, Method::Setup);
    assert_eq!(
        setup.headers.get("Transport"),
        Some("RTP/AVP/TCP;unicast;interleaved=0-1;mode=record")
    );
    let response = format!(
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;server_port={}",
        audio_address.port(),
    );
    acknowledge(&mut control, &setup, StatusCode::OK, Some(&response)).await?;
    let (mut audio, media_local) = tokio::time::timeout(TIMEOUT, audio_listener.accept())
        .await
        .map_err(|_| std::io::Error::other("tone media connection timeout"))??;
    let mut byte = [0u8; 1];
    assert_eq!(
        audio
            .try_read(&mut byte)
            .expect_err("premature audio must not be readable")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );

    let record = next_request(&mut control, &mut codec).await?;
    assert_eq!(record.method, Method::Record);
    // Explicit mock-clock attachment; this is not negotiation or peer inference.
    let timing_endpoint = timing_ready
        .await
        .map_err(|_| std::io::Error::other("source timing endpoint was not published"))?;
    let timing_fixture = Arc::new(UdpSocket::bind((control_local.ip(), 0)).await?);
    let timing_from = timing_fixture.local_addr()?;
    let timing_query_fixture = Arc::clone(&timing_fixture);
    let timing_query = tokio::spawn(async move {
        mock_source_timing_query(
            &timing_query_fixture,
            timing_endpoint,
            0x51,
            NtpTimestamp::now(),
        )
        .await
    });

    assert_eq!(
        record.headers.get("RTP-Info"),
        Some("seq=21317;rtptime=120000")
    );
    acknowledge(&mut control, &record, StatusCode::OK, None).await?;
    tokio::time::timeout(TIMEOUT, timing_query)
        .await
        .map_err(|_| std::io::Error::other("tone timing query timed out"))???;

    // One-byte first reads deliberately split the Pulse prefix and challenge
    // reassembly without ever retaining packet bodies in the result/report.
    let mut first_packet_at = None;
    let mut previous_packet_at = None;
    let mut maximum_delivery_gap = Duration::ZERO;
    let expected_count = tcp_probe::ToneSource::new(1).unwrap().packet_count();
    let total_timeout = Duration::from_secs(15);
    let media_read = tokio::time::timeout(total_timeout, async {
        let mut decoder = RaopTcpDecoder::new();
        let mut alac = airplay2::receiver::ap2::Ap2AudioDecoder::new(2, 44_100, 16, 352, None);
        let mut packet_count = 0usize;
        let mut last_sequence = 0;
        let mut last_timestamp = 0;
        let mut decoded_pcm = Vec::new();
        let mut wrong_key_rejected = false;
        loop {
            let mut input = [0u8; 4096];
            let size = if packet_count == 0 {
                audio.read(&mut input[..1]).await?
            } else {
                audio.read(&mut input).await?
            };
            if size == 0 {
                break;
            }
            decoder
                .push(&input[..size])
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            while let Some(framed) = decoder
                .next_packet()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
            {
                assert_eq!(framed.channel(), 0);
                assert_eq!(framed.framed_len(), framed.complete_packet().len());
                let packet = RaopAudioPacket::decode(framed.complete_packet()).unwrap();
                let received_at = std::time::Instant::now();
                first_packet_at.get_or_insert(received_at);
                if let Some(previous) = previous_packet_at {
                    maximum_delivery_gap = maximum_delivery_gap.max(received_at - previous);
                }
                previous_packet_at = Some(received_at);
                last_sequence = packet.sequence;
                last_timestamp = packet.timestamp;
                assert_eq!(last_sequence, 0x5345u16.wrapping_add(packet_count as u16));
                assert_eq!(last_timestamp, 120_000 + packet_count as u32 * 352);
                let native_pcm = tcp_probe::stereo_tone_pcm(packet_count).map_err(|error| {
                    std::io::Error::other(format!("tone PCM generation: {error}"))
                })?;
                let expected_pcm = native_pcm
                    .chunks_exact(2)
                    .map(|bytes| i16::from_le_bytes(bytes.try_into().unwrap()))
                    .collect::<Vec<_>>();
                let mut plaintext = packet.payload;
                airplay2::protocol::raop::encryption::cbc_decrypt_payload(
                    &key,
                    &iv,
                    &mut plaintext,
                );
                let decoded = alac.decode(&plaintext).expect("generated ALAC must decode");
                assert_eq!(
                    decoded, expected_pcm,
                    "decoded stereo block matches the generator"
                );

                if packet_count == 0 {
                    let wrong_key = [0xa5; 16];
                    assert_ne!(key, wrong_key);
                    let mut wrong_plaintext =
                        framed.complete_packet()[RaopAudioPacket::HEADER_SIZE..].to_vec();
                    airplay2::protocol::raop::encryption::cbc_decrypt_payload(
                        &wrong_key,
                        &iv,
                        &mut wrong_plaintext,
                    );
                    let mut wrong_decoder =
                        airplay2::receiver::ap2::Ap2AudioDecoder::new(2, 44_100, 16, 352, None);
                    assert_ne!(
                        wrong_decoder.decode(&wrong_plaintext),
                        Some(expected_pcm.clone())
                    );
                    wrong_key_rejected = true;
                }
                decoded_pcm.extend(decoded);
                packet_count += 1;
                assert!(
                    packet_count <= expected_count,
                    "tone must not run past its source bound"
                );
            }
        }
        assert!(
            decoder.next_packet().unwrap().is_none(),
            "no truncated tail RTP"
        );
        Ok::<_, std::io::Error>((
            packet_count,
            last_sequence,
            last_timestamp,
            first_packet_at
                .expect("at least one generated packet")
                .elapsed(),
            maximum_delivery_gap,
            decoded_pcm,
            wrong_key_rejected,
        ))
    });
    tokio::pin!(media_read);
    let (
        packet_count,
        last_sequence,
        last_timestamp,
        audio_elapsed,
        maximum_delivery_gap,
        decoded_pcm,
        wrong_key_rejected,
    ) = tokio::select! {
        result = &mut media_read => result??,
        result = async {
            let teardown = next_request(&mut control, &mut codec).await?;
            assert_eq!(teardown.method, Method::Teardown);
            acknowledge(&mut control, &teardown, StatusCode::OK, None).await?;
            Ok::<_, std::io::Error>(())
        } => {
            // Continue the bounded media future after acknowledging control.
            result?;
            media_read.await??
        }
    };

    assert_eq!(
        packet_count, expected_count,
        "no missing or extra audio packets"
    );
    Ok(ToneObservation {
        packet_count,
        last_sequence,
        last_timestamp,
        audio_elapsed,
        maximum_delivery_gap,
        decoded_pcm,
        wrong_key_rejected,
        control_local,
        media_local,
        timing_fixture: (timing_fixture, timing_from, timing_endpoint),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tone_tcp_generates_decrypts_paces_and_cleans_helpers_on_loopback() {
    let private_key = RaopRsaPrivateKey::generate().unwrap();
    let public_key = private_key.public_key();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let audio_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let audio_address = audio_listener.local_addr().unwrap();
    let (timing_sender, timing_receiver) = tokio::sync::oneshot::channel();
    let mock = tokio::spawn(run_tone_mock(
        listener,
        audio_listener,
        audio_address,
        private_key,
        timing_receiver,
    ));
    let (result, observation) = tokio::join!(
        tcp_probe::probe_tone_with_mock_clock_endpoint(address, Some(public_key), 1, timing_sender),
        mock,
    );
    let report =
        result.expect("bounded tone source needs a genuine negotiated RECORD and real keys");
    let observation = observation.expect("tone mock task").unwrap();

    assert_eq!(report.audio_frames, 44_100 / 352);
    assert_eq!(report.audio_samples, (44_100 / 352) * 352);
    assert_eq!(report.tone_seconds, Some(1));
    assert_eq!(report.first_sequence, 0x5345);
    assert_eq!(report.first_timestamp, 120_000);
    assert_eq!(
        report.last_sequence,
        0x5345u16.wrapping_add((44_100 / 352 - 1) as u16)
    );
    assert_eq!(
        report.last_timestamp,
        120_000 + (44_100 / 352 - 1) as u32 * 352
    );
    assert_eq!(observation.packet_count, report.audio_frames);
    assert_eq!(observation.last_sequence, report.last_sequence);
    assert_eq!(observation.last_timestamp, report.last_timestamp);
    assert!(observation.wrong_key_rejected);
    assert!(report.audio_elapsed >= Duration::from_millis(990));
    assert!(
        report.audio_elapsed < Duration::from_millis(1900),
        "unexpected cadence: {:?}",
        report.audio_elapsed
    );
    assert!(observation.audio_elapsed < Duration::from_secs(2));
    assert!(
        observation.maximum_delivery_gap < Duration::from_millis(300),
        "unexpected gap between delivered tone packets: {:?}",
        observation.maximum_delivery_gap
    );
    assert_eq!(observation.decoded_pcm.len(), report.audio_samples * 2);
    assert!(
        observation.decoded_pcm.iter().any(|sample| *sample != 0),
        "not silent ALAC"
    );
    assert_eq!(observation.control_local, report.control_local);
    assert_eq!(observation.media_local, report.media_local);
    assert_ne!(report.control_peer, report.media_peer);
    assert_eq!(report.timing_round_trips, 0);
    assert_eq!(report.receiver_timing_queries, 1);
    assert_eq!(report.receiver_timing_replies, 1);
    assert_eq!(report.timing_round_trips, 0);
    assert_eq!(report.sync_packets_sent, 0);
    assert!(report.udp_tasks_stopped);
    assert!(!report.qualified_surrogate);

    let (clock, _, timing_endpoint) = observation.timing_fixture;
    let mut query = [0u8; 32];
    query[..4].copy_from_slice(&[0x80, 0xd2, 0, 7]);
    clock.send_to(&query, timing_endpoint).await.unwrap();
    let mut reply = [0u8; 32];
    assert!(!matches!(
        tokio::time::timeout(Duration::from_millis(100), clock.recv_from(&mut reply)).await,
        Ok(Ok(_))
    ));
}

#[test]
fn stereo_alac_escape_reproduces_signed16_stereo_pcm() {
    use airplay2::receiver::ap2::Ap2AudioDecoder;
    let pcm = tcp_probe::stereo_tone_pcm(0).unwrap();
    let encoded = airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&pcm).unwrap();
    let mut decoder = Ap2AudioDecoder::new(2, 44100, 16, 352, None);
    let mut prepared = tcp_probe::ToneSource::new(1).unwrap();
    let first = prepared.next_frame().unwrap().unwrap();
    assert_eq!(first, encoded);
    let value = decoder.decode(&encoded).unwrap();
    let expected: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes(sample.try_into().unwrap()))
        .collect();
    assert_eq!(value, expected);
    assert!(airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&pcm[..pcm.len() - 1]).is_err());
    assert!(airplay2::protocol::rtp::tcp::pulse_alac_stereo_escape(&[]).is_err());
}
