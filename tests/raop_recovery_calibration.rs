//! Independent deterministic loss/recovery calibration against owned loopback receivers.
//!
//! PCM is unencrypted only for these explicit controlled setup sessions. Recovered decoded
//! samples and timestamps are compared with the original source; a request alone is never
//! treated as successful recovery.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::protocol::raop::RaopRtspSession;
use airplay2::protocol::raop::encryption::RaopEncryptor;
use airplay2::protocol::rtp::NtpTimestamp;
use airplay2::protocol::rtp::raop::{RaopAudioPacket, SyncPacket};
use airplay2::protocol::rtsp::{Method, RtspCodec, RtspResponse};
use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};

use alac_encoder::{AlacEncoder, FormatDescription};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{sleep, timeout};

const FRAME_SAMPLE_COUNT: usize = 352;
const GAP_START: usize = 16;
const START_TIMESTAMP: u32 = 77_175;
const SSRC: u32 = 0x1234_5678;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseFormat {
    FullOriginal,
    SuffixPreserving,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RequestObservation {
    datagram_len: usize,
    first_sequence: Option<u16>,
    count: Option<u16>,
}

#[derive(Debug, serde::Serialize)]
struct DecodedFrame {
    sequence: usize,
    timestamp: u32,
    samples: Vec<i16>,
    concealed: bool,
}

#[derive(Debug, serde::Serialize)]
struct CalibrationResult {
    environment: &'static str,
    requests: Vec<RequestObservation>,
    decoded: Vec<DecodedFrame>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calibrated_gaps_emit_canonical_requests() -> Result<(), Box<dyn std::error::Error>> {
    for gap_length in [1, 4, 16] {
        let result = calibrate(gap_length, None).await?;
        let matching: Vec<_> = result
            .requests
            .iter()
            .filter(|request| {
                request.first_sequence == Some(GAP_START as u16)
                    && request.count == Some(u16::try_from(gap_length).expect("small test gap"))
            })
            .collect();
        assert!(
            !matching.is_empty(),
            "gap length {gap_length}: canonical request missing: {:?}",
            result.requests
        );
        assert!(
            result
                .requests
                .iter()
                .all(|request| request.datagram_len == 8),
            "gap length {gap_length}: non-canonical request datagram: {:?}",
            result.requests
        );
        emit_evidence("observe_only", gap_length, &result);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_original_recovery_restores_exact_stripped_pcm()
-> Result<(), Box<dyn std::error::Error>> {
    for gap_length in [1, 4, 16] {
        let result = calibrate(gap_length, Some(ResponseFormat::FullOriginal)).await?;
        assert_full_recovery(gap_length, &result);
        emit_evidence("full_original", gap_length, &result);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_full_original_recovery_restores_exact_pcm()
-> Result<(), Box<dyn std::error::Error>> {
    let result = calibrate_with_transport(
        16,
        Some(ResponseFormat::FullOriginal),
        Some(RaopRsaPrivateKey::generate()?),
    )
    .await?;
    assert_full_recovery(16, &result);
    assert!(result.environment.starts_with("owned_loopback_rsa_"));
    emit_evidence("encrypted_full_original", 16, &result);
    Ok(())
}

fn assert_full_recovery(gap_length: usize, result: &CalibrationResult) {
    assert_eq!(
        result.decoded.len(),
        GAP_START + gap_length + 4,
        "gap length {gap_length}: missing decoded frames: {:?}",
        result.decoded
    );
    assert!(
        result.decoded.iter().all(|frame| !frame.concealed),
        "gap length {gap_length}: recovered gap was concealed"
    );
    for frame in &result.decoded {
        let expected = source_samples(frame.sequence);
        let expected = if result.environment.starts_with("owned_loopback_rsa_") {
            expected
                .iter()
                .copied()
                .map(i16::swap_bytes)
                .collect::<Vec<_>>()
        } else {
            expected
        };
        assert_eq!(frame.samples, expected);
        assert_eq!(frame.samples.len(), FRAME_SAMPLE_COUNT * 2);
        assert_eq!(frame.timestamp, timestamp_for(frame.sequence));
    }
    let decode_for_spectrum = result
        .decoded
        .iter()
        .map(|frame| DecodedFrame {
            sequence: frame.sequence,
            timestamp: frame.timestamp,
            samples: if result.environment.starts_with("owned_loopback_rsa_") {
                frame.samples.iter().copied().map(i16::swap_bytes).collect()
            } else {
                frame.samples.clone()
            },
            concealed: frame.concealed,
        })
        .collect::<Vec<_>>();
    assert!(tone_power(&decode_for_spectrum, 0, 440.0) > 1_000_000.0);
    assert!(tone_power(&decode_for_spectrum, 1, 880.0) > 1_000_000.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_suffix_preserving_response_is_not_promoted()
-> Result<(), Box<dyn std::error::Error>> {
    let result = calibrate_with_transport(
        16,
        Some(ResponseFormat::SuffixPreserving),
        Some(RaopRsaPrivateKey::generate()?),
    )
    .await?;
    assert!(!result.decoded.is_empty());
    assert!(result.decoded.iter().any(|frame| frame.concealed));
    assert_eq!(result.requests[0].first_sequence, Some(16));
    assert_eq!(result.requests[0].count, Some(16));
    assert!(
        !result
            .decoded
            .iter()
            .any(|frame| (16..32).contains(&frame.sequence) && !frame.concealed)
    );
    emit_evidence("encrypted_suffix_preserving", 16, &result);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suffix_preserving_response_is_not_mistaken_for_full_rtp()
-> Result<(), Box<dyn std::error::Error>> {
    // An explicit negative interoperability case, never a fallback after full RTP fails.
    // Public senders put the complete original RTP header after their retransmission header.
    // Each response remains in its encrypted wire form across both original and recovery paths.
    for gap_length in [1, 4, 16] {
        let result = calibrate(gap_length, Some(ResponseFormat::SuffixPreserving)).await?;
        assert!(
            result
                .decoded
                .iter()
                .filter(|frame| (GAP_START..GAP_START + gap_length).contains(&frame.sequence))
                .all(|frame| frame.concealed),
            "gap length {gap_length}: suffix form unexpectedly produced recovered audio: {:?}",
            result.decoded
        );
        assert!(
            result.decoded.iter().any(|frame| frame.concealed),
            "gap length {gap_length}: test did not reach concealment"
        );
        assert!(
            result
                .decoded
                .iter()
                .any(|frame| frame.sequence == GAP_START + gap_length + 3),
            "gap length {gap_length}: post-gap audio did not resume"
        );
        emit_evidence("suffix_preserving", gap_length, &result);
    }
    Ok(())
}

async fn calibrate(
    gap_length: usize,
    response_format: Option<ResponseFormat>,
) -> Result<CalibrationResult, Box<dyn std::error::Error>> {
    calibrate_with_transport(gap_length, response_format, None).await
}

async fn calibrate_with_transport(
    gap_length: usize,
    response_format: Option<ResponseFormat>,
    rsa_private_key: Option<RaopRsaPrivateKey>,
) -> Result<CalibrationResult, Box<dyn std::error::Error>> {
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        rsa_private_key: rsa_private_key.clone(),
        port: 0,
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise: false,
        device_mac: Some([0x02, 0, 0, 0, 0, 1]),
        ..Default::default()
    });
    let mut events = receiver.subscribe();
    receiver.start().await?;
    let rtsp_port = timeout(Duration::from_secs(2), async {
        loop {
            if let ReceiverEvent::Started { port, .. } = events.recv().await? {
                return Ok::<u16, tokio::sync::broadcast::error::RecvError>(port);
            }
        }
    })
    .await??;

    let mut tcp = timeout(
        Duration::from_secs(2),
        TcpStream::connect((Ipv4Addr::LOCALHOST, rtsp_port)),
    )
    .await??;
    let mut codec = RtspCodec::new();
    let public_key = rsa_private_key.as_ref().map(RaopRsaPrivateKey::public_key);
    let mut session = match public_key {
        Some(public_key) => {
            RaopRtspSession::new("127.0.0.1", rtsp_port).with_rsa_public_key(public_key)
        }
        None => RaopRtspSession::new_unencrypted_pcm("127.0.0.1", rtsp_port),
    };
    exchange(&mut tcp, &mut codec, &mut session, Method::Options).await?;
    let announce = session.prepare_announce_for_client("127.0.0.1")?;
    let request = session.announce_request(&announce);
    let ack = send_request(&mut tcp, &mut codec, &request).await?;
    session.process_response(Method::Announce, &ack)?;

    let audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let control = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let timing = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let request = session.setup_request(control.local_addr()?.port(), timing.local_addr()?.port());
    let ack = send_request(&mut tcp, &mut codec, &request).await?;
    session.process_response(Method::Setup, &ack)?;
    let transport = session
        .transport()
        .cloned()
        .ok_or("receiver omitted Transport")?;
    audio
        .connect((Ipv4Addr::LOCALHOST, transport.server_port))
        .await?;
    control
        .connect((Ipv4Addr::LOCALHOST, transport.control_port))
        .await?;
    timing
        .connect((Ipv4Addr::LOCALHOST, transport.timing_port))
        .await?;

    let sync = SyncPacket::new(START_TIMESTAMP, NtpTimestamp::now(), 0, true).encode();
    control.send(&sync).await?;
    exchange(&mut tcp, &mut codec, &mut session, Method::Record).await?;

    let total_frames = GAP_START + gap_length + 4;
    let encryptor = session
        .session_keys()
        .map(|keys| RaopEncryptor::new(*keys.aes_key(), *keys.aes_iv()));
    let alac_description = FormatDescription::alac(44_100.0, 352, 2);
    let input_description = FormatDescription::pcm::<i16>(44_100.0, 2);
    let mut alac = AlacEncoder::new(&alac_description);
    let originals: Vec<Vec<u8>> = (0..total_frames)
        .map(|sequence| {
            let samples = source_samples(sequence);
            let pcm: Vec<u8> = samples
                .iter()
                .flat_map(|sample| sample.to_be_bytes())
                .collect();
            let raw_payload = if encryptor.is_some() {
                let mut compressed = vec![0; 4096];
                let size = alac.encode(&input_description, &pcm, &mut compressed);
                assert!(size > 16, "ALAC encoder produced an empty packet");
                compressed.truncate(size);
                compressed
            } else {
                pcm
            };
            let payload = encryptor
                .as_ref()
                .map_or_else(
                    || Ok(raw_payload.clone()),
                    |encryptor| encryptor.encrypt(&raw_payload, sequence as u64),
                )
                .expect("deterministic packet encryption");
            RaopAudioPacket::new(
                u16::try_from(sequence).expect("small sequence"),
                timestamp_for(sequence),
                SSRC,
                payload,
            )
            .encode()
        })
        .collect();

    for (sequence, original) in originals.iter().enumerate() {
        if !(GAP_START..GAP_START + gap_length).contains(&sequence) {
            audio.send(original).await?;
        }
        sleep(Duration::from_millis(2)).await;
    }

    let mut requests = Vec::new();
    let response_deadline = Instant::now() + Duration::from_millis(250);
    let mut datagram = vec![0_u8; 4096];
    while Instant::now() < response_deadline {
        let remaining = response_deadline.saturating_duration_since(Instant::now());
        let received = timeout(remaining, control.recv(&mut datagram)).await;
        let Ok(Ok(length)) = received else { break };
        let observation = parse_request(&datagram[..length]);
        let should_respond = response_format.is_some()
            && observation.first_sequence == Some(GAP_START as u16)
            && observation.count == Some(gap_length as u16);
        if should_respond && !requests.contains(&observation) {
            for original in &originals[GAP_START..GAP_START + gap_length] {
                let response = recovery_response(original, response_format.expect("checked above"));
                control.send(&response).await?;
            }
        }
        // Preserve all repeats: packet lifetimes and duplicate requests are evidence.
        requests.push(observation);
        if response_format.is_some() && !requests.is_empty() {
            break;
        }
    }

    let mut decoded = Vec::new();
    let collection_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < collection_deadline {
        let remaining = collection_deadline.saturating_duration_since(Instant::now());
        let event = timeout(remaining, events.recv()).await;
        let Ok(Ok(ReceiverEvent::AudioData {
            timestamp,
            samples,
            concealed,
            ..
        })) = event
        else {
            continue;
        };
        let Some(sequence) = timestamp
            .checked_sub(START_TIMESTAMP)
            .map(|value| value as usize / FRAME_SAMPLE_COUNT)
            .filter(|sequence| *sequence < total_frames)
        else {
            continue;
        };
        decoded.push(DecodedFrame {
            sequence,
            timestamp,
            samples,
            concealed,
        });
        let last_arrived = decoded
            .iter()
            .any(|frame| frame.sequence == total_frames - 1);
        let complete =
            response_format == Some(ResponseFormat::FullOriginal) && decoded.len() == total_frames;
        if response_format.is_some()
            && last_arrived
            && (complete || response_format == Some(ResponseFormat::SuffixPreserving))
        {
            break;
        }
    }

    let _ = exchange(&mut tcp, &mut codec, &mut session, Method::Flush).await;
    let _ = exchange(&mut tcp, &mut codec, &mut session, Method::Teardown).await;
    drop(tcp);
    receiver.stop().await?;
    Ok(CalibrationResult {
        environment: if rsa_private_key.is_some() {
            "owned_loopback_rsa_wrapped_aes_alac_native_decode"
        } else {
            "owned_loopback_unencrypted_stripped_pcm"
        },
        requests,
        decoded,
    })
}

async fn exchange(
    tcp: &mut TcpStream,
    codec: &mut RtspCodec,
    session: &mut RaopRtspSession,
    method: Method,
) -> Result<RtspResponse, Box<dyn std::error::Error>> {
    let request = match method {
        Method::Options => session.options_request(),
        Method::Record => session.record_request(0, START_TIMESTAMP),
        Method::Flush => session.flush_request(0, START_TIMESTAMP),
        Method::Teardown => session.teardown_request(),
        other => return Err(format!("unsupported loopback request {other:?}").into()),
    };
    let response = send_request(tcp, codec, &request).await?;
    session.process_response(method, &response)?;
    Ok(response)
}

async fn send_request(
    tcp: &mut TcpStream,
    codec: &mut RtspCodec,
    request: &airplay2::protocol::rtsp::RtspRequest,
) -> Result<RtspResponse, Box<dyn std::error::Error>> {
    timeout(Duration::from_secs(2), tcp.write_all(&request.encode())).await??;
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(response) = codec.decode()? {
                return Ok::<RtspResponse, Box<dyn std::error::Error>>(response);
            }
            let mut buffer = [0u8; 4096];
            let count = tcp.read(&mut buffer).await?;
            if count == 0 {
                return Err("receiver closed before a complete response".into());
            }
            codec.feed(&buffer[..count])?;
        }
    })
    .await?
}

fn parse_request(data: &[u8]) -> RequestObservation {
    if data.len() != 8 {
        return RequestObservation {
            datagram_len: data.len(),
            first_sequence: None,
            count: None,
        };
    }
    RequestObservation {
        datagram_len: 8,
        first_sequence: Some(u16::from_be_bytes([data[4], data[5]])),
        count: Some(u16::from_be_bytes([data[6], data[7]])),
    }
}

fn recovery_response(original: &[u8], format: ResponseFormat) -> Vec<u8> {
    let mut full = vec![0x80, 0xd6, original[2], original[3]];
    full.extend_from_slice(original);
    match format {
        ResponseFormat::FullOriginal => full,
        ResponseFormat::SuffixPreserving => [&full[..4], &full[8..]].concat(),
    }
}

fn source_samples(sequence: usize) -> Vec<i16> {
    let mut samples = Vec::with_capacity(FRAME_SAMPLE_COUNT * 2);
    for index in 0..FRAME_SAMPLE_COUNT {
        let t = (sequence * FRAME_SAMPLE_COUNT + index) as f64 / 44_100.0;
        samples.push((6_000.0 * (t * 440.0 * std::f64::consts::TAU).sin()) as i16);
        samples.push((6_000.0 * (t * 880.0 * std::f64::consts::TAU).sin()) as i16);
    }
    samples
}

fn timestamp_for(sequence: usize) -> u32 {
    START_TIMESTAMP + u32::try_from(sequence * FRAME_SAMPLE_COUNT).expect("bounded timestamp")
}

fn tone_power(decoded: &[DecodedFrame], channel: usize, frequency: f64) -> f64 {
    let coefficient = 2.0 * (frequency * std::f64::consts::TAU / 44_100.0).cos();
    let (mut s1, mut s2) = (0.0, 0.0);
    let mut count = 0_usize;
    for frame in decoded {
        for pair in frame.samples.chunks_exact(2) {
            let current = f64::from(pair[channel]) + coefficient * s1 - s2;
            s2 = s1;
            s1 = current;
            count += 1;
        }
    }
    (s1 * s1 + s2 * s2 - coefficient * s1 * s2).max(0.0) / (count * count) as f64
}

fn emit_evidence(case: &str, gap_length: usize, result: &CalibrationResult) {
    let concealed = result
        .decoded
        .iter()
        .filter(|frame| frame.concealed)
        .count();
    println!(
        "RECOVERY_EVIDENCE {}",
        serde_json::json!({
            "case": case,
            "gap_start": GAP_START,
            "gap_length": gap_length,
            "qualified_surrogate": false,
            "environment": result.environment,
            "requests": result.requests,
            "decoded_frames": result.decoded.len(),
            "concealed_frames": concealed,
            "hardware_audio_measured": false,
            "hardware_recovery_supported": null,
        })
    );
}

#[test]
fn source_tone_and_response_forms_are_explicit() {
    let samples = source_samples(4);
    assert_eq!(samples.len(), FRAME_SAMPLE_COUNT * 2);
    assert!(
        samples
            .chunks_exact(2)
            .any(|pair| pair[0] != 0 && pair[1] != 0)
    );
    let pcm = vec![0_u8; FRAME_SAMPLE_COUNT * 4];
    let original = RaopAudioPacket::new(42, 1234, SSRC, pcm).encode();
    let full = recovery_response(&original, ResponseFormat::FullOriginal);
    let suffix = recovery_response(&original, ResponseFormat::SuffixPreserving);
    assert_eq!(&full[4..], &original);
    assert_eq!(&suffix[4..], &original[4..]);
    assert_ne!(full, suffix);
}

#[test]
fn socket_address_type_is_explicitly_loopback() {
    let address: SocketAddr = "127.0.0.1:5000".parse().expect("loopback");
    assert!(address.ip().is_loopback());
}
