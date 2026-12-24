//! PulseAudio-shaped legacy RAOP TCP transport spike.
//!
//! No device is contacted by tests. The integration test supplies an inert
//! loopback receiver. An explicit numeric address is the only network CLI input;
//! this program does not discover, administer, or reset receivers.
//!
//! `cargo test --test raop_tcp` runs the local qualification.
//! `cargo run --example raop_tcp_probe -- <numeric-ip:port>` is reserved for an
//! explicit parent hardware handoff. It generates one bounded synthetic ALAC
//! frame, sends no commands other than legacy RAOP requests, and logs no keys.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use airplay2::protocol::raop::{RaopRtspSession, RaopSessionState, RaopTcpTransport};
use airplay2::protocol::rtp::raop::RetransmitRequest;
use airplay2::protocol::rtp::raop_timing::{RaopTimingResponse, TimingSync};
use airplay2::protocol::rtp::tcp::{
    PulseRaopSync, frame_raop_audio, pulse_alac_stereo_escape, recover_original_retransmission,
};
use airplay2::protocol::rtp::{NtpTimestamp, RtpPacket};
use airplay2::protocol::rtsp::{RtspCodec, RtspRequest};
use airplay2::streaming::raop_streamer::{RaopStreamConfig, RaopStreamer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Mutex, oneshot, watch};
use tokio::task::JoinHandle;

const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RTSP_RESPONSE: usize = 32 * 1024;
const FIRST_SEQUENCE: u16 = 0x5345;
const FIRST_TIMESTAMP: u32 = 120_000;
const START_LATENCY: u32 = 11_025;
const SAMPLE_RATE: u32 = 44_100;
const SAMPLES_PER_FRAME: usize = 352;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaMode {
    OriginalSingleFrame,
    ToneSeconds(u8),
}

type SharedRtpWriter = Arc<Mutex<Option<TcpStream>>>;

/// Non-sensitive results of one probe. Keys, bodies, and audio never appear here.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    /// Gen 1 hardware compatibility remains unqualified in every route.
    pub qualified_surrogate: bool,
    /// Original RTSP socket's peer.
    pub control_peer: SocketAddr,
    /// Separate audio socket's original peer.
    pub media_peer: SocketAddr,
    /// Original RTSP socket's local endpoint.
    pub control_local: SocketAddr,
    /// Distinct audio socket's local endpoint.
    pub media_local: SocketAddr,
    /// Negotiated audio and independent UDP destinations.
    pub transport: RaopTcpTransport,
    /// Actual initial RTP values used in RECORD and the first audio packet.
    pub first_sequence: u16,
    /// Actual initial timestamp used in RECORD and the first audio packet.
    pub first_timestamp: u32,
    /// Framing bytes describing the first real SDP/key/RTP media path.
    pub first_audio_prefix: [u8; 4],
    /// Complete RTP packet length, including its 12-byte RTP header.
    pub first_rtp_len: usize,
    /// Pulse-style outbound UDP sync length, or zero when no destination was declared.
    pub sync_len: usize,
    /// Number of sync packets sent to a declared UDP control endpoint.
    pub sync_packets_sent: u64,
    /// Actual client-originated UDP timing replies received. This is not a TCP gate.
    pub timing_round_trips: u64,
    /// Total UDP datagrams observed on the diagnostic timing socket.
    pub udp_timing_datagrams: u64,
    /// Valid receiver-originated timing queries answered on their actual source socket.
    pub receiver_timing_queries: u64,
    /// Successful timing replies to those queries (never inferred from polling).
    pub receiver_timing_replies: u64,
    /// Actual datagram source after a successful receiver-only timing reply.
    /// This observed endpoint is never nominated as a timing-request destination.
    pub receiver_timing_peer: Option<SocketAddr>,
    /// On TCP without a returned timing port: `Some(true)` means bounded absence,
    /// not a failed clock or proof that the receiver never initiates timing.
    pub receiver_timing_observation_expired: Option<bool>,
    /// UDP retransmit requests processed independently of RTSP.
    pub control_requests: u64,
    /// UDP-triggered original RTP retransmissions (never the UDP 0x56 wrapper).
    pub retransmissions: u64,
    /// Owned UDP service tasks were joined during intentional cleanup.
    pub udp_tasks_stopped: bool,
    /// Complete encrypted/framed RTP audio writes, without retaining media.
    pub audio_frames: usize,
    /// Exact complete 352-sample blocks generated and written.
    pub audio_samples: usize,
    /// Header metadata of the last written packet (no packet contents).
    pub last_sequence: u16,
    /// Header metadata of the last written packet (no packet contents).
    pub last_timestamp: u32,
    /// Bounded explicit tone request; the default remains a single silence frame.
    pub tone_seconds: Option<u8>,
    /// Client-source wall duration, not receiver-playback or network latency.
    pub audio_elapsed: Duration,
}

pub fn receiver_timing_query(input: &[u8], from: SocketAddr, server_ip: IpAddr) -> bool {
    from.ip() == server_ip
        && input.len() == 32
        && input[0] == 0x80
        && input[1] == 0xd2
        && input[2..4] == [0, 7]
}

struct UdpServices {
    timing_task: JoinHandle<std::io::Result<()>>,
    control_task: JoinHandle<std::io::Result<()>>,
    timing_updates: watch::Sender<u64>,
    receiver_timing_updates: watch::Sender<u64>,
    control_requests: Arc<AtomicU64>,
    udp_timing_datagrams: Arc<AtomicU64>,
    receiver_timing_queries: Arc<AtomicU64>,
    receiver_timing_replies: Arc<AtomicU64>,
    receiver_timing_peer: Arc<Mutex<Option<SocketAddr>>>,
    retransmissions: Arc<AtomicU64>,
    retransmission_updates: watch::Sender<u64>,
    timing_peer: Arc<Mutex<Option<SocketAddr>>>,
    expected_timing: Arc<Mutex<Option<(u16, NtpTimestamp)>>>,
    clock: Arc<Mutex<TimingSync>>,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for UdpServices {
    fn drop(&mut self) {
        self.timing_task.abort();
        self.control_task.abort();
    }
}

impl UdpServices {
    fn new(
        control: Arc<UdpSocket>,
        timing: Arc<UdpSocket>,
        server_ip: IpAddr,
        streamer: Arc<Mutex<RaopStreamer>>,
        media: SharedRtpWriter,
        timing_peer: Arc<Mutex<Option<SocketAddr>>>,
        expected_timing: Arc<Mutex<Option<(u16, NtpTimestamp)>>>,
        clock: Arc<Mutex<TimingSync>>,
    ) -> Self {
        let (timing_updates, _) = watch::channel(0u64);
        let (receiver_timing_updates, _) = watch::channel(0u64);
        let (retransmission_updates, _) = watch::channel(0u64);
        let (stop, mut stopped) = oneshot::channel();
        let requests = Arc::new(AtomicU64::new(0));
        let retransmissions = Arc::new(AtomicU64::new(0));
        let udp_timing_datagrams = Arc::new(AtomicU64::new(0));
        let receiver_timing_queries = Arc::new(AtomicU64::new(0));
        let receiver_timing_replies = Arc::new(AtomicU64::new(0));
        let receiver_timing_peer = Arc::new(Mutex::new(None));
        let timing_task = {
            let timing_updates = timing_updates.clone();
            let receiver_timing_updates = receiver_timing_updates.clone();
            let udp_timing_datagrams = Arc::clone(&udp_timing_datagrams);
            let receiver_timing_queries = Arc::clone(&receiver_timing_queries);
            let receiver_timing_replies = Arc::clone(&receiver_timing_replies);
            let receiver_timing_peer = Arc::clone(&receiver_timing_peer);
            let timing_peer = Arc::clone(&timing_peer);
            let expected_timing = Arc::clone(&expected_timing);
            let clock = Arc::clone(&clock);
            tokio::spawn(async move {
                let mut input = [0u8; 256];
                loop {
                    tokio::select! {
                        _ = &mut stopped => return Ok(()),
                        reply = timing.recv_from(&mut input) => {
                            let (size, from) = reply?;
                            udp_timing_datagrams.fetch_add(1, Ordering::AcqRel);
                            if receiver_timing_query(&input[..size], from, server_ip) {
                                let now = NtpTimestamp::now();
                                // A received datagram is never designated as a
                                // peer for a new request. Only reply to its exact
                                // observed full address, after validating the query.
                                let Ok(reply) = RaopTimingResponse::respond_to(
                                    &input[..size], now, now,
                                ) else {
                                    continue;
                                };
                                timing.send_to(&reply, from).await?;
                                receiver_timing_queries.fetch_add(1, Ordering::AcqRel);
                                let count = receiver_timing_replies.fetch_add(1, Ordering::AcqRel) + 1;
                                *receiver_timing_peer.lock().await = Some(from);
                                receiver_timing_updates.send_replace(count);
                            } else if size == 32 && from.ip() == server_ip {
                                if timing_peer.lock().await.as_ref() != Some(&from) {
                                    continue;
                                }
                                let Some((sequence, reference)) = *expected_timing.lock().await else {
                                    continue;
                                };
                                if input[2..4] != sequence.to_be_bytes()
                                    || input[8..16] != reference.encode()
                                {
                                    continue;
                                }
                                // TimingSync remains responsible for the
                                // actual response decode/clock calculation.
                                clock.lock().await
                                    .process_response(&input[..size])
                                    .map_err(|error| std::io::Error::new(
                                        std::io::ErrorKind::InvalidData, error,
                                    ))?;
                                *expected_timing.lock().await = None;
                                let next = timing_updates.borrow().wrapping_add(1);
                                timing_updates.send_replace(next);
                            }
                        }
                    }
                }
            })
        };
        let control_task = {
            let requests = Arc::clone(&requests);
            let retransmissions = Arc::clone(&retransmissions);
            let updates = retransmission_updates.clone();
            tokio::spawn(async move {
                let mut input = [0u8; 4096];
                loop {
                    let (size, from) = control.recv_from(&mut input).await?;
                    if from.ip() != server_ip
                        || size != 8
                        || input[0] != 0x80
                        || input[1] & 0x7f != 0x55
                    {
                        continue;
                    }
                    let Ok(request) = RetransmitRequest::decode(&input[4..size]) else {
                        continue;
                    };
                    if request.count == 0 {
                        continue;
                    }
                    requests.fetch_add(1, Ordering::AcqRel);
                    let packets = streamer
                        .lock()
                        .await
                        .handle_retransmit(request.seq_start, request.count);
                    let packet_count = packets.len();
                    if packet_count == 0 && media.lock().await.is_some() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "no buffered RTP packet for sequence={}, count={}",
                                request.seq_start, request.count
                            ),
                        ));
                    }
                    for packet in packets {
                        // Strip the UDP recovery wrapper before TCP framing.
                        // Payload type 0x56 is never ordinary TCP audio. Any
                        // actual use on AirPort 105.1 remains unverified.
                        let original =
                            recover_original_retransmission(&packet).map_err(|error| {
                                std::io::Error::new(std::io::ErrorKind::InvalidData, error)
                            })?;
                        let framed = frame_raop_audio(original).map_err(|error| {
                            std::io::Error::new(std::io::ErrorKind::InvalidData, error)
                        })?;
                        // Before RECORD this is deliberately absent: no fake
                        // recording state or early media write is possible.
                        let mut slot = media.lock().await;
                        if let Some(writer) = slot.as_mut() {
                            writer.write_all(&framed).await?;
                            let count = retransmissions.fetch_add(1, Ordering::AcqRel) + 1;
                            updates.send_replace(count);
                        }
                    }
                }
            })
        };
        Self {
            timing_task,
            control_task,
            timing_updates,
            receiver_timing_updates,
            control_requests: requests,
            udp_timing_datagrams,
            receiver_timing_queries,
            receiver_timing_replies,
            receiver_timing_peer,
            retransmissions,
            retransmission_updates,
            timing_peer,
            expected_timing,
            clock,
            stop: Some(stop),
        }
    }

    fn control_count(&self) -> u64 {
        self.control_requests.load(Ordering::Acquire)
    }

    fn retransmission_count(&self) -> u64 {
        self.retransmissions.load(Ordering::Acquire)
    }

    fn timing_count(&self) -> u64 {
        *self.timing_updates.borrow()
    }

    async fn exchange_timing(
        &self,
        socket: &UdpSocket,
        peer: SocketAddr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut updates = self.timing_updates.subscribe();
        let request = self.clock.lock().await.create_request();
        let sequence = u16::from_be_bytes(request[2..4].try_into()?);
        let reference = NtpTimestamp::decode(&request[8..16]);
        *self.timing_peer.lock().await = Some(peer);
        *self.expected_timing.lock().await = Some((sequence, reference));
        let previous = *updates.borrow();
        socket.send_to(&request, peer).await?;
        let result = tokio::time::timeout(IO_TIMEOUT, async {
            while *updates.borrow() == previous {
                updates.changed().await?;
            }
            Ok::<(), watch::error::RecvError>(())
        })
        .await;
        if result.is_err() {
            // A late response after an elapsed request is no longer an
            // acknowledgement and cannot finish the next request.
            *self.expected_timing.lock().await = None;
        }
        result??;
        Ok(())
    }

    async fn inspect_services(&mut self) -> std::io::Result<()> {
        if self.timing_task.is_finished() {
            return match (&mut self.timing_task).await {
                Ok(Ok(())) => Err(std::io::Error::other(
                    "receiver timing service stopped before cleanup",
                )),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(std::io::Error::other(error)),
            };
        }
        if self.control_task.is_finished() {
            return match (&mut self.control_task).await {
                Ok(Ok(())) => Err(std::io::Error::other(
                    "receiver control service stopped before cleanup",
                )),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(std::io::Error::other(error)),
            };
        }
        Ok(())
    }

    /// This is a bounded diagnostic observation, never a clock or RECORD gate.
    /// Absence is an exhausted observation window, not proof of no UDP support.
    async fn observe_receiver_timing(&mut self) -> Result<bool, Box<dyn std::error::Error>> {
        let mut updates = self.receiver_timing_updates.subscribe();
        let deadline = tokio::time::sleep(IO_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            if self.receiver_timing_replies.load(Ordering::Acquire) != 0 {
                return Ok(false);
            }
            tokio::select! {
                () = &mut deadline => {
                    self.inspect_services().await?;
                    return Ok(true);
                }
                changed = updates.changed() => {
                    changed?;
                }
                result = &mut self.timing_task => {
                    match result {
                        Ok(Ok(())) => return Err(std::io::Error::other(
                            "receiver timing service stopped during observation"
                        ).into()),
                        Ok(Err(error)) => return Err(error.into()),
                        Err(error) => return Err(std::io::Error::other(error).into()),
                    }
                }
                result = &mut self.control_task => {
                    match result {
                        Ok(Ok(())) => return Err(std::io::Error::other(
                            "receiver control service stopped during observation"
                        ).into()),
                        Ok(Err(error)) => return Err(error.into()),
                        Err(error) => return Err(std::io::Error::other(error).into()),
                    }
                }
            }
        }
    }

    async fn stop(mut self) -> std::io::Result<()> {
        self.inspect_services().await?;
        self.stop.take();
        self.timing_task.abort();
        self.control_task.abort();
        let _ = (&mut self.timing_task).await;
        let _ = (&mut self.control_task).await;
        Ok(())
    }
}

struct Probe {
    control: TcpStream,
    codec: RtspCodec,
    session: RaopRtspSession,
}

impl Probe {
    async fn new(
        address: SocketAddr,
        session: RaopRtspSession,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let control = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(address)).await??;
        Ok(Self {
            control,
            codec: RtspCodec::new().with_max_size(MAX_RTSP_RESPONSE),
            session: session.with_strict_response_cseq(true),
        })
    }

    async fn request(&mut self, request: RtspRequest) -> Result<(), Box<dyn std::error::Error>> {
        let method = request.method;
        let method_name = method.as_str();
        eprintln!("stage=request method={method_name}");
        tokio::time::timeout(IO_TIMEOUT, self.control.write_all(&request.encode())).await??;
        let response = tokio::time::timeout(IO_TIMEOUT, async {
            loop {
                if let Some(response) = self.codec.decode().map_err(std::io::Error::other)? {
                    return Ok(response);
                }
                let mut bytes = [0u8; 2048];
                let count = self.control.read(&mut bytes).await?;
                if count == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "control closed before a complete RTSP response",
                    ));
                }
                self.codec
                    .feed(&bytes[..count])
                    .map_err(std::io::Error::other)?;
            }
        })
        .await
        .map_err(|elapsed| std::io::Error::other(format!("{method_name} response: {elapsed}")))??;
        eprintln!(
            "stage=response method={method_name} status={:?} cseq={}",
            response.status,
            response.headers.get("CSeq").unwrap_or("absent"),
        );
        self.session
            .process_response(method, &response)
            .map_err(|error| {
                std::io::Error::other(format!("{} was not acknowledged: {error}", method.as_str()))
            })?;
        Ok(())
    }
}

pub fn alac_silence() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut encoder = airplay2::audio::alac_encoder::AlacEncoder::new(
        &airplay2::audio::alac_encoder::FormatDescription::alac(44_100.0, 352, 2),
    );
    let pcm = vec![0u8; 352 * 4];
    let mut encoded = vec![0u8; 4096];
    let count = encoder.encode(
        &airplay2::audio::alac_encoder::FormatDescription::pcm::<i16>(44_100.0, 2),
        &pcm,
        &mut encoded,
    );
    encoded.truncate(count);
    Ok(encoded)
}

/// Checked one-to-five-second source: only whole 352-sample stereo ALAC blocks.
/// It is generated on demand, not receiver playback verification.
pub struct ToneSource {
    next_frame: usize,
    packet_count: usize,
}

impl ToneSource {
    pub fn new(seconds: u8) -> Result<Self, Box<dyn std::error::Error>> {
        if !(1..=5).contains(&seconds) {
            return Err("--tone-seconds=N requires N from 1 through 5".into());
        }
        Ok(Self {
            next_frame: 0,
            packet_count: usize::from(seconds) * SAMPLE_RATE as usize / SAMPLES_PER_FRAME,
        })
    }

    #[must_use]
    pub fn packet_count(&self) -> usize {
        self.packet_count
    }

    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
        if self.next_frame == self.packet_count {
            return Ok(None);
        }
        let pcm = stereo_tone_pcm(self.next_frame)?;
        let frame = pulse_alac_stereo_escape(&pcm)?;
        self.next_frame += 1;
        Ok(Some(frame))
    }
}

/// 440 Hz left and 880 Hz right, matching the validated example-generator PCM.
pub fn stereo_tone_pcm(frame: usize) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let first_index = frame
        .checked_mul(SAMPLES_PER_FRAME)
        .ok_or("stereo sample offset overflow")?;
    let mut pcm = Vec::with_capacity(SAMPLES_PER_FRAME * 4);
    for index in 0..SAMPLES_PER_FRAME {
        let index = first_index
            .checked_add(index)
            .ok_or("stereo sample index overflow")?;
        let time = index as f64 / f64::from(SAMPLE_RATE);
        let left =
            (0.25 * f64::from(i16::MAX) * (std::f64::consts::TAU * 440.0 * time).sin()) as i16;
        let right =
            (0.25 * f64::from(i16::MAX) * (std::f64::consts::TAU * 880.0 * time).sin()) as i16;
        pcm.extend_from_slice(&left.to_le_bytes());
        pcm.extend_from_slice(&right.to_le_bytes());
    }
    Ok(pcm)
}

pub fn parse_tone_seconds_arg(argument: Option<&str>) -> Result<Option<u8>, &'static str> {
    let Some(argument) = argument else {
        return Ok(None);
    };
    let seconds = argument
        .strip_prefix("--tone-seconds=")
        .ok_or("only --tone-seconds=N is supported")?
        .parse::<u8>()
        .map_err(|_| "--tone-seconds=N requires an integer from 1 through 5")?;
    ToneSource::new(seconds)
        .map(|_| Some(seconds))
        .map_err(|_| "--tone-seconds=N requires N from 1 through 5")
}

/// Run a bounded generated-tone source. No default behavior is changed.
pub async fn probe_tone(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    seconds: u8,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    // Validate the source before opening control, media, or UDP sockets.
    let _ = ToneSource::new(seconds)?;
    probe_inner(
        address,
        rsa_public_key,
        false,
        None,
        MediaMode::ToneSeconds(seconds),
    )
    .await
}

/// Run the real SDP/key, RTSP, separate-TCP-socket, and optional UDP roles.
///
/// This is not a production transport and has no discovery/fallback/alternate
/// target logic. One synthetic frame is sent only after RECORD is acknowledged.
/// Missing returned UDP ports are not failures and are never replaced by defaults.
/// Pulse's normal TCP path does not originate UDP clock/sync/retransmissions;
/// this spike additionally offers an explicitly diagnostic receive-only service.
pub async fn probe(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    probe_with_retransmission_handshake(address, rsa_public_key, false).await
}

/// The inert integration test additionally waits for its explicitly requested
/// UDP-triggered recovery of original RTP before teardown. Generic probing does
/// not synthesize or assume any receiver retransmission request.
pub async fn probe_with_retransmission_handshake(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    await_retransmission: bool,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    probe_inner(
        address,
        rsa_public_key,
        await_retransmission,
        None,
        MediaMode::OriginalSingleFrame,
    )
    .await
}

#[cfg(test)]
/// Test-only explicit attachment of a mock UDP clock source. The source port is
/// chosen by the test, never exposed in SETUP or learned from SETUP defaults.
pub async fn probe_with_mock_clock_endpoint(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    timing_ready: oneshot::Sender<SocketAddr>,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    probe_inner(
        address,
        rsa_public_key,
        false,
        Some(timing_ready),
        MediaMode::OriginalSingleFrame,
    )
    .await
}

#[cfg(test)]
/// Test-only attachment of a fixed mock clock source for the bounded tone.
pub async fn probe_tone_with_mock_clock_endpoint(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    seconds: u8,
    timing_ready: oneshot::Sender<SocketAddr>,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    let _ = ToneSource::new(seconds)?;
    probe_inner(
        address,
        rsa_public_key,
        false,
        Some(timing_ready),
        MediaMode::ToneSeconds(seconds),
    )
    .await
}

async fn probe_inner(
    address: SocketAddr,
    rsa_public_key: Option<rsa::RsaPublicKey>,
    await_retransmission: bool,
    _timing_ready: Option<oneshot::Sender<SocketAddr>>,
    media_mode: MediaMode,
) -> Result<ProbeReport, Box<dyn std::error::Error>> {
    let mut session = RaopRtspSession::new(&address.ip().to_string(), address.port());
    if let Some(key) = rsa_public_key {
        session = session.with_rsa_public_key(key);
    }
    let mut probe = Probe::new(address, session).await?;
    let control_local = probe.control.local_addr()?;

    let request = probe.session.options_request();
    probe.request(request).await?;
    let sdp = probe
        .session
        .prepare_announce_for_client(&control_local.ip().to_string())?;
    if !sdp.contains("m=audio 0 RTP/AVP 96") || sdp.contains("m=audio 0 RTP/AVP/TCP") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "real SDP did not preserve the RTP/AVP namespace",
        )
        .into());
    }
    let request = probe.session.announce_request(&sdp);
    probe.request(request).await?;
    let streamer = {
        let keys = probe.session.session_keys().ok_or_else(|| {
            std::io::Error::other("real ANNOUNCE did not generate the required RSA/AES session")
        })?;
        Arc::new(Mutex::new(RaopStreamer::new(
            keys,
            RaopStreamConfig {
                initial_sequence: FIRST_SEQUENCE,
                initial_timestamp: Some(FIRST_TIMESTAMP),
                start_latency: START_LATENCY,
                ssrc: probe.session.stream_id(),
                ..RaopStreamConfig::default()
            },
        )))
    };
    let first_sequence = streamer.lock().await.sequence();
    let first_timestamp = streamer.lock().await.timestamp();

    let control = Arc::new(UdpSocket::bind((control_local.ip(), 0)).await?);
    let timing = Arc::new(UdpSocket::bind((control_local.ip(), 0)).await?);
    #[cfg(test)]
    if let Some(ready) = _timing_ready {
        // Test-only direct attachment: this is not an RTSP parameter nor a
        // destination learned by observing any unrelated packet.
        let _ = ready.send(timing.local_addr()?);
    }
    let media_for_control: SharedRtpWriter = Arc::new(Mutex::new(None));
    let timing_peer = Arc::new(Mutex::new(None));
    let expected_timing = Arc::new(Mutex::new(None));
    let clock = Arc::new(Mutex::new(TimingSync::new()));
    let mut udp = UdpServices::new(
        Arc::clone(&control),
        Arc::clone(&timing),
        address.ip(),
        Arc::clone(&streamer),
        Arc::clone(&media_for_control),
        Arc::clone(&timing_peer),
        Arc::clone(&expected_timing),
        Arc::clone(&clock),
    );

    // TCP SETUP deliberately offers the Pulse header itself, not UDP parameters
    // or a fabricated profile/control/timing response.
    let setup = probe
        .session
        .setup_tcp_request(control.local_addr()?.port(), timing.local_addr()?.port());
    probe.request(setup).await?;
    let transport = probe.session.tcp_transport().cloned().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "TCP was not selected; UDP fallback is forbidden in this probe",
        )
    })?;
    // These values are returned negotiation, not source-port guesses or
    // remembered defaults. Absence on TCP is intentionally valid.
    let control_address = transport
        .control_port
        .map(|port| SocketAddr::new(address.ip(), port));
    let timing_address = transport
        .timing_port
        .map(|port| SocketAddr::new(address.ip(), port));

    eprintln!(
        "stage=setup_transport audio=TCP server_port={} control_port={} timing_port={} \
         interleaved={:?}",
        transport.server_port,
        transport
            .control_port
            .map_or_else(|| "omitted".to_owned(), |port| port.to_string()),
        transport
            .timing_port
            .map_or_else(|| "omitted".to_owned(), |port| port.to_string()),
        transport.interleaved,
    );
    // The Pulse route uses a fresh outgoing connection to the negotiated port,
    // retaining the original RTSP stream. No audio write occurs here yet.
    eprintln!("stage=audio_socket_connect");
    let media = tokio::time::timeout(
        IO_TIMEOUT,
        TcpStream::connect(SocketAddr::new(address.ip(), transport.server_port)),
    )
    .await
    .map_err(|error| std::io::Error::other(format!("audio socket connect timeout: {error}")))?
    .map_err(|error| std::io::Error::other(format!("audio socket connect: {error}")))?;
    eprintln!("stage=audio_socket_connected distinct_from_control=true");
    let media_local = media.local_addr()?;

    // A declared clock endpoint keeps the named legacy UDP-control extension
    // alive across RECORD and media. No declared endpoint means no outgoing
    // timing request and no countdown that gates this normal TCP route.
    if let Some(timing_address) = timing_address {
        udp.exchange_timing(&timing, timing_address).await?;
    }

    let record = probe
        .session
        .record_request(first_sequence, first_timestamp);
    probe.request(record).await?;
    if probe.session.state() != RaopSessionState::Recording {
        return Err(std::io::Error::other("RECORD did not enter Recording state").into());
    }
    if let Some(timing_address) = timing_address {
        udp.exchange_timing(&timing, timing_address).await?;
    }
    *media_for_control.lock().await = Some(media);

    let sync = control_address.map(|_| {
        PulseRaopSync {
            first: true,
            extended_sequence: u32::from(first_sequence),
            next_rtp_timestamp: first_timestamp,
            ntp_time: NtpTimestamp::now(),
            latency_seconds: 0,
            latency_fraction: 0,
        }
        .encode()
    });
    if let (Some(sync), Some(control_address)) = (&sync, control_address) {
        control.send_to(sync, control_address).await?;
    }
    let sync_len = sync.as_ref().map_or(0, |packet| packet.len());
    let sync_packets_sent = u64::from(sync.is_some());

    let mut tone_source = match media_mode {
        MediaMode::ToneSeconds(seconds) => Some(ToneSource::new(seconds)?),
        MediaMode::OriginalSingleFrame => None,
    };
    let packet_count = tone_source.as_ref().map_or(1, ToneSource::packet_count);
    let audio_started = tokio::time::Instant::now();
    let mut first_audio_prefix = None;
    let mut first_rtp_len = None;
    let mut last_packet_metadata = None;
    for packet_index in 0..packet_count {
        if tone_source.is_some() {
            udp.inspect_services().await?;
            let delay = Duration::from_nanos(
                (packet_index as u64 * SAMPLES_PER_FRAME as u64 * 1_000_000_000)
                    / u64::from(SAMPLE_RATE),
            );
            tokio::time::sleep_until(audio_started + delay).await;
        }
        let encoded = match tone_source.as_mut() {
            Some(source) => source
                .next_frame()?
                .ok_or("bounded stereo tone ended at an unexpected frame")?,
            None => {
                debug_assert_eq!(packet_index, 0);
                alac_silence()?
            }
        };
        let expected_sequence = first_sequence.wrapping_add(packet_index as u16);
        let expected_timestamp = first_timestamp + (packet_index * SAMPLES_PER_FRAME) as u32;
        let packet = streamer.lock().await.encode_frame(&encoded);
        let decoded = RtpPacket::decode(&packet)?;
        assert_eq!(decoded.header.sequence, expected_sequence);
        assert_eq!(decoded.header.timestamp, expected_timestamp);
        let framed = frame_raop_audio(&packet)?;
        if packet_index == 0 {
            first_audio_prefix = Some(framed[..4].try_into()?);
            first_rtp_len = Some(packet.len());
        }
        last_packet_metadata = Some((decoded.header.sequence, decoded.header.timestamp));
        media_for_control
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| std::io::Error::other("audio socket missing after RECORD"))?
            .write_all(&framed)
            .await?;
    }
    if let Some(source) = tone_source.as_mut() {
        assert!(source.next_frame().unwrap().is_none());
    }
    let audio_elapsed = audio_started.elapsed();
    let first_audio_prefix: [u8; 4] =
        first_audio_prefix.ok_or("bounded source produced no first packet")?;
    let first_rtp_len = first_rtp_len.ok_or("bounded source produced no first packet length")?;
    let (last_sequence, last_timestamp) =
        last_packet_metadata.ok_or("bounded source produced no last packet")?;
    eprintln!(
        "stage=audio_frames_written count={packet_count} samples={} \
         first_sequence={first_sequence} last_sequence={last_sequence} \
         first_timestamp={first_timestamp} last_timestamp={last_timestamp} \
         first_rtp_len={first_rtp_len} prefix={:02x}{:02x}{:02x}{:02x}",
        packet_count * SAMPLES_PER_FRAME,
        first_audio_prefix[0],
        first_audio_prefix[1],
        first_audio_prefix[2],
        first_audio_prefix[3],
    );

    if await_retransmission {
        let mut updates = udp.retransmission_updates.subscribe();
        tokio::select! {
            result = &mut udp.control_task => {
                result.map_err(std::io::Error::other)??;
                return Err(std::io::Error::other(
                    "UDP control service stopped before its retransmission")
                        .into(),
                );
            }
            result = tokio::time::timeout(IO_TIMEOUT, async {
                while *updates.borrow() == 0 {
                    updates.changed().await?;
                }
                Ok::<_, watch::error::RecvError>(())
            }) => {
                result.map_err(|elapsed| {
                    let writer_present = media_for_control.try_lock().map(|slot| slot.is_some()).unwrap_or(true);
                    std::io::Error::other(format!(
                        "retransmission wait {elapsed}; UDP requests={}, retransmissions={}, media writer={writer_present}",
                        udp.control_count(),
                        udp.retransmission_count(),
                    ))
                })??;
            }
        }
    }

    // This optional receiver-only diagnostic is deliberately after RECORD/audio.
    // It times out with an absence observation, not a transport failure or
    // permission to infer an endpoint or invent a successful clock exchange.
    let receiver_timing_observation_expired = if transport.timing_port.is_none() {
        let expired = udp.observe_receiver_timing().await?;
        eprintln!(
            "stage=receiver_clock_observation elapsed={expired} timing_datagrams={} \
             valid_queries={} valid_replies={} sender_clock_exchanges={}",
            udp.udp_timing_datagrams.load(Ordering::Acquire),
            udp.receiver_timing_queries.load(Ordering::Acquire),
            udp.receiver_timing_replies.load(Ordering::Acquire),
            udp.timing_count(),
        );
        Some(expired)
    } else {
        None
    };
    udp.inspect_services().await?;

    // Keep RTSP and UDP services alive through the first media write; teardown
    // is the last control operation before the owned sockets are dropped.
    let request = probe.session.teardown_request();
    probe.request(request).await?;
    let receiver_timing_peer = *udp.receiver_timing_peer.lock().await;
    let mut report = ProbeReport {
        qualified_surrogate: false,
        control_peer: probe.control.peer_addr()?,
        media_peer: SocketAddr::new(address.ip(), transport.server_port),
        control_local,
        media_local,
        transport,
        first_sequence,
        first_timestamp,
        first_audio_prefix,
        first_rtp_len,
        sync_len,
        sync_packets_sent,
        timing_round_trips: udp.timing_count(),
        udp_timing_datagrams: udp.udp_timing_datagrams.load(Ordering::Acquire),
        receiver_timing_queries: udp.receiver_timing_queries.load(Ordering::Acquire),
        receiver_timing_replies: udp.receiver_timing_replies.load(Ordering::Acquire),
        receiver_timing_peer,
        receiver_timing_observation_expired,
        control_requests: udp.control_count(),
        retransmissions: udp.retransmission_count(),
        udp_tasks_stopped: false,
        audio_frames: packet_count,
        audio_samples: packet_count * SAMPLES_PER_FRAME,
        last_sequence,
        last_timestamp,
        tone_seconds: match media_mode {
            MediaMode::OriginalSingleFrame => None,
            MediaMode::ToneSeconds(seconds) => Some(seconds),
        },
        audio_elapsed,
    };
    udp.stop().await?;
    report.udp_tasks_stopped = true;
    Ok(report)
}

#[allow(
    dead_code,
    reason = "the inert integration test reuses only probe() and fixture data"
)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let address = arguments
        .next()
        .ok_or(
            "usage: raop_tcp_probe <numeric-ip:port> [--tone-seconds=N]; requires explicit parent \
             hardware handoff",
        )?
        .parse::<SocketAddr>()?;
    let tone_seconds = parse_tone_seconds_arg(arguments.next().as_deref())?;
    if arguments.next().is_some() {
        return Err("usage: raop_tcp_probe <numeric-ip:port> [--tone-seconds=N]".into());
    }
    let report = if let Some(seconds) = tone_seconds {
        probe_tone(address, None, seconds).await?
    } else {
        probe(address, None).await?
    };
    println!(
        "TCP spike completed; qualified_surrogate={} control={} media={} transport={:?} UDP \
         timing replies={} receiver UDP timing queries/replies={}/{} query-window-expired={:?} \
         sync packets={} UDP control requests={} retransmissions={} RTP sequence={} timestamp={} \
         UDP cleanup={} tone_seconds={:?} audio frames={} samples={} last sequence={} last \
         timestamp={} source elapsed={:?}",
        report.qualified_surrogate,
        report.control_peer,
        report.media_peer,
        report.transport,
        report.timing_round_trips,
        report.receiver_timing_queries,
        report.receiver_timing_replies,
        report.receiver_timing_observation_expired,
        report.sync_packets_sent,
        report.control_requests,
        report.retransmissions,
        report.first_sequence,
        report.first_timestamp,
        report.udp_tasks_stopped,
        report.tone_seconds,
        report.audio_frames,
        report.audio_samples,
        report.last_sequence,
        report.last_timestamp,
        report.audio_elapsed,
    );
    Ok(())
}
