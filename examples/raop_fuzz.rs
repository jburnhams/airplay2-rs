//! Explicit-target, bounded RAOP hardware fuzzing.
//!
//! This is not a general network scanner. It requires an explicit endpoint and
//! uses the project's negotiated SDP/RTP crypto rather than a separate client.
//! No pass is inferred solely from an RTSP `200`; `MeasuredTone` is the only
//! claimed audio result. Raw RTP and physical capture/log files stay in an
//! explicitly selected private directory outside the repository.

use std::f64::consts::PI;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

use airplay2::audio::alac_encoder::{AlacEncoder, FormatDescription};
use airplay2::protocol::raop::{RaopRtspSession, RaopSessionKeys};
use airplay2::protocol::rtsp::{Method, RtspCodec, RtspRequest, RtspResponse};
use airplay2::streaming::raop_streamer::{RaopStreamConfig, RaopStreamer};
use bytes::Bytes;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

#[derive(Clone, Default)]
enum UriShape {
    #[default]
    Sender,
    Receiver,
    ReceiverWithPort,
    ReceiverStream,
}

#[derive(Clone, Copy, Default, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum CodecProfile {
    Pcm,
    #[default]
    Alac,
}

const RECOVERY_OBSERVE: u8 = 3;
const RECOVERY_DEADLINE: Duration = Duration::from_millis(1_500);

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct RecoveryMarkerMetric {
    observed: bool,
    left_1321: f64,
    right_1763: f64,
    /// Cosine similarity with each exact source channel, allowing unknown capture gain.
    left_marker_correlation: f64,
    right_marker_correlation: f64,
    left_background_440: f64,
    right_background_880: f64,
    separation: f64,
    window_start_frame: usize,
}

#[derive(Clone, Default, Serialize)]
struct RecoveryRequestObservation {
    first_sequence: u16,
    count: u16,
    datagram_len: usize,
    control_length_words: u16,
    /// Present only for the bounded 16-byte optional NTP-timestamp form.
    optional_ntp_seconds: Option<u32>,
    optional_ntp_fraction: Option<u32>,
    after_gap_ms: Option<u128>,
    responses_sent: usize,
}

#[derive(Clone)]
struct FuzzCase {
    name: String,
    profile: CodecProfile,
    uri: UriShape,
    legacy_setup_session: bool,
    no_interleaved: bool,
    initial_sync: bool,
    initial_timing: bool,
    sync_extension: bool,
    start_latency: u32,
    drop_setup_cseq: bool,
    wrong_ssrc: bool,
    oversized_payload: bool,
    recovery_format: u8,
    recovery_gap_start: usize,
    recovery_gap_length: usize,
    duplicate_frame: bool,
    reorder_pair: bool,
    malformed_rsa: bool,
    pcm_little_endian: bool,
    skip_options: bool,
    minimal_record_headers: bool,
    initial_flush: bool,
    drop_record_session: bool,
    unbound_clock_listener: bool,
    perform_auth_setup: bool,
    link_client_ids: bool,
    send_client_name: bool,
    clock_seeded_start: bool,
    omit_initial_volume: bool,
    health_probe: bool,
    pause_resume: bool,
    flush_resume: bool,
}

impl Default for FuzzCase {
    fn default() -> Self {
        Self {
            name: String::new(),
            profile: CodecProfile::Alac,
            uri: UriShape::default(),
            legacy_setup_session: false,
            no_interleaved: false,
            initial_sync: true,
            initial_timing: false,
            sync_extension: true,
            start_latency: 66_150,
            drop_setup_cseq: false,
            wrong_ssrc: false,
            oversized_payload: false,
            recovery_format: 0,
            recovery_gap_start: 16,
            recovery_gap_length: 1,
            duplicate_frame: false,
            reorder_pair: false,
            malformed_rsa: false,
            pcm_little_endian: false,
            skip_options: false,
            minimal_record_headers: false,
            initial_flush: false,
            drop_record_session: false,
            unbound_clock_listener: false,
            perform_auth_setup: false,
            link_client_ids: false,
            send_client_name: false,
            clock_seeded_start: false,
            omit_initial_volume: false,
            health_probe: false,
            pause_resume: false,
            flush_resume: false,
        }
    }
}

impl FuzzCase {
    fn variant(name: &str, modify: impl FnOnce(&mut Self)) -> Self {
        let mut case = Self::default();
        modify(&mut case);
        case.name = name.to_string();
        case
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "RTP timestamps are explicitly represented modulo 2^32"
)]
fn ntp_sample_timestamp(now: airplay2::protocol::rtp::NtpTimestamp, sample_rate: u32) -> u32 {
    let rate = u128::from(sample_rate);
    let samples = u128::from(now.seconds) * rate + ((u128::from(now.fraction) * rate) >> 32);
    samples as u32
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[test]
    fn generated_sdp_connection_line_is_redacted_in_the_test() {
        let mut session = RaopRtspSession::new_unencrypted_pcm("192.168.0.25", 5000);
        let sdp = session
            .prepare_announce_for_client("192.168.0.116")
            .unwrap();
        let line = sdp
            .lines()
            .find(|line| line.starts_with("c="))
            .expect("SDP must contain a connection field");
        println!("generated_connection_line={line:?}");
        assert_eq!(line, "c=IN IP4 192.168.0.25");
    }

    #[test]
    fn ntp_samples_preserve_seconds_and_fractional_pre_roll() {
        let now = airplay2::protocol::rtp::NtpTimestamp {
            seconds: 1,
            fraction: 0,
        };
        assert_eq!(ntp_sample_timestamp(now, 44_100), 44_100);
        let half_second = airplay2::protocol::rtp::NtpTimestamp {
            seconds: 0,
            fraction: 0x8000_0000,
        };
        assert_eq!(ntp_sample_timestamp(half_second, 44_100), 22_050);
    }

    #[test]
    fn calibrated_gap_matrix_is_explicit_and_defaults_remain_unchanged() {
        let cases = supported_cases();
        for name in [
            "recovery_full_original_with_clock",
            "recovery_suffix_original_with_clock",
            "recovery_full_original",
            "recovery_suffix_original",
        ] {
            let case = cases.iter().find(|case| case.name == name).expect(name);
            assert_eq!(case.recovery_gap_start, 16);
            assert_eq!(case.recovery_gap_length, 1);
        }
        for (name, length, form) in [
            ("recovery_gap_1_observe", 1, RECOVERY_OBSERVE),
            ("recovery_gap_4_observe", 4, RECOVERY_OBSERVE),
            ("recovery_gap_16_observe", 16, RECOVERY_OBSERVE),
            ("recovery_gap_1_full_original", 1, 1),
            ("recovery_gap_4_full_original", 4, 1),
            ("recovery_gap_16_full_original", 16, 1),
            ("recovery_gap_1_suffix_original", 1, 2),
            ("recovery_gap_16_full_original", 16, 1),
            ("recovery_gap_4_suffix_original", 4, 2),
            ("recovery_gap_16_suffix_original", 16, 2),
        ] {
            let case = cases.iter().find(|case| case.name == name).expect(name);
            assert_eq!(case.recovery_gap_start, 16);
            assert_eq!(case.recovery_gap_length, length);
            assert_eq!(case.recovery_format, form);
            assert!(case.initial_sync && case.initial_timing, "{name}");
        }
        assert_eq!(RECOVERY_DEADLINE, Duration::from_millis(1_500));
    }

    #[test]
    fn recovery_marker_detection_requires_the_lost_payload_not_baseline_tone() {
        let mut baseline = vec![0_u8; (16 * 352 - 1_000) * 4];
        let mut with_marker = vec![0_u8; (16 * 352 - 1_000) * 4];
        for index in 0..2_000 {
            let t = (index + 16 * 352 - 1_000) as f64 / 44_100.0;
            let marker = (1_000..1_352).contains(&index);
            let (left, right) = if marker {
                (1321.0, 1763.0)
            } else {
                (440.0, 880.0)
            };
            let other = (440.0, 880.0);
            for (data, frequencies) in [(&mut baseline, other), (&mut with_marker, (left, right))] {
                data.extend_from_slice(
                    &((0.35 * f64::from(i16::MAX) * (2.0 * PI * frequencies.0 * t).sin()) as i16)
                        .to_le_bytes(),
                );
                data.extend_from_slice(
                    &((0.35 * f64::from(i16::MAX) * (2.0 * PI * frequencies.1 * t).sin()) as i16)
                        .to_le_bytes(),
                );
            }
        }
        assert!(!measure_recovery_marker(&baseline).observed);
        let measured = measure_recovery_marker(&with_marker);
        assert!(measured.observed, "{measured:?}");
        assert_eq!(measured.window_start_frame, 16 * 352);
        assert!(measured.left_marker_correlation > 0.99);
        assert!(measured.right_marker_correlation > 0.99);
    }

    #[test]
    fn raw_analog_line_in_is_an_explicit_capture_choice() {
        assert!(capture_target_is_explicit("57"));
        assert!(capture_target_is_explicit(
            "alsa_input.pci-0000_29_00.3.analog-stereo"
        ));
        assert!(capture_target_is_explicit("56.monitor"));
        for target in [
            "",
            "mic",
            "alsa_input.pci-0000_29_00.3.analog-stereo-2",
            "57 ",
        ] {
            assert!(!capture_target_is_explicit(target), "{target}");
        }
    }

    #[test]
    fn recovery_marker_detection_reports_unqualified_transition_candidates() {
        let mut omitted = vec![0_u8; (16 * 352 - 1_000) * 4];
        for index in 0..1_700 {
            let t = (index + 16 * 352 - 1_000) as f64 / 44_100.0;
            let (left, right) = if (1_000..1_352).contains(&index) {
                (1321.0, 1763.0)
            } else {
                (440.0, 880.0)
            };
            for frequencies in [(left, right), (440.0, 880.0)] {
                omitted.extend_from_slice(
                    &((0.35 * f64::from(i16::MAX) * (2.0 * PI * frequencies.0 * t).sin()) as i16)
                        .to_le_bytes(),
                );
                omitted.extend_from_slice(
                    &((0.35 * f64::from(i16::MAX) * (2.0 * PI * frequencies.1 * t).sin()) as i16)
                        .to_le_bytes(),
                );
            }
        }
        let metric = measure_recovery_marker(&omitted);
        assert!(!metric.observed, "{metric:?}");
    }
}

fn supported_cases() -> Vec<FuzzCase> {
    let mut cases = vec![
        FuzzCase::variant("record_without_range_or_rtpinfo", |c| {
            c.minimal_record_headers = true;
        }),
        FuzzCase::variant("flush_before_record", |c| {
            c.initial_flush = true;
        }),
        FuzzCase::variant("unbound_clock_listener", |c| {
            c.unbound_clock_listener = true;
        }),
        FuzzCase::variant("record_without_range_rtpinfo_session", |c| {
            c.minimal_record_headers = true;
            c.drop_record_session = true;
        }),
        FuzzCase::variant("no_initial_volume", |c| c.omit_initial_volume = true),
        FuzzCase::variant("clock_seeded_timestamps", |c| c.clock_seeded_start = true),
        FuzzCase::variant("client_name_header", |c| c.send_client_name = true),
        FuzzCase::variant("linked_client_ids", |c| c.link_client_ids = true),
        FuzzCase::variant("auth_setup", |c| c.perform_auth_setup = true),
        FuzzCase::variant("baseline_alac", |_| {}),
        FuzzCase::variant("announce_without_options_alac", |c| {
            c.skip_options = true;
        }),
        FuzzCase::variant("announce_without_options_pcm", |c| {
            c.profile = CodecProfile::Pcm;
            c.skip_options = true;
        }),
        FuzzCase::variant("baseline_pcm", |c| c.profile = CodecProfile::Pcm),
        FuzzCase::variant("pcm_little_endian", |c| {
            c.profile = CodecProfile::Pcm;
            c.pcm_little_endian = true;
        }),
        FuzzCase::variant("receiver_uri", |c| c.uri = UriShape::Receiver),
        FuzzCase::variant("receiver_uri_with_port", |c| {
            c.uri = UriShape::ReceiverWithPort
        }),
        FuzzCase::variant("receiver_uri_stream", |c| c.uri = UriShape::ReceiverStream),
        FuzzCase::variant("early_session_one", |c| c.legacy_setup_session = true),
        FuzzCase::variant("transport_without_interleaved", |c| c.no_interleaved = true),
        FuzzCase::variant("no_sync_before_record", |c| c.initial_sync = false),
        FuzzCase::variant("initial_timing_without_initial_sync", |c| {
            c.initial_timing = true;
            c.initial_sync = false;
        }),
        FuzzCase::variant("initial_timing_health_probe", |c| {
            c.initial_timing = true;
            c.health_probe = true;
        }),
        FuzzCase::variant("sync_and_timing_before_record", |c| c.initial_timing = true),
        FuzzCase::variant("sync_without_extension", |c| c.sync_extension = false),
        FuzzCase::variant("sync_and_timing_before_record_pcm", |c| {
            c.profile = CodecProfile::Pcm;
            c.initial_timing = true;
        }),
        FuzzCase::variant("recovery_full_original_with_clock", |c| {
            c.recovery_format = 1;
            c.initial_timing = true;
        }),
        FuzzCase::variant("recovery_suffix_original_with_clock", |c| {
            c.recovery_format = 2;
            c.initial_timing = true;
        }),
        FuzzCase::variant("duplicate_frame_with_clock", |c| {
            c.duplicate_frame = true;
            c.initial_timing = true;
        }),
        FuzzCase::variant("reordered_frame_with_clock", |c| {
            c.reorder_pair = true;
            c.initial_timing = true;
        }),
        FuzzCase::variant("pause_resume_with_clock", |c| {
            c.pause_resume = true;
            c.initial_timing = true;
        }),
        FuzzCase::variant("flush_resume_with_clock", |c| {
            c.flush_resume = true;
            c.initial_timing = true;
        }),
        FuzzCase::variant("zero_start_latency", |c| c.start_latency = 0),
        FuzzCase::variant("quarter_second_start_latency", |c| c.start_latency = 11_025),
        FuzzCase::variant("recovery_full_original", |c| c.recovery_format = 1),
        FuzzCase::variant("recovery_suffix_original", |c| c.recovery_format = 2),
        FuzzCase::variant("duplicate_frame", |c| c.duplicate_frame = true),
        FuzzCase::variant("reordered_frame", |c| c.reorder_pair = true),
        FuzzCase::variant("recovery_gap_1_observe", |c| {
            c.recovery_format = RECOVERY_OBSERVE
        }),
        FuzzCase::variant("recovery_gap_4_observe", |c| {
            c.recovery_format = RECOVERY_OBSERVE;
            c.recovery_gap_length = 4;
        }),
        FuzzCase::variant("recovery_gap_16_observe", |c| {
            c.recovery_format = RECOVERY_OBSERVE;
            c.recovery_gap_length = 16;
        }),
        FuzzCase::variant("recovery_gap_4_full_original", |c| {
            c.recovery_format = 1;
            c.recovery_gap_length = 4;
        }),
        FuzzCase::variant("recovery_gap_16_full_original", |c| {
            c.recovery_format = 1;
            c.recovery_gap_length = 16;
        }),
        FuzzCase::variant("recovery_gap_4_suffix_original", |c| {
            c.recovery_format = 2;
            c.recovery_gap_length = 4;
        }),
        FuzzCase::variant("recovery_gap_16_suffix_original", |c| {
            c.recovery_format = 2;
            c.recovery_gap_length = 16;
        }),
        FuzzCase::variant("recovery_gap_1_full_original", |c| {
            c.recovery_format = 1;
            c.initial_timing = true;
        }),
        FuzzCase::variant("recovery_gap_1_suffix_original", |c| {
            c.recovery_format = 2;
            c.initial_timing = true;
        }),
    ];
    for case in &mut cases {
        if case.name.starts_with("recovery_gap_") {
            case.initial_timing = true;
        }
    }
    cases
}

fn negative_cases() -> Vec<FuzzCase> {
    vec![
        FuzzCase::variant("missing_setup_cseq", |c| c.drop_setup_cseq = true),
        FuzzCase::variant("malformed_rsa_key", |c| c.malformed_rsa = true),
        FuzzCase::variant("incorrect_ssrc", |c| c.wrong_ssrc = true),
        FuzzCase::variant("oversized_compressed_payload", |c| {
            c.oversized_payload = true
        }),
    ]
}

#[derive(Clone)]
struct Options {
    target: SocketAddr,
    response_timeout: Duration,
    audio_seconds: u32,
    continue_unacked: bool,
    negative: bool,
    max_cases: usize,
    case_filter: Option<String>,
    media_ip: Option<IpAddr>,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    loopback_surrogate: bool,
    no_sync: bool,
    capture_target: Option<String>,
    output: PathBuf,
}

#[derive(Default, Serialize)]
struct AudioMetric {
    left_440: f64,
    left_880: f64,
    right_440: f64,
    right_880: f64,
    left_50: f64,
    right_50: f64,
    left_peak: i32,
    right_peak: i32,
    recovery_marker: Option<RecoveryMarkerMetric>,
}

#[derive(Default, Serialize)]
struct CaseReport {
    name: String,
    codec: CodecProfile,
    stop_stage: String,
    negotiation: Vec<(String, Option<u16>)>,
    record_status: Option<u16>,
    record_timeout: bool,
    transport: Option<(u16, u16, u16)>,
    audio_frames: usize,
    capture_file: Option<String>,
    measured: Option<AudioMetric>,
    error: Option<String>,
    physical_tone_pass: bool,
    timing_requests: usize,
    timing_responses: usize,
    elapsed_ms: u128,
    recovery_wait_ms: u128,
    recovery_response_format: String,
    recovery_gap_start: Option<usize>,
    recovery_gap_length: usize,
    dropped_audio_frames: usize,
    recovery_deadline_ms: u64,
    recovery_outcome: String,
    recovery_audio_verified: bool,
    recovery_marker_window_start_frame: Option<usize>,
    malformed_recovery_requests: usize,
    recovery_malformed_request_lengths: Vec<usize>,
    recovery_request_observations: Vec<RecoveryRequestObservation>,
    qualified_surrogate: bool,
    recovery_audio_unqualified: bool,
    recovery_requests: Vec<(u16, u16)>,
    recovery_responses_sent: usize,
    control_responses: Vec<(String, Option<u16>)>,
    duplicate_frames_sent: usize,
    reordered_frames_sent: bool,
}

#[derive(Debug)]
enum WaitResult {
    Response(RtspResponse),
    Timeout,
    Error(String),
}

#[derive(Debug)]
struct ProbeError(String);

impl std::fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProbeError {}

impl From<io::Error> for ProbeError {
    fn from(value: io::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<airplay2::protocol::crypto::CryptoError> for ProbeError {
    fn from(value: airplay2::protocol::crypto::CryptoError) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for ProbeError {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<airplay2::protocol::rtsp::RtspCodecError> for ProbeError {
    fn from(value: airplay2::protocol::rtsp::RtspCodecError) -> Self {
        Self(value.to_string())
    }
}

fn capture_target_is_explicit(value: &str) -> bool {
    let valid_monitor = value
        .strip_suffix(".monitor")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    let authorized_raw_line_in =
        value == "57" || value == "alsa_input.pci-0000_29_00.3.analog-stereo";
    valid_monitor || authorized_raw_line_in
}

struct CaseRunner {
    case: FuzzCase,
    target: SocketAddr,
    media_ip: IpAddr,
    timeout: Duration,
    audio_seconds: u32,
    capture_target: Option<String>,
    no_sync: bool,
    audio_playback: bool,
    continue_unacked: bool,
    output: PathBuf,
    stream: TcpStream,
    codec: RtspCodec,
    session: RaopRtspSession,
}

impl CaseRunner {
    async fn open(case: FuzzCase, options: &Options) -> Result<Self, ProbeError> {
        let stream =
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(options.target))
                .await
                .map_err(|_| ProbeError("connection timeout".to_string()))??;
        let mut session = if case.profile == CodecProfile::Pcm {
            RaopRtspSession::new_unencrypted_pcm(
                &options.target.ip().to_string(),
                options.target.port(),
            )
        } else {
            RaopRtspSession::new(&options.target.ip().to_string(), options.target.port())
        };
        if let Some(public_key) = &options.rsa_public_key {
            session = session.with_rsa_public_key(public_key.clone());
        }
        Ok(Self {
            case,
            target: options.target,
            media_ip: options.media_ip.unwrap_or(options.target.ip()),
            timeout: options.response_timeout,
            audio_seconds: options.audio_seconds,
            capture_target: options.capture_target.clone(),
            no_sync: options.no_sync,
            audio_playback: options.audio_seconds > 0 && !options.loopback_surrogate,
            continue_unacked: options.continue_unacked,
            output: options.output.clone(),
            stream,
            codec: RtspCodec::new(),
            session,
        })
    }

    fn local_ip(&self) -> Result<IpAddr, ProbeError> {
        Ok(self.stream.local_addr()?.ip())
    }

    fn mutate(&self, request: &mut RtspRequest) -> Result<(), ProbeError> {
        if self.case.send_client_name {
            request.headers.insert("X-Apple-Client-Name", "airplay-rs");
        }
        if self.case.link_client_ids {
            request
                .headers
                .insert("DACP-ID", self.session.client_instance());
        }
        if self.case.drop_setup_cseq && request.method == Method::Setup {
            request.headers.remove("CSeq");
        }
        if self.case.legacy_setup_session && request.method == Method::Setup {
            request.headers.insert("Session", "1");
        }
        if self.case.no_interleaved && request.method == Method::Setup {
            if let Some(value) = request.headers.get("Transport") {
                request
                    .headers
                    .insert("Transport", value.replace("interleaved=0-1;", ""));
            }
        }
        if self.case.minimal_record_headers && request.method == Method::Record {
            request.headers.remove("Range");
            request.headers.remove("RTP-Info");
            if self.case.drop_record_session {
                request.headers.remove("Session");
            }
        }
        if request.method != Method::Options {
            request.uri = self.request_uri()?;
        }
        Ok(())
    }

    fn request_uri(&self) -> Result<String, ProbeError> {
        let id = self.session.stream_id();
        let local_ip = self.local_ip()?;
        Ok(match self.case.uri {
            UriShape::Sender => format!("rtsp://{local_ip}/{id}"),
            UriShape::Receiver => format!("rtsp://{}/{id}", self.target.ip()),
            UriShape::ReceiverWithPort => {
                format!("rtsp://{}:{}/{id}", self.target.ip(), self.target.port())
            }
            UriShape::ReceiverStream => format!("rtsp://{}/{id}/stream", self.target.ip()),
        })
    }

    async fn await_response(&mut self, deadline: Duration) -> WaitResult {
        let duration = self.timeout.min(deadline);
        match tokio::time::timeout(duration, self.decode_one()).await {
            Ok(result) => result,
            Err(_) => WaitResult::Timeout,
        }
    }

    async fn decode_one(&mut self) -> WaitResult {
        loop {
            match self.codec.decode() {
                Ok(Some(response)) => return WaitResult::Response(response),
                Ok(None) => {}
                Err(error) => return WaitResult::Error(error.to_string()),
            }
            let mut buffer = [0u8; 4096];
            match self.stream.read(&mut buffer).await {
                Ok(0) => return WaitResult::Error("session ended".to_string()),
                Ok(size) => {
                    if std::env::var("RAOP_TRACE_RTSP").as_deref() == Ok("1") {
                        eprintln!(
                            "RAOP response wire: {}",
                            String::from_utf8_lossy(&buffer[..size])
                        );
                    }
                    match self.codec.feed(&buffer[..size]) {
                        Ok(()) => {}
                        Err(error) => return WaitResult::Error(error.to_string()),
                    }
                }
                Err(error) => return WaitResult::Error(error.to_string()),
            }
        }
    }

    fn auth_setup_message() -> Result<(airplay2::protocol::pairing::AuthSetup, Vec<u8>), ProbeError>
    {
        let auth = airplay2::protocol::pairing::AuthSetup::new();
        let body = auth.start();
        if body.len() != 33 {
            return Err(ProbeError(
                "unexpected public auth-setup payload length".into(),
            ));
        }
        Ok((auth, body))
    }

    async fn perform_auth_setup(&mut self, report: &mut CaseReport) -> Result<(), ProbeError> {
        let (_auth, body) = Self::auth_setup_message()?;
        let mut request = self.session.options_request();
        request.method = Method::Post;
        request.uri = "/auth-setup".to_string();
        request
            .headers
            .insert("Content-Type", "application/octet-stream");
        request.body = body;
        let encoded = request.encode();
        let prefix = b"POST /auth-setup RTSP/1.0\r\n";
        let rest = encoded.strip_prefix(prefix).ok_or_else(|| {
            ProbeError("could not construct bounded HTTP auth-setup request".into())
        })?;
        let mut http = b"POST /auth-setup HTTP/1.1\r\n".to_vec();
        http.extend_from_slice(rest);
        report.stop_stage = "auth_setup".into();
        self.stream.write_all(&http).await?;
        match self.await_response(self.timeout).await {
            WaitResult::Response(response) if response.is_success() => {
                report
                    .negotiation
                    .push(("auth_setup".to_string(), Some(response.status.as_u16())));
                self.session.process_response(Method::Post, &response)?;
                Ok(())
            }
            WaitResult::Response(response) => Err(ProbeError(format!(
                "auth_setup returned {}",
                response.status.as_u16()
            ))),
            WaitResult::Timeout => Err(ProbeError("auth_setup response timeout".into())),
            WaitResult::Error(error) => Err(ProbeError(error)),
        }
    }

    async fn exchange(&mut self, request: &mut RtspRequest) -> Result<RtspResponse, ProbeError> {
        self.mutate(request)?;
        if std::env::var("RAOP_TRACE_RTSP").as_deref() == Ok("1") {
            eprintln!(
                "RAOP control {}",
                airplay2::protocol::raop::redacted_request_summary(request)
            );
        }
        self.stream.write_all(&request.encode()).await?;
        match self.await_response(self.timeout).await {
            WaitResult::Response(response) if response.is_success() => {
                self.session.process_response(request.method, &response)?;
                Ok(response)
            }
            WaitResult::Response(response) => Err(ProbeError(format!(
                "{} returned {}",
                request.method.as_str(),
                response.status.as_u16()
            ))),
            WaitResult::Timeout => Err(ProbeError("RTSP response timeout".to_string())),
            WaitResult::Error(error) => Err(ProbeError(error)),
        }
    }

    async fn observe_control(
        &mut self,
        label: &str,
        mut request: RtspRequest,
        report: &mut CaseReport,
    ) -> Result<u16, ProbeError> {
        report.stop_stage = label.to_string();
        self.mutate(&mut request)?;
        self.stream.write_all(&request.encode()).await?;
        let outcome = self.await_response(self.timeout).await;
        match outcome {
            WaitResult::Response(response) => {
                let status = response.status.as_u16();
                report
                    .control_responses
                    .push((label.to_string(), Some(status)));
                if !response.is_success() {
                    return Err(ProbeError(format!(
                        "{} returned {status}",
                        request.method.as_str()
                    )));
                }
                self.session.process_response(request.method, &response)?;
                Ok(status)
            }
            WaitResult::Timeout => {
                report.control_responses.push((label.to_string(), None));
                Err(ProbeError(format!("{label} response timeout")))
            }
            WaitResult::Error(error) => Err(ProbeError(error)),
        }
    }

    async fn exercise_pause_resume(
        &mut self,
        media: &mut Media,
        report: &mut CaseReport,
    ) -> Result<u64, ProbeError> {
        if self.case.pause_resume {
            let pause = self.session.pause_request();
            self.observe_control("pause", pause, report).await?;
        } else if self.case.flush_resume {
            let flush = self.session.flush_request(0, media.streamer.timestamp());
            self.observe_control("flush", flush, report).await?;
        }
        let window = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < window {
            media.service_clock(report).await?;
            media.service_recovery(&self.case, report).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resume = self.session.record_request(0, media.streamer.timestamp());
        self.observe_control("resume", resume, report).await?;
        Ok(500)
    }

    async fn run_negotiation(&mut self, report: &mut CaseReport) -> Result<(), ProbeError> {
        if self.case.perform_auth_setup {
            self.perform_auth_setup(report).await?;
        }
        report.stop_stage = "options".to_string();
        println!("  stage=options");
        let mut options = self.session.options_request();
        if !self.case.skip_options {
            report.negotiation.push((
                "options".to_string(),
                Some(self.exchange(&mut options).await?.status.as_u16()),
            ));
        }
        let local = self.local_ip()?.to_string();
        let sdp = self.session.prepare_announce_for_client(&local)?;
        let mut announce = self.session.announce_request(&sdp);
        report.stop_stage = "announce".to_string();
        println!("  stage=announce");
        if self.case.malformed_rsa {
            let body = String::from_utf8_lossy(&announce.body);
            announce.body = body
                .lines()
                .map(|line| {
                    if line.starts_with("a=rsaaeskey:") {
                        "a=rsaaeskey:AAAA"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\r\n")
                .into_bytes();
        }
        report.negotiation.push((
            "announce".to_string(),
            Some(self.exchange(&mut announce).await?.status.as_u16()),
        ));

        let audio = UdpSocket::bind("0.0.0.0:0").await?;
        report.stop_stage = "setup".to_string();
        println!("  stage=setup");
        let control = UdpSocket::bind("0.0.0.0:0").await?;
        let timing = UdpSocket::bind("0.0.0.0:0").await?;
        let mut setup = self.session.setup_request(
            control.local_addr().map_err(ProbeError::from)?.port(),
            timing.local_addr().map_err(ProbeError::from)?.port(),
        );
        report.negotiation.push((
            "setup".to_string(),
            Some(self.exchange(&mut setup).await?.status.as_u16()),
        ));
        let transport = self.session.transport().cloned().ok_or_else(|| {
            ProbeError("SETUP did not contain usable UDP transport details".to_string())
        })?;
        report.transport = Some((
            transport.server_port,
            transport.control_port,
            transport.timing_port,
        ));
        report.stop_stage = "media_connect".to_string();
        println!("  stage=media_connect");
        let mut media = Media::new(self, (audio, control, timing), transport).await?;
        let clock_monitor = TimingMonitor::start(&media);
        if !self.case.omit_initial_volume {
            report.stop_stage = "safe_volume".to_string();
            println!("  stage=safe_volume");
            let mut volume = self.session.set_volume_request(-20.1);
            report.negotiation.push((
                "safe_volume".to_string(),
                Some(self.exchange(&mut volume).await?.status.as_u16()),
            ));
        }

        if self.case.initial_flush {
            report.stop_stage = "flush_before_record".to_string();
            let mut flush = self
                .session
                .record_request(media.streamer.sequence(), media.streamer.timestamp());
            flush.method = Method::Flush;
            report.negotiation.push((
                "flush".to_string(),
                Some(self.exchange(&mut flush).await?.status.as_u16()),
            ));
        }

        if self.case.initial_sync && !self.no_sync {
            media.send_sync(self.case.sync_extension).await?;
        }
        if self.case.initial_timing {
            media.send_timing().await?;
        }
        report.stop_stage = "record".to_string();
        println!("  stage=record");
        let mut record = self
            .session
            .record_request(media.streamer.sequence(), media.streamer.timestamp());
        self.mutate(&mut record)?;
        if std::env::var("RAOP_TRACE_RTSP").as_deref() == Ok("1") {
            eprintln!(
                "RAOP control {}",
                airplay2::protocol::raop::redacted_request_summary(&record)
            );
        }
        self.stream.write_all(&record.encode()).await?;
        let outcome = self.await_response(self.timeout).await;
        match outcome {
            WaitResult::Response(response) => {
                report.record_status = Some(response.status.as_u16());
                if !response.is_success() {
                    return Err(ProbeError(format!(
                        "RECORD returned {}",
                        response.status.as_u16()
                    )));
                }
                self.session.process_response(Method::Record, &response)?;
                if self.audio_seconds == 0 {
                    report.stop_stage = "record_acknowledged_without_audio_measurement".to_string();
                }
            }
            WaitResult::Timeout => {
                report.record_timeout = true;
                self.teardown().await;
                clock_monitor.finish(report).await?;
                report.stop_stage = if self.continue_unacked {
                    "unack_record_diagnostic_not_qualified".to_string()
                } else {
                    "record_timeout_without_audio".to_string()
                };
                return Err(ProbeError(
                    "RECORD was not acknowledged; no qualified media was sent".to_string(),
                ));
            }
            WaitResult::Error(error) => return Err(ProbeError(error)),
        }
        clock_monitor.snapshot(report).await?;
        if self.capture_target.is_some()
            && (report.timing_requests == 0
                || report.timing_responses == 0
                || !self.case.initial_timing)
        {
            self.teardown().await;
            clock_monitor.finish(report).await?;
            report.stop_stage = "pre_record_timing_gate_failed".to_string();
            return Err(ProbeError(
                "physical qualification requires serviced initial timing before RECORD".to_string(),
            ));
        }
        // Keep the receive-driven clock worker alive throughout media rather
        // than depending on an infrequent control poll for receiver timing.
        let result = self.play(&mut media, report).await;
        self.teardown().await;
        clock_monitor.finish(report).await?;
        result
    }

    async fn play(&mut self, media: &mut Media, report: &mut CaseReport) -> Result<(), ProbeError> {
        if self.audio_seconds == 0 {
            return Ok(());
        }
        let case_output = self.output.join(&self.case.name);
        let duration = self.audio_seconds + 4;
        let mut child = begin_capture(
            &case_output,
            self.audio_playback,
            self.capture_target.as_deref(),
            duration * 44_100,
        )?;
        let start = std::time::Instant::now();
        let count =
            usize::try_from((u64::from(self.audio_seconds) * 44_100).div_ceil(352)).unwrap_or(0);
        let mut last_sync = std::time::Instant::now();
        let mut injected_delay_ms = 0u64;
        for frame in 0..count {
            let deadline = start
                + Duration::from_millis(
                    u64::try_from(frame).map_err(|error| ProbeError(error.to_string()))? * 8
                        + injected_delay_ms,
                );
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            if self.case.reorder_pair && frame == 16 {
                let later = media.payload(17, false, false)?;
                let earlier = media.payload(16, false, false)?;
                media.audio.send(&later).await?;
                media.audio.send(&earlier).await?;
                report.reordered_frames_sent = true;
                continue;
            }
            if self.case.reorder_pair && frame == 17 {
                continue;
            }
            if (self.case.pause_resume || self.case.flush_resume) && frame == 31 {
                injected_delay_ms += self.exercise_pause_resume(&mut *media, report).await?;
                continue;
            }
            let impaired = self.case.recovery_format != 0;
            let in_recovery_gap = impaired
                && (self.case.recovery_gap_start
                    ..self.case.recovery_gap_start + self.case.recovery_gap_length)
                    .contains(&frame);
            let payload = media.payload(frame, self.case.oversized_payload, in_recovery_gap)?;
            if in_recovery_gap {
                if media.gap_started_at.is_none() {
                    media.gap_started_at = Some(Instant::now());
                }
                report.dropped_audio_frames += 1;
            } else {
                media.audio.send(&payload).await?;
            }
            if self.case.duplicate_frame && frame == 15 {
                media.audio.send(&payload).await?;
                report.duplicate_frames_sent += 1;
            }
            if airplay2::streaming::RaopStreamer::sync_due_since(last_sync, Duration::from_secs(1))
            {
                last_sync = std::time::Instant::now();
                media.send_sync(false).await?;
            }
            media.service_recovery(&self.case, report).await?;
            media.service_clock(report).await?;
        }
        report.audio_frames = count;
        if report.record_timeout {
            return Err(ProbeError(
                "measured media after an unacknowledged RECORD is not a passing qualification case"
                    .to_string(),
            ));
        }
        if self.case.recovery_format != 0 {
            let recovery_wait = Instant::now();
            let deadline = media
                .gap_started_at
                .map_or(recovery_wait, |started| started + RECOVERY_DEADLINE);
            while Instant::now() < deadline {
                media.service_recovery(&self.case, report).await?;
                media.service_clock(report).await?;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            report.recovery_wait_ms = recovery_wait.elapsed().as_millis();
        }
        let drain = u64::from(self.case.start_latency / 44_100).min(2);
        let drain_end = std::time::Instant::now() + Duration::from_secs(drain);
        while std::time::Instant::now() < drain_end {
            media.service_clock(report).await?;
            media.service_recovery(&self.case, report).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(recording) = child.as_mut() {
            let (metric, matched) = complete_capture(
                recording,
                &case_output,
                duration * 44_100,
                self.case.recovery_format != 0,
            )?;
            report.capture_file = Some(case_output.join("line-in.raw").display().to_string());
            report.physical_tone_pass = matched;
            report.recovery_marker_window_start_frame = metric
                .recovery_marker
                .filter(|marker| marker.observed)
                .map(|marker| marker.window_start_frame);
            report.measured = Some(metric);
            if !matched {
                return Err(ProbeError(
                    "line-in did not contain the expected 440/880 Hz stereo tone".to_string(),
                ));
            }
        }
        report.recovery_audio_verified = false;
        let marker_candidate = report
            .measured
            .as_ref()
            .and_then(|metric| metric.recovery_marker)
            .is_some_and(|marker| marker.observed);
        report.recovery_audio_verified = self.case.recovery_format != 0
            && self.case.recovery_format != RECOVERY_OBSERVE
            && report.recovery_responses_sent > 0
            && marker_candidate;
        report.recovery_audio_unqualified = self.case.recovery_format != 0 && marker_candidate;
        report.recovery_outcome = if self.case.recovery_format == 0 {
            "not_applicable"
        } else if report.recovery_requests.is_empty() && report.malformed_recovery_requests > 0 {
            "only_noncanonical_request_lengths_observed"
        } else if report.recovery_requests.is_empty() {
            "no_request_within_deadline"
        } else if self.case.recovery_format == RECOVERY_OBSERVE {
            "requests_observed_without_response"
        } else if report.recovery_responses_sent == 0 {
            "requests_observed_no_buffered_response"
        } else if report.recovery_audio_verified {
            "responses_sent_recovery_marker_observed"
        } else if report.measured.is_none() {
            "responses_sent_without_audio_measurement"
        } else {
            "responses_sent_recovery_marker_not_detected"
        }
        .to_string();
        report.stop_stage = if report.physical_tone_pass {
            "measured_stereo_tone".to_string()
        } else if report.record_timeout {
            "record_timeout_with_audio_measurement".to_string()
        } else if report.measured.is_none() {
            "acknowledged_without_audio_verification".to_string()
        } else {
            "acknowledged_with_audio_measurement".to_string()
        };
        Ok(())
    }

    async fn teardown(&mut self) {
        let mut request = self.session.teardown_request();
        if self.mutate(&mut request).is_err() {
            return;
        }
        if self.stream.write_all(&request.encode()).await.is_ok() {
            let _ = self.await_response(Duration::from_millis(250)).await;
        }
    }
}

struct TimingMonitor {
    task: Option<tokio::task::JoinHandle<Result<(), ProbeError>>>,
    metrics: Arc<Mutex<(usize, usize)>>,
}

impl TimingMonitor {
    fn start(media: &Media) -> Self {
        let metrics = Arc::new(Mutex::new((0, 0)));
        let socket = media.timing.clone();
        let peer = media.clock_peer;
        let allow_peer_port_change = media.allow_clock_peer_port_change;
        let worker_metrics = metrics.clone();
        Self {
            task: Some(tokio::spawn(async move {
                timing_loop(socket, peer, allow_peer_port_change, worker_metrics).await
            })),
            metrics,
        }
    }

    async fn snapshot(&self, report: &mut CaseReport) -> Result<(), ProbeError> {
        let metrics = *self
            .metrics
            .lock()
            .map_err(|error| ProbeError(error.to_string()))?;
        report.timing_requests = metrics.0;
        report.timing_responses = metrics.1;
        Ok(())
    }

    async fn finish(mut self, report: &mut CaseReport) -> Result<(), ProbeError> {
        let task = self.task.take().expect("timing monitor is present");
        task.abort();
        let result = task.await;
        let metrics = *self
            .metrics
            .lock()
            .map_err(|error| ProbeError(error.to_string()))?;
        report.timing_requests = metrics.0;
        report.timing_responses = metrics.1;
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) if error.is_cancelled() => Ok(()),
            Err(error) => Err(ProbeError(format!("timing monitor failed: {error}"))),
        }
    }
}

impl Drop for TimingMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn timing_loop(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    allow_peer_port_change: bool,
    metrics: Arc<Mutex<(usize, usize)>>,
) -> Result<(), ProbeError> {
    loop {
        let mut request = [0u8; 64];
        let (size, source) = if allow_peer_port_change {
            match tokio::time::timeout(Duration::from_millis(20), socket.recv_from(&mut request))
                .await
            {
                Ok(result) => result?,
                Err(_) => continue,
            }
        } else {
            let size =
                match tokio::time::timeout(Duration::from_millis(20), socket.recv(&mut request))
                    .await
                {
                    Ok(result) => result?,
                    Err(_) => continue,
                };
            (size, peer)
        };
        if source.ip() != peer.ip() {
            continue;
        }
        let Some(response) = Media::timing_response(&request[..size]) else {
            continue;
        };
        socket.send_to(&response, source).await?;
        let mut counts = metrics
            .lock()
            .map_err(|error| ProbeError(error.to_string()))?;
        counts.0 += 1;
        counts.1 += 1;
    }
}

struct Media {
    streamer: RaopStreamer,
    encoder: Option<AlacEncoder>,
    pcm: bool,
    pcm_little_endian: bool,
    allow_clock_peer_port_change: bool,
    clock_peer: SocketAddr,
    gap_started_at: Option<Instant>,
    audio: UdpSocket,
    control: UdpSocket,
    timing: Arc<UdpSocket>,
    _transport: airplay2::protocol::raop::RaopTransport,
}

impl Media {
    async fn new(
        runner: &CaseRunner,
        sockets: (UdpSocket, UdpSocket, UdpSocket),
        transport: airplay2::protocol::raop::RaopTransport,
    ) -> Result<Self, ProbeError> {
        let keys = runner
            .session
            .session_keys()
            .cloned()
            .unwrap_or(RaopSessionKeys::generate()?);
        let mut ssrc = runner.session.stream_id();
        if runner.case.wrong_ssrc {
            ssrc = ssrc.wrapping_add(1);
        }
        let mut config = RaopStreamConfig {
            ssrc,
            encrypt: runner.case.profile != CodecProfile::Pcm,
            start_latency: runner.case.start_latency,
            ..Default::default()
        };
        if runner.case.clock_seeded_start {
            config.initial_timestamp = Some(
                ntp_sample_timestamp(
                    airplay2::protocol::rtp::NtpTimestamp::now(),
                    config.sample_rate,
                )
                .wrapping_add(config.start_latency),
            );
            config.initial_sequence = rand::random();
        }
        let (audio, control, timing) = sockets;
        audio
            .connect(SocketAddr::new(runner.media_ip, transport.server_port))
            .await?;
        control
            .connect(SocketAddr::new(runner.media_ip, transport.control_port))
            .await?;
        let clock_peer = SocketAddr::new(runner.media_ip, transport.timing_port);
        if !runner.case.unbound_clock_listener {
            timing.connect(clock_peer).await?;
        }
        Ok(Self {
            streamer: RaopStreamer::new(&keys, config),
            encoder: (runner.case.profile == CodecProfile::Alac)
                .then(|| AlacEncoder::new(&FormatDescription::alac(44_100.0, 352, 2))),
            pcm: runner.case.profile == CodecProfile::Pcm,
            pcm_little_endian: runner.case.pcm_little_endian,
            allow_clock_peer_port_change: runner.case.unbound_clock_listener,
            clock_peer,
            gap_started_at: None,
            audio,
            control,
            timing: Arc::new(timing),
            _transport: transport,
        })
    }

    async fn send_sync(&mut self, extension: bool) -> Result<(), ProbeError> {
        let mut packet = self.streamer.create_sync_packet();
        if !extension {
            packet[0] &= !0x10;
        }
        self.control.send(&packet).await?;
        Ok(())
    }

    async fn send_timing(&mut self) -> Result<(), ProbeError> {
        let request = self.streamer.create_timing_request();
        self.timing.send(&request).await?;
        Ok(())
    }

    fn timing_response(request: &[u8]) -> Option<Vec<u8>> {
        if request.len() != 32 || request[1] & 0x7f != 0x52 {
            return None;
        }
        let mut response = request.to_vec();
        response[0] = 0x80;
        response[1] = 0x80 | 0x53;
        response[4..8].fill(0);
        response[8..16].copy_from_slice(&request[24..32]);
        let now = airplay2::protocol::rtp::NtpTimestamp::now().encode();
        response[16..24].copy_from_slice(&now);
        response[24..32].copy_from_slice(&now);
        Some(response)
    }

    async fn service_clock(&mut self, report: &mut CaseReport) -> Result<(), ProbeError> {
        for _ in 0..8 {
            let mut request = [0u8; 64];
            let (size, source) = if self.allow_clock_peer_port_change {
                match self.timing.try_recv_from(&mut request) {
                    Ok(value) => value,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            } else {
                let size = match self.timing.try_recv(&mut request) {
                    Ok(size) => size,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                };
                (size, self.clock_peer)
            };
            if source.ip() != self.clock_peer.ip() || size < 2 {
                continue;
            }
            if report.timing_requests == 0 {
                println!(
                    "  timing packet type=0x{:02x}, length={size}, source_port={}",
                    request[1],
                    source.port()
                );
            }
            let Some(response) = Self::timing_response(&request[..size]) else {
                continue;
            };
            report.timing_requests += 1;
            self.timing.send_to(&response, source).await?;
            report.timing_responses += 1;
        }
        Ok(())
    }

    async fn service_recovery(
        &mut self,
        case: &FuzzCase,
        report: &mut CaseReport,
    ) -> Result<(), ProbeError> {
        for _ in 0..8 {
            let mut packet = [0u8; 2048];
            let count = match self.control.try_recv(&mut packet) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            };
            if count >= 2 && packet[1] & 0x7f == 0x55 {
                if !matches!(count, 8 | 16) {
                    if count >= 8 {
                        report.malformed_recovery_requests += 1;
                        report.recovery_malformed_request_lengths.push(count);
                        report.recovery_requests.push((
                            u16::from_be_bytes([packet[4], packet[5]]),
                            u16::from_be_bytes([packet[6], packet[7]]),
                        ));
                    }
                    continue;
                }
                let length_words = u16::from_be_bytes([packet[2], packet[3]]);
                if packet[0] >> 6 != 2 || (count == 16 && length_words != 4) {
                    report.malformed_recovery_requests += 1;
                    report.recovery_malformed_request_lengths.push(count);
                    continue;
                }
                // Eight-byte request, or the same common header plus an optional
                // 64-bit NTP timestamp. Count always comes from bytes 6..8.
                let request =
                    airplay2::protocol::rtp::raop::RetransmitRequest::decode(&packet[4..8])
                        .map_err(|error| ProbeError(error.to_string()))?;
                report
                    .recovery_requests
                    .push((request.seq_start, request.count));
                let before = report.recovery_responses_sent;
                if case.recovery_format != 0 && case.recovery_format != RECOVERY_OBSERVE {
                    for response in self
                        .streamer
                        .handle_retransmit(request.seq_start, request.count)
                    {
                        if case.recovery_format == 2 {
                            let suffix: Vec<u8> = response[..4]
                                .iter()
                                .copied()
                                .chain(response[8..].iter().copied())
                                .collect();
                            self.control.send(&suffix).await?;
                        } else {
                            self.control.send(&response).await?;
                        }
                        report.recovery_responses_sent += 1;
                    }
                }
                report
                    .recovery_request_observations
                    .push(RecoveryRequestObservation {
                        first_sequence: request.seq_start,
                        count: request.count,
                        datagram_len: count,
                        control_length_words: length_words,
                        optional_ntp_seconds: (count == 16).then(|| {
                            u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]])
                        }),
                        optional_ntp_fraction: (count == 16).then(|| {
                            u32::from_be_bytes([packet[12], packet[13], packet[14], packet[15]])
                        }),
                        after_gap_ms: self
                            .gap_started_at
                            .map(|started| started.elapsed().as_millis()),
                        responses_sent: report.recovery_responses_sent - before,
                    });
            }
        }
        Ok(())
    }

    fn payload(
        &mut self,
        frame: usize,
        oversized: bool,
        recovery_marker: bool,
    ) -> Result<Bytes, ProbeError> {
        let mut native = Vec::with_capacity(352 * 4);
        for index in 0..352 {
            let t = (frame * 352 + index) as f64 / 44_100.0;
            let left = if recovery_marker {
                (0.35 * f64::from(i16::MAX) * (2.0 * PI * 1321.0 * t).sin()) as i16
            } else {
                (0.25 * f64::from(i16::MAX) * (2.0 * PI * 440.0 * t).sin()) as i16
            };
            let right = if recovery_marker {
                (0.35 * f64::from(i16::MAX) * (2.0 * PI * 1763.0 * t).sin()) as i16
            } else {
                (0.25 * f64::from(i16::MAX) * (2.0 * PI * 880.0 * t).sin()) as i16
            };
            if self.pcm && !self.pcm_little_endian {
                native.extend_from_slice(&left.to_be_bytes());
                native.extend_from_slice(&right.to_be_bytes());
            } else {
                native.extend_from_slice(&left.to_le_bytes());
                native.extend_from_slice(&right.to_le_bytes());
            }
        }
        let payload = if self.pcm {
            native
        } else {
            let mut compressed = vec![0; 4096];
            let input = FormatDescription::pcm::<i16>(44_100.0, 2);
            let size = self.encoder.as_mut().expect("ALAC was initialized").encode(
                &input,
                &native,
                &mut compressed,
            );
            if size == 0 {
                return Err(ProbeError("ALAC encoding failed".to_string()));
            }
            compressed.truncate(size);
            if oversized {
                compressed.resize(5000, 0);
            }
            compressed
        };
        Ok(self.streamer.encode_frame(&payload))
    }
}

fn goertzel(samples: &[u8], channel: usize, frequency: f64) -> f64 {
    let coeff = 2.0 * (2.0 * PI * frequency / 44_100.0).cos();
    let mut s1 = 0.0;
    let mut s2 = 0.0;
    let mut count = 0;
    for frame in samples.chunks_exact(4).skip(2_000) {
        let sample = i16::from_le_bytes([frame[channel * 2], frame[channel * 2 + 1]]);
        let current = f64::from(sample) + coeff * s1 - s2;
        s2 = s1;
        s1 = current;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0) / (count as f64 * count as f64)
}

fn peak(samples: &[u8], channel: usize) -> i32 {
    samples
        .chunks_exact(4)
        .map(|frame| {
            i32::from(i16::from_le_bytes([
                frame[channel * 2],
                frame[channel * 2 + 1],
            ]))
            .abs()
        })
        .max()
        .unwrap_or(0)
}

fn measure_audio(file: &Path, recovery_gap: bool) -> Result<AudioMetric, ProbeError> {
    let data = fs::read(file)?;
    Ok(AudioMetric {
        left_440: goertzel(&data, 0, 440.0),
        left_880: goertzel(&data, 0, 880.0),
        right_440: goertzel(&data, 1, 440.0),
        right_880: goertzel(&data, 1, 880.0),
        left_50: goertzel(&data, 0, 50.0),
        right_50: goertzel(&data, 1, 50.0),
        left_peak: peak(&data, 0),
        right_peak: peak(&data, 1),
        recovery_marker: recovery_gap.then(|| measure_recovery_marker(&data)),
    })
}

fn goertzel_window(samples: &[u8], start_frame: usize, channel: usize, frequency: f64) -> f64 {
    const WINDOW: usize = 352;
    let coefficient = 2.0 * (2.0 * PI * frequency / 44_100.0).cos();
    let (mut s1, mut s2) = (0.0, 0.0);
    for frame in start_frame..start_frame + WINDOW {
        let offset = frame * 4 + channel * 2;
        let sample = i16::from_le_bytes([samples[offset], samples[offset + 1]]);
        let current = f64::from(sample) + coefficient * s1 - s2;
        s2 = s1;
        s1 = current;
    }
    (s1 * s1 + s2 * s2 - coefficient * s1 * s2).max(0.0) / ((WINDOW * WINDOW) as f64)
}

fn update_recovery_marker(
    best: &mut RecoveryMarkerMetric,
    samples: &[u8],
    window_start_frame: usize,
) {
    let left_1321 = goertzel_window(samples, window_start_frame, 0, 1321.0);
    let right_1763 = goertzel_window(samples, window_start_frame, 1, 1763.0);
    let power = left_1321.min(right_1763);
    if power <= best.left_1321.min(best.right_1763) {
        return;
    }
    let left_background_440 = goertzel_window(samples, window_start_frame, 0, 440.0);
    let right_background_880 = goertzel_window(samples, window_start_frame, 1, 880.0);
    let separation =
        (left_1321 / left_background_440.max(1.0)).min(right_1763 / right_background_880.max(1.0));
    *best = RecoveryMarkerMetric {
        observed: false,
        left_1321,
        right_1763,
        left_background_440,
        right_background_880,
        separation,
        window_start_frame,
        ..Default::default()
    };
}

fn measure_recovery_marker(samples: &[u8]) -> RecoveryMarkerMetric {
    const WINDOW: usize = 352;
    if samples.len() < WINDOW * 4 {
        return RecoveryMarkerMetric::default();
    }
    let pcm = samples
        .chunks_exact(4)
        .map(|sample| {
            [
                i16::from_le_bytes([sample[0], sample[1]]),
                i16::from_le_bytes([sample[2], sample[3]]),
            ]
        })
        .collect::<Vec<_>>();
    let reference = (0..WINDOW)
        .map(|index| {
            let t = (16 * WINDOW + index) as f64 / 44_100.0;
            [
                (0.35 * f64::from(i16::MAX) * (2.0 * PI * 1321.0 * t).sin()) as i16,
                (0.35 * f64::from(i16::MAX) * (2.0 * PI * 1763.0 * t).sin()) as i16,
            ]
        })
        .collect::<Vec<_>>();
    let reference_power: [f64; 2] = std::array::from_fn(|channel| {
        reference
            .iter()
            .map(|sample| {
                let value = f64::from(sample[channel]);
                value * value
            })
            .sum()
    });
    let mut best_score = -1.0_f64;
    let mut best = RecoveryMarkerMetric::default();
    for (start, window) in pcm.windows(WINDOW).enumerate() {
        let mut dot = [0.0_f64; 2];
        let mut power = [0.0_f64; 2];
        for (sample, marker) in window.iter().zip(&reference) {
            for channel in 0..2 {
                let value = f64::from(sample[channel]);
                dot[channel] += value * f64::from(marker[channel]);
                power[channel] += value * value;
            }
        }
        let correlations: [f64; 2] = std::array::from_fn(|channel| {
            let denominator = (power[channel] * reference_power[channel]).sqrt();
            if denominator > 1.0 {
                dot[channel] / denominator
            } else {
                0.0
            }
        });
        let score = correlations[0].min(correlations[1]);
        if score > best_score {
            best_score = score;
            update_recovery_marker(&mut best, samples, start);
            best.left_marker_correlation = correlations[0];
            best.right_marker_correlation = correlations[1];
        }
    }
    // Exact waveform correlation, including absolute source phase, prevents a near-synchronous
    // transition in a missing/non-received marker from becoming a successful recovery verdict.
    best.observed = best_score >= 0.95;
    best
}

fn accepted(metric: &AudioMetric) -> bool {
    metric.left_440 > 30.0 * metric.left_880.max(metric.left_50)
        && metric.right_880 > 30.0 * metric.right_440.max(metric.right_50)
}

struct CaptureProcess(std::process::Child);

impl Drop for CaptureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn begin_capture(
    output: &Path,
    enable: bool,
    capture_target: Option<&str>,
    frame_count: u32,
) -> Result<Option<CaptureProcess>, ProbeError> {
    if !enable {
        return Ok(None);
    }
    fs::create_dir_all(output)?;
    let log = fs::File::create(output.join("line-in.log"))?;
    let child = Command::new("pw-record")
        .args([
            "--raw",
            "--format",
            "s16",
            "--rate",
            "44100",
            "--channels",
            "2",
            "--target",
            capture_target.ok_or_else(|| {
                ProbeError(
                    "physical capture needs an explicitly authorized sink monitor or raw analog \
                     line-in source"
                        .into(),
                )
            })?,
            "--sample-count",
        ])
        .arg(frame_count.to_string())
        .arg(output.join("line-in.raw"))
        .stderr(Stdio::from(log))
        .stdout(Stdio::null())
        .spawn()?;
    Ok(Some(CaptureProcess(child)))
}

fn complete_capture(
    child: &mut CaptureProcess,
    output: &Path,
    frame_count: u32,
    recovery_gap: bool,
) -> Result<(AudioMetric, bool), ProbeError> {
    let status = child.0.wait()?;
    let pcm = output.join("line-in.raw");
    let bytes = fs::metadata(&pcm)
        .map_err(|error| ProbeError(format!("line-in capture is missing: {error}")))?
        .len();
    // pw-record 4.6.9 returns 1 on its ordinary completed sample-count exit in
    // this environment. Accept that outcome only for the exact completed PCM
    // frame count; zero/truncated output and every other status remain failures.
    let complete_pw_record = status.code() == Some(1) && bytes == u64::from(frame_count) * 4;
    if !status.success() && !complete_pw_record {
        return Err(ProbeError(format!("line-in recording failed: {status}")));
    }
    if bytes == 0 {
        return Err(ProbeError("line-in capture was empty".to_string()));
    }
    let metric = measure_audio(&pcm, recovery_gap)?;
    println!(
        "  line-in status {status}, measurement {:?}",
        (metric.left_440, metric.right_880)
    );
    // Any shape whose actual playback differs from the input is reported in
    // detail below rather than discarded as a mere nonzero-level result.
    let matches = accepted(&metric);
    Ok((metric, matches))
}

async fn healthy_options(target: SocketAddr, timeout: Duration) -> Result<u16, ProbeError> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(target))
        .await
        .map_err(|_| ProbeError("health connection timeout".to_string()))??;
    stream
        .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: iTunes/12.0 (Macintosh)\r\n\r\n")
        .await?;
    let mut codec = RtspCodec::new();
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(response) = codec.decode()? {
                return Ok(response.status.as_u16());
            }
            let mut bytes = [0u8; 2048];
            let count = stream.read(&mut bytes).await?;
            if count == 0 {
                return Err(ProbeError(
                    "health probe ended before a response".to_string(),
                ));
            }
            codec.feed(&bytes[..count])?;
        }
    })
    .await
    .map_err(|_| ProbeError("health probe timeout".to_string()))?
}

fn initial_case_report(case: &FuzzCase) -> CaseReport {
    CaseReport {
        name: case.name.clone(),
        codec: case.profile,
        stop_stage: "connection".to_string(),
        recovery_response_format: match case.recovery_format {
            0 => "none",
            1 => "full_original",
            2 => "suffix_preserving",
            RECOVERY_OBSERVE => "observe_only",
            _ => "unknown",
        }
        .to_string(),
        recovery_gap_start: (case.recovery_format != 0).then_some(case.recovery_gap_start),
        recovery_gap_length: if case.recovery_format == 0 {
            0
        } else {
            case.recovery_gap_length
        },
        recovery_deadline_ms: if case.recovery_format == 0 {
            0
        } else {
            RECOVERY_DEADLINE.as_millis().try_into().unwrap_or(u64::MAX)
        },
        recovery_outcome: if case.recovery_format == 0 {
            "not_applicable"
        } else {
            "not_completed"
        }
        .to_string(),
        ..Default::default()
    }
}

async fn execute(case: FuzzCase, options: &Options) -> CaseReport {
    let mut report = initial_case_report(&case);
    let start = std::time::Instant::now();
    if case.health_probe {
        if let Err(error) = healthy_options(options.target, options.response_timeout).await {
            report.stop_stage = "preliminary_options_health".to_string();
            report.error = Some(error.0);
            report.elapsed_ms = start.elapsed().as_millis();
            return report;
        }
    }
    // Timeout/connection/encoding failures are evidence too. This initial
    // driver keeps every individual case bounded and produces a report for it.
    match CaseRunner::open(case.clone(), options).await {
        Ok(mut runner) => {
            if let Err(error) = runner.run_negotiation(&mut report).await {
                report.error = Some(error.0);
                if report.stop_stage == "connection" {
                    report.stop_stage = "negotiation".to_string();
                }
            }
        }
        Err(error) => report.error = Some(error.0),
    }
    report.elapsed_ms = start.elapsed().as_millis();
    report
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(target) = args.first() else {
        eprintln!(
            "Usage: raop_fuzz IP:PORT [--negative] [--audio-seconds=N (max 5)] \
             [--continue-unacked] [--max-cases=N] [--media-ip=actual-receiver-ip]"
        );
        return Err("--help requires an explicit endpoint".into());
    };
    let mut options = Options {
        target: target.parse()?,
        response_timeout: Duration::from_millis(500),
        audio_seconds: 0,
        continue_unacked: false,
        negative: false,
        max_cases: 12,
        case_filter: None,
        media_ip: None,
        rsa_public_key: None,
        loopback_surrogate: false,
        no_sync: false,
        capture_target: None,
        output: PathBuf::new(),
    };
    for arg in &args[1..] {
        match arg.as_str() {
            "--local-surrogate" => options.loopback_surrogate = true,
            "--no-sync" => options.no_sync = true,
            "--negative" => options.negative = true,
            "--continue-unacked" => options.continue_unacked = true,
            value => {
                if let Some(value) = value.strip_prefix("--audio-seconds=") {
                    options.audio_seconds = value.parse()?;
                } else if let Some(value) = value.strip_prefix("--rtsp-timeout-ms=") {
                    let timeout = value.parse::<u64>()?;
                    if !(100..=5_000).contains(&timeout) {
                        return Err("--rtsp-timeout-ms must be between 100 and 5000".into());
                    }
                    options.response_timeout = Duration::from_millis(timeout);
                } else if let Some(value) = value.strip_prefix("--media-ip=") {
                    options.media_ip = Some(value.parse()?);
                } else if let Some(value) = value.strip_prefix("--rsa-public-key=") {
                    use rsa::pkcs8::DecodePublicKey;

                    let pem = fs::read_to_string(value)?;
                    options.rsa_public_key = Some(rsa::RsaPublicKey::from_public_key_pem(&pem)?);
                } else if let Some(value) = value.strip_prefix("--capture-target=") {
                    if !capture_target_is_explicit(value) {
                        return Err("--capture-target requires an explicit numeric sink ID \
                                    followed by .monitor, or authorized source 57 / its line-in \
                                    node name"
                            .into());
                    }
                    options.capture_target = Some(value.to_string());
                } else if let Some(value) = value.strip_prefix("--max-cases=") {
                    options.max_cases = value.parse()?;
                } else if let Some(value) = value.strip_prefix("--case=") {
                    options.case_filter = Some(value.to_string());
                } else {
                    return Err(format!("unrecognized argument: {value}").into());
                }
            }
        }
    }
    if options.loopback_surrogate {
        if !options.target.ip().is_loopback()
            || options.media_ip.is_some_and(|ip| !ip.is_loopback())
        {
            return Err("--local-surrogate must use an entirely loopback endpoint".into());
        }
        // Loopback transport checks use the receiver's decoded-sample verdict,
        // never a synthetic physical-line-in or hardware-speaker result.
    } else if options.rsa_public_key.is_some() {
        return Err(
            "a local public-key override requires --local-surrogate and a loopback target".into(),
        );
    }
    if options.loopback_surrogate && options.capture_target.is_some() {
        return Err("--capture-target is physical capture, not a local-surrogate result".into());
    }
    if let Some(mode) = &options.case_filter {
        if mode.starts_with("recovery_") {
            if !(1..=5).contains(&options.audio_seconds) {
                return Err("recovery calibration requires --audio-seconds=1..5".into());
            }
            if !options.loopback_surrogate && options.capture_target.is_none() {
                return Err(
                    "physical recovery requires --capture-target=SINK_ID.monitor or the \
                     explicitly authorized analog line-in source"
                        .into(),
                );
            }
        }
    }
    let mut cases = supported_cases();
    if options.negative {
        cases.extend(negative_cases());
    }
    if let Some(filter) = &options.case_filter {
        cases.retain(|case| case.name == *filter);
    }
    cases.truncate(options.max_cases);
    if cases.is_empty() {
        return Err("no matching fuzz case selected".into());
    }
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_millis()
        .to_string();
    let output_root = if options.audio_seconds > 0 && !options.loopback_surrogate {
        let private = std::env::var_os("RAOP_RECOVERY_PRIVATE_DIR")
            .map(PathBuf::from)
            .ok_or("physical capture requires RAOP_RECOVERY_PRIVATE_DIR outside the repository")?;
        if !private.is_absolute() || private.starts_with(std::env::current_dir()?) {
            return Err(
                "RAOP_RECOVERY_PRIVATE_DIR must be absolute and outside the repository".into(),
            );
        }
        private
    } else {
        PathBuf::from("target").join("raop-fuzz")
    };
    fs::create_dir_all(&output_root)?;
    let output = output_root.join(id);
    fs::create_dir_all(&output)?;
    options.output = output.clone();
    if options.audio_seconds > 5 {
        return Err("--audio-seconds is capped at 5 seconds per case".into());
    }
    if options.max_cases > 50 {
        return Err("--max-cases is capped at 50 for a single bounded run".into());
    }
    let case_count = cases.len();
    let case_budget = Duration::from_secs(u64::from(options.audio_seconds) + 20)
        + options.response_timeout
        + RECOVERY_DEADLINE;
    println!(
        "Bounded runner: {case_count} case(s), {} ms maximum per case, {} ms overall",
        case_budget.as_millis(),
        case_budget.as_millis() * case_count as u128
    );
    let mut reports = Vec::new();
    for case in cases {
        println!("Case {}", case.name);
        // Every preliminary OPTIONS request is an explicit case property:
        // never hide one in a universal readiness probe for bare startup.
        let mut report =
            match tokio::time::timeout(case_budget, execute(case.clone(), &options)).await {
                Ok(report) => report,
                Err(_) => {
                    let mut report = initial_case_report(&case);
                    report.elapsed_ms = case_budget.as_millis();
                    report.stop_stage = "overall_case_deadline".to_string();
                    report.error = Some(format!(
                        "case exceeded its {} ms overall deadline",
                        case_budget.as_millis()
                    ));
                    report
                }
            };
        if report.stop_stage == "connection" && report.error.is_some() {
            report.stop_stage = "negotiation".to_string();
        }
        println!("  {}", serde_json::to_string(&report)?);
        reports.push(report);
    }
    let file = output.join("results.json");
    fs::write(&file, serde_json::to_vec_pretty(&reports)?)?;
    println!("Wrote {file:?}");
    Ok(())
}
