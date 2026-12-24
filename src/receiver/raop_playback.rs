//! Live RAOP receive/reorder/decode processing for one negotiated session.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;

use crate::net::AsyncReadExt;
use crate::receiver::ap2::Ap2AudioDecoder;
use crate::receiver::control_receiver::SyncPacket;
use crate::receiver::events::ReceiverEvent;
use crate::receiver::playback_timing::PlaybackTiming;
use crate::receiver::receiver_manager::{ReceiverConfig, ReceiverManager, ReceiverPacket};
use crate::receiver::reorder::RealtimeReorderBuffer;
use crate::receiver::rtp_receiver::AudioPacket;
use crate::receiver::session::{AudioCodec, StreamParameters};
use crate::receiver::timing::{Gen1Clock, run_clock_service};

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Owns the live UDP receive/reorder/decode and timing tasks for one session.
pub(crate) struct RaopPlayback {
    task: Option<JoinHandle<()>>,
    paused: Arc<AtomicBool>,
    flush_epoch: Arc<AtomicU64>,
    /// Gen 1 UDP only: RECORD in, clock ready out.
    record_clock: Option<(watch::Sender<bool>, watch::Receiver<bool>)>,
}

impl RaopPlayback {
    pub(crate) fn start(
        audio_socket: Arc<UdpSocket>,
        control_socket: Arc<UdpSocket>,
        timing_socket: Arc<UdpSocket>,
        params: StreamParameters,
        event_tx: broadcast::Sender<ReceiverEvent>,
        clock_peer: Option<std::net::SocketAddr>,
        control_peer: Option<std::net::SocketAddr>,
    ) -> Self {
        let (record_tx, record_rx) = watch::channel(false);
        let (synced_tx, synced_rx) = watch::channel(false);
        let timing = RaopTimingMode {
            clock: clock_peer.map(|peer| Gen1Clock {
                peer,
                record: record_rx,
                synced: synced_tx,
            }),
            single_sequence_requests: clock_peer.is_some(),
            control_peer,
        };
        let record_clock = clock_peer.map(|_| (record_tx, synced_rx));
        let paused = Arc::new(AtomicBool::new(clock_peer.is_some()));
        let flush_epoch = Arc::new(AtomicU64::new(0));
        let task = tokio::spawn(run_raop_playback(
            audio_socket,
            control_socket,
            timing_socket,
            params,
            event_tx,
            paused.clone(),
            flush_epoch.clone(),
            timing,
        ));
        Self {
            task: Some(task),
            paused,
            flush_epoch,
            record_clock,
        }
    }

    pub(crate) fn start_tcp(
        setup: super::raop_tcp::RaopTcpSetup,
        params: StreamParameters,
        event_tx: broadcast::Sender<ReceiverEvent>,
    ) -> std::io::Result<Self> {
        if params.codec != AudioCodec::Alac
            || params.aes_key.is_some() != params.aes_iv.is_some()
            || params.sample_rate != 44_100
            || params.bits_per_sample != 16
            || params.channels != 2
            || params.frames_per_packet != 352
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "gen1 TCP spike requires negotiated ALAC stereo 16-bit/44.1kHz/352 samples",
            ));
        }
        let paused = Arc::new(AtomicBool::new(true));
        let flush_epoch = Arc::new(AtomicU64::new(0));
        let task = tokio::spawn(run_raop_tcp_playback(
            setup,
            params,
            event_tx,
            paused.clone(),
            flush_epoch.clone(),
        ));
        Ok(Self {
            task: Some(task),
            paused,
            flush_epoch,
            record_clock: None,
        })
    }

    /// Tell the clock that RECORD arrived; the result resolves once it is running.
    pub(crate) fn record(&self) -> Option<watch::Receiver<bool>> {
        self.record_clock.as_ref().map(|(record, synced)| {
            record.send_replace(true);
            synced.clone()
        })
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub(crate) fn flush(&self) {
        self.flush_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) async fn stop(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    tracing::warn!(%error, "RAOP playback task failed during shutdown");
                }
            }
        }
    }
}

impl Drop for RaopPlayback {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Apply a native RTP/NTP reference and publish bounded ordered decoded audio.
fn schedule(timing: &mut PlaybackTiming, pending: &mut Option<SyncPacket>, packet: &AudioPacket) {
    if let Some(sync) = pending.take() {
        timing.update_from_sync(&sync);
    }
    tracing::debug!(
        sequence = packet.sequence,
        timestamp = packet.timestamp,
        "validated TCP audio packet"
    );
}

fn drain(
    ordered: Vec<AudioPacket>,
    decoder: &mut Ap2AudioDecoder,
    params: &StreamParameters,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    publish: bool,
) {
    if publish {
        decode_packets(decoder, params, event_tx, ordered);
    }
}

/// Gen 1 active timing selects singleton wrappers; generic UDP keeps grouped form.
struct RaopTimingMode {
    clock: Option<Gen1Clock>,
    single_sequence_requests: bool,
    control_peer: Option<std::net::SocketAddr>,
}

fn single_sequence_requests(ranges: &[(u16, u16)]) -> Vec<(u16, u16)> {
    ranges
        .iter()
        .take(4)
        .flat_map(|&(first, count)| {
            (0..count.min(64)).map(move |offset| (first.wrapping_add(offset), 1))
        })
        .take(64)
        .collect()
}

const GEN1_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(15);
const GEN1_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const GEN1_RETRY_LIFETIME: std::time::Duration = std::time::Duration::from_millis(1200);
const GEN1_MAX_OUTSTANDING: usize = 64;

struct Gen1Outstanding {
    sequence: u16,
    first_seen: std::time::Instant,
    last_requested: Option<std::time::Instant>,
}

/// Retries remain outstanding independently of playback concealment. Receipt
/// cancels only the matching sequence; concealment never proves receipt.
#[derive(Default)]
struct Gen1RecoveryState {
    outstanding: Vec<Gen1Outstanding>,
}

impl Gen1RecoveryState {
    fn clear(&mut self) {
        self.outstanding.clear();
    }

    fn received(&mut self, sequence: u16) {
        self.outstanding.retain(|entry| entry.sequence != sequence);
    }

    fn observe(&mut self, ranges: &[(u16, u16)], now: std::time::Instant) {
        self.outstanding
            .retain(|entry| now.duration_since(entry.first_seen) < GEN1_RETRY_LIFETIME);
        for (sequence, _) in single_sequence_requests(ranges) {
            if self
                .outstanding
                .iter()
                .any(|entry| entry.sequence == sequence)
            {
                continue;
            }
            if self.outstanding.len() >= GEN1_MAX_OUTSTANDING {
                break;
            }
            self.outstanding.push(Gen1Outstanding {
                sequence,
                first_seen: now,
                last_requested: None,
            });
        }
    }

    fn due(&self, now: std::time::Instant) -> Vec<(u16, u16)> {
        self.outstanding
            .iter()
            .filter(|entry| {
                let age = now.duration_since(entry.first_seen);
                age >= GEN1_RETRY_DELAY
                    && age < GEN1_RETRY_LIFETIME
                    && entry
                        .last_requested
                        .is_none_or(|previous| now.duration_since(previous) >= GEN1_RETRY_INTERVAL)
            })
            .take(GEN1_MAX_OUTSTANDING)
            .map(|entry| (entry.sequence, 1))
            .collect()
    }

    fn mark_requested(&mut self, requests: &[(u16, u16)], now: std::time::Instant) {
        for &(sequence, _) in requests {
            if let Some(entry) = self
                .outstanding
                .iter_mut()
                .find(|entry| entry.sequence == sequence)
            {
                entry.last_requested = Some(now);
            }
        }
    }
}

async fn service_gen1_recovery(
    receiver: &mut ReceiverManager,
    recovery: &mut Gen1RecoveryState,
    ranges: &[(u16, u16)],
) {
    let now = std::time::Instant::now();
    recovery.observe(ranges, now);
    let requests = recovery.due(now);
    if requests.is_empty() {
        return;
    }
    tracing::debug!(
        paused = false,
        missing = ?requests,
        "RAOP gen1 recovery retry"
    );
    for batch in requests.chunks(4) {
        receiver.request_missing(batch).await;
    }
    recovery.mark_requested(&requests, std::time::Instant::now());
}

fn new_raop_decoder(params: &StreamParameters) -> Ap2AudioDecoder {
    let codec_id = match params.codec {
        AudioCodec::Pcm => 1,
        AudioCodec::Alac => 2,
        AudioCodec::AacLc => 4,
        AudioCodec::AacEld => 8,
    };
    Ap2AudioDecoder::new(
        codec_id,
        params.sample_rate,
        params.bits_per_sample,
        params.frames_per_packet,
        None,
    )
}

async fn run_raop_playback(
    audio_socket: Arc<UdpSocket>,
    control_socket: Arc<UdpSocket>,
    timing_socket: Arc<UdpSocket>,
    params: StreamParameters,
    event_tx: broadcast::Sender<ReceiverEvent>,
    paused: Arc<AtomicBool>,
    flush_epoch: Arc<AtomicU64>,
    timing: RaopTimingMode,
) {
    let clock = timing.clock;
    let _timing_task = AbortOnDrop(tokio::spawn(async move {
        if let Err(error) = run_clock_service(timing_socket, clock).await {
            tracing::warn!(%error, "RAOP timing listener failed");
        }
    }));
    let mut receiver = ReceiverManager::start(
        &audio_socket,
        &control_socket,
        &params.clone(),
        ReceiverConfig::default(),
    );
    if let Some(peer) = timing.control_peer {
        receiver.expect_control_peer(peer);
    }
    let mut decoder = new_raop_decoder(&params);
    let mut reorder = RealtimeReorderBuffer::new(32);
    let mut last_flush = flush_epoch.load(Ordering::Acquire);
    let mut gap_timer = tokio::time::interval(std::time::Duration::from_millis(10));
    let mut unresolved_gap_since: Option<std::time::Instant> = None;
    let mut last_gap_request: Option<std::time::Instant> = None;
    let mut gen1_recovery = Gen1RecoveryState::default();

    loop {
        tokio::select! {
            event = receiver.recv() => {
                let Some(event) = event else { break; };
                if update_epoch(&mut reorder, &paused, &flush_epoch, &mut last_flush) {
                    gen1_recovery.clear();
                    unresolved_gap_since = None;
                    last_gap_request = None;
                }
                match event {
                    ReceiverPacket::Audio(packet) if !paused.load(Ordering::Relaxed) => {
                        // This is a no-op for generic playback, which never populates the state.
                        gen1_recovery.received(packet.sequence);
                        let ordered = reorder.push(packet.sequence, packet);
                        if !reorder.missing_ranges().is_empty() && unresolved_gap_since.is_none() {
                            unresolved_gap_since = Some(std::time::Instant::now());
                        }

                        decode_packets(&mut decoder, &params, &event_tx, ordered);
                    }
                    ReceiverPacket::Audio(_) => {}
                    ReceiverPacket::Recovered(packet) => {
                        gen1_recovery.received(packet.sequence);
                        let ordered = reorder.push(packet.sequence, packet);
                        decode_packets(&mut decoder, &params, &event_tx, ordered);
                    }
                    ReceiverPacket::Control(event) => {
                        tracing::trace!(?event, "RAOP control event");
                    }
                }
            }
            _ = gap_timer.tick() => {
                if update_epoch(&mut reorder, &paused, &flush_epoch, &mut last_flush) {
                    gen1_recovery.clear();
                    unresolved_gap_since = None;
                    last_gap_request = None;
                }
                let ranges = reorder.missing_ranges();
                if timing.single_sequence_requests && !paused.load(Ordering::Relaxed) {
                    service_gen1_recovery(&mut receiver, &mut gen1_recovery, &ranges).await;
                } else if timing.single_sequence_requests {
                    gen1_recovery.clear();
                }
                if paused.load(Ordering::Relaxed) || ranges.is_empty() {
                    unresolved_gap_since = None;
                    last_gap_request = None;
                    continue;
                }
                let age = unresolved_gap_since
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed();
                if !timing.single_sequence_requests
                    && age >= std::time::Duration::from_millis(15)
                    && age < std::time::Duration::from_millis(100)
                    && last_gap_request.is_none_or(|previous| {
                        previous.elapsed() >= std::time::Duration::from_millis(30)
                    })
                {
                    tracing::debug!(
                        paused = paused.load(Ordering::Relaxed),
                        pending = !reorder.is_empty(),
                        missing = ?ranges,
                        "RAOP recovery gap candidate"
                    );
                    receiver.request_missing(&ranges).await;
                    last_gap_request = Some(std::time::Instant::now());
                }
                if age < std::time::Duration::from_millis(100) {
                    continue;
                }
                let missing = reorder.missing_before_next();
                let ordered = reorder.drain_next_gap();
                conceal_gaps(&params, &event_tx, &ordered, missing);
                decode_packets(&mut decoder, &params, &event_tx, ordered);
            }
        }
    }
    receiver.stop();
}

async fn run_receiver_timing(socket: Arc<UdpSocket>) -> std::io::Result<()> {
    super::timing::TimingHandler::new(socket).run().await
}

#[allow(clippy::too_many_lines)]
async fn run_raop_tcp_playback(
    setup: super::raop_tcp::RaopTcpSetup,
    params: StreamParameters,
    event_tx: broadcast::Sender<ReceiverEvent>,
    paused: Arc<AtomicBool>,
    flush_epoch: Arc<AtomicU64>,
) {
    use tokio::sync::RwLock;

    use super::control_receiver::{ControlEvent, SyncPacket};
    use super::playback_timing::PlaybackTiming;
    use super::raop_tcp::RaopTcpSetup;
    use super::timing::ClockSync;
    use crate::protocol::rtp::tcp::RaopTcpDecoder;

    let RaopTcpSetup {
        listener,
        control,
        timing,
        mut record,
        ..
    } = setup;
    let timing_service = timing.clone();
    let _timing_task = AbortOnDrop(tokio::spawn(async move {
        if let Err(error) = run_receiver_timing(timing_service).await {
            tracing::warn!(%error, "legacy TCP timing service stopped");
        }
    }));
    let (control_tx, mut control_rx) = mpsc::channel(64);
    let control_service = control.clone();
    let timing_service = timing.clone();
    let _control_task = AbortOnDrop(tokio::spawn(async move {
        if let Err(error) =
            super::raop_tcp::run_control(control_service, timing_service, control_tx).await
        {
            tracing::warn!(%error, "legacy TCP control service stopped");
        }
    }));
    // Unencrypted streams have neither key nor IV.
    let decryptor = params
        .aes_key
        .zip(params.aes_iv)
        .map(|(key, iv)| super::rtp_receiver::AudioDecryptor::new(key, iv));
    let mut decoder = Ap2AudioDecoder::new(
        2,
        params.sample_rate,
        params.bits_per_sample,
        params.frames_per_packet,
        None,
    );
    let mut framed = RaopTcpDecoder::new();
    let mut reorder = RealtimeReorderBuffer::new(32);
    let mut cold: Vec<(u16, AudioPacket)> = Vec::new();
    let mut cold_done = false;
    let mut timing_map =
        PlaybackTiming::new(params.sample_rate, Arc::new(RwLock::new(ClockSync::new())));
    let mut pending_sync: Option<SyncPacket> = None;
    let mut control_peer = None;
    let mut recording = *record.borrow();
    let mut first_audio_at = None;
    let mut missing_since = None;
    let mut last_retry = None;
    let mut flush_value = flush_epoch.load(Ordering::Acquire);
    let mut timer = tokio::time::interval(Duration::from_millis(10));

    let (mut stream, peer) = loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(value) => break value,
                Err(error) => {
                    tracing::debug!(%error, "gen1 TCP audio accept failed");
                    return;
                }
            },
            changed = record.changed(), if !recording => {
                if changed.is_err() { return; }
                recording = true;
            },
            Some((event, source)) = control_rx.recv() => {
                if let ControlEvent::Sync(sync) = event {
                    tracing::debug!(rtp = sync.rtp_timestamp_at_ntp, ntp = sync.ntp_timestamp, "UDP sync received on TCP playback");
                    pending_sync = Some(sync);
                    control_peer = Some(source);

                }
            }
        }
    };
    drop(listener);
    tracing::debug!(%peer, "accepted separate gen1 TCP audio connection");

    let mut reads = [0; 4096];
    loop {
        tokio::select! {
            changed = record.changed(), if !recording => {
                if changed.is_err() { return; }
                recording = true;
            },
            result = stream.read(&mut reads) => match result {
                Ok(0) => break,
                Err(error) => {
                    tracing::debug!(%error, "gen1 TCP audio reader terminated");
                    break;
                }
                Ok(len) => {
                    if framed.push(&reads[..len]).is_err() {
                        tracing::debug!("gen1 TCP input exceeded the fixed framing budget");
                        break;
                    }
                    loop {
                        match framed.next_packet() {
                            Ok(Some(packet)) => {
                                if !recording { continue; }
                                if flush_value != flush_epoch.load(Ordering::Acquire) {
                                    flush_value = flush_epoch.load(Ordering::Acquire);
                                    reorder.clear();
                                    cold.clear();
                                    cold_done = false;
                                }
                                let Some((sequence, data)) = tcp_packet(packet.complete_packet(), decryptor.as_ref())
                                else { continue; };
                                schedule(&mut timing_map, &mut pending_sync, &data);
                                if paused.load(Ordering::Relaxed) { continue; }
                                if cold_done {
                                    let ordered = reorder.push(sequence, data);
                                    drain(ordered, &mut decoder, &params, &event_tx, true);
                                } else if cold.len() >= 32 {
                                    tracing::debug!("gen1 TCP cold-start bound reached");
                                    return;
                                } else if !cold.iter().any(|(seq, _)| *seq == sequence) {
                                    cold.push((sequence, data));
                                    first_audio_at.get_or_insert_with(std::time::Instant::now);
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                tracing::debug!(%error, "invalid framed gen1 RTP packet");
                                return;
                            }
                        }
                    }
                }
            },
            Some((event, source)) = control_rx.recv() => {
                match event {
                    ControlEvent::Sync(sync) => {
                        tracing::debug!(rtp = sync.rtp_timestamp_at_ntp, ntp = sync.ntp_timestamp, "UDP sync received on TCP playback");
                        pending_sync = Some(sync);
                        control_peer = Some(source);

                    }
                    ControlEvent::RetransmitRequest(_) => {}
                    ControlEvent::RetransmitResponse(response) => {
                        if let Some((sequence, data)) = tcp_packet(&response, decryptor.as_ref()) {
                            schedule(&mut timing_map, &mut pending_sync, &data);
                            if recording && !paused.load(Ordering::Relaxed) {
                                let ordered = reorder.push(sequence, data);
                                drain(ordered, &mut decoder, &params, &event_tx, true);
                            }
                        }
                    }
                }
            },
            _ = timer.tick() => {
                let now = std::time::Instant::now();
                if !cold_done && !cold.is_empty()
                    && first_audio_at.is_some_and(|start| now.duration_since(start) >= Duration::from_millis(20))
                {
                    cold.sort_by_key(|(seq, _)| *seq);
                    for (sequence, packet) in cold.drain(..) {
                        let ordered = reorder.push(sequence, packet);
                        drain(ordered, &mut decoder, &params, &event_tx, recording && !paused.load(Ordering::Relaxed));
                    }
                    cold_done = true;
                }
                if !cold_done || paused.load(Ordering::Relaxed) {
                    missing_since = None;
                    last_retry = None;
                    continue;
                }
                let Some(first_missing) = reorder.missing_ranges().into_iter().next().map(|(first, _)| first)
                else {
                    missing_since = None;
                    last_retry = None;
                    continue;
                };
                if missing_since.is_none_or(|(sequence, _)| sequence != first_missing) {
                    missing_since = Some((first_missing, now));
                    last_retry = None;
                }
                let age = missing_since.map_or(Duration::ZERO, |(_, since)| now.duration_since(since));
                let ranges = reorder.missing_ranges();
                let mut request = vec![0x80, 0xd5, 0, 1];
                request.extend_from_slice(&first_missing.to_be_bytes());
                request.extend_from_slice(&ranges[0].1.to_be_bytes());
                if (15..100).contains(&age.as_millis())
                    && last_retry.is_none_or(|retry| now.duration_since(retry) >= Duration::from_millis(30))
                    && let Some(peer) = control_peer
                {
                    if control.send_to(&request, peer).await.is_err() { return; }
                    last_retry = Some(now);
                }
                if age >= Duration::from_millis(100) {
                    let missing = reorder.missing_before_next();
                    let ordered = reorder.drain_next_gap();
                    conceal_gaps(&params, &event_tx, &ordered, missing);
                    drain(ordered, &mut decoder, &params, &event_tx, recording);
                    missing_since = None;
                    last_retry = None;
                }
            }
        }
    }
    tracing::debug!("gen1 separate TCP audio and UDP helper tasks stopped");
}

fn tcp_packet(
    original: &[u8],
    decryptor: Option<&super::rtp_receiver::AudioDecryptor>,
) -> Option<(u16, AudioPacket)> {
    use crate::protocol::rtp::RtpHeader;

    let header = RtpHeader::decode(original).ok()?;
    // `PulseAudio`'s ordinary TCP path does not send a UDP sync. A received
    // sync only updates the optional timing reference; it does not authorize
    // media. The caller enforces RECORD, and negotiated decryption is always
    // required. Other RTP payload kinds cannot bypass that requirement.
    if header.padding
        || header.extension
        || header.csrc_count != 0
        || original.len() < RtpHeader::SIZE
        || header.payload_type != crate::protocol::rtp::PayloadType::AudioRealtime
    {
        return None;
    }
    let payload = &original[RtpHeader::SIZE..];
    let audio_data = match decryptor {
        Some(decryptor) => decryptor.decrypt(payload).ok()?,
        None => payload.to_vec(),
    };
    Some((
        header.sequence,
        AudioPacket {
            sequence: header.sequence,
            timestamp: header.timestamp,
            ssrc: header.ssrc,
            audio_data,
            wire_data: original.to_vec(),
            received_at: std::time::Instant::now(),
        },
    ))
}

fn update_epoch(
    reorder: &mut RealtimeReorderBuffer<AudioPacket>,
    paused: &Arc<AtomicBool>,
    flush_epoch: &Arc<AtomicU64>,
    last_flush: &mut u64,
) -> bool {
    let mut cleared = false;
    if paused.load(Ordering::Relaxed) {
        reorder.clear();
        cleared = true;
    }
    let this_flush = flush_epoch.load(Ordering::Acquire);
    if this_flush != *last_flush {
        reorder.clear();
        *last_flush = this_flush;
        cleared = true;
    }
    cleared
}

pub(crate) fn decode_packets(
    decoder: &mut Ap2AudioDecoder,
    params: &StreamParameters,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    packets: Vec<AudioPacket>,
) {
    for packet in packets {
        if let Some(samples) = decoder.decode(&packet.audio_data) {
            let _ = event_tx.send(ReceiverEvent::AudioData {
                sample_rate: params.sample_rate,
                channels: params.channels,
                samples,
                timestamp: packet.timestamp,
                concealed: false,
            });
        } else {
            tracing::warn!(sequence = packet.sequence, "RAOP audio decode failed");
        }
    }
}

fn conceal_gaps(
    params: &StreamParameters,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    packets: &[AudioPacket],
    missing: Option<u64>,
) {
    let (Some(count), Some(first)) = (missing, packets.first()) else {
        return;
    };
    let frame_count = params.frames_per_packet.min(4096);
    let count = count.min(8);
    let timestamp_delta = frame_count * u32::try_from(count).unwrap_or(8);
    let mut timestamp = first.timestamp.wrapping_sub(timestamp_delta);
    let samples = vec![0i16; frame_count as usize * usize::from(params.channels.min(2))];
    for _ in 0..count {
        let _ = event_tx.send(ReceiverEvent::AudioData {
            sample_rate: params.sample_rate,
            channels: params.channels.min(2),
            samples: samples.clone(),
            timestamp,
            concealed: true,
        });
        timestamp = timestamp.wrapping_add(frame_count);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn stopping_playback_releases_all_socket_tasks() {
        let (event_tx, _) = broadcast::channel(8);
        let mut sockets = Vec::new();
        for _ in 0..3 {
            sockets.push(Arc::new(
                UdpSocket::bind("127.0.0.1:0")
                    .await
                    .expect("local UDP socket"),
            ));
        }
        let [audio, control, timing] = sockets.try_into().expect("three sockets");
        let playback = RaopPlayback::start(
            audio.clone(),
            control.clone(),
            timing.clone(),
            StreamParameters::default(),
            event_tx,
            None,
            None,
        );
        playback.stop().await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        for (label, socket) in [
            ("audio", &audio),
            ("control", &control),
            ("timing", &timing),
        ] {
            while Arc::strong_count(socket) != 1 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{label} task kept its socket alive after playback stopped"
                );
                tokio::task::yield_now().await;
            }
        }
    }

    #[test]
    fn gen1_outstanding_state_survives_concealment_and_honors_receipt_and_expiry() {
        let start = std::time::Instant::now();
        let mut state = Gen1RecoveryState::default();
        state.observe(&[(16, 1)], start);
        assert_eq!(
            state.due(start + Duration::from_millis(14)),
            Vec::<(u16, u16)>::new()
        );
        assert_eq!(state.due(start + Duration::from_millis(15)), [(16, 1)]);
        state.mark_requested(&[(16, 1)], start + Duration::from_millis(15));
        assert_eq!(
            state.due(start + Duration::from_millis(114)),
            Vec::<(u16, u16)>::new()
        );

        // An empty reorder queue represents concealed playback, not receipt.
        state.observe(&[], start + Duration::from_millis(115));
        assert_eq!(state.due(start + Duration::from_millis(115)), [(16, 1)]);
        state.mark_requested(&[(16, 1)], start + Duration::from_millis(115));
        state.received(16);
        assert_eq!(
            state.due(start + Duration::from_millis(216)),
            Vec::<(u16, u16)>::new()
        );

        state.observe(&[(u16::MAX, 2)], start);
        assert_eq!(state.due(start + Duration::from_millis(15)).len(), 2);
        state.clear();
        assert!(state.outstanding.is_empty());
    }

    #[test]
    fn gen1_outstanding_state_is_bounded_and_expires_independently() {
        let start = std::time::Instant::now();
        let mut state = Gen1RecoveryState::default();
        state.observe(&[(100, 128)], start);
        assert_eq!(state.outstanding.len(), GEN1_MAX_OUTSTANDING);
        assert_eq!(
            state.due(start + GEN1_RETRY_DELAY).len(),
            GEN1_MAX_OUTSTANDING
        );
        state.observe(&[(200, 1)], start + Duration::from_millis(200));
        assert_eq!(state.outstanding.len(), GEN1_MAX_OUTSTANDING);
        state.observe(&[], start + GEN1_RETRY_LIFETIME);
        assert!(state.outstanding.is_empty());
        assert_eq!(
            state.due(start + GEN1_RETRY_LIFETIME + GEN1_RETRY_DELAY),
            Vec::<(u16, u16)>::new()
        );
    }

    #[tokio::test(start_paused = false)]
    async fn gen1_requests_continue_after_reorder_concealment() {
        let audio = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("audio socket"));
        let control = Arc::new(
            UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("control socket"),
        );
        let timing = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("timing socket"));
        let timing_peer = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("timing peer socket");
        let sender_audio = UdpSocket::bind("127.0.0.1:0").await.expect("source socket");
        let sender_control = UdpSocket::bind("127.0.0.1:0").await.expect("control peer");
        let (events, _receiver_events) = broadcast::channel(64);
        let playback = RaopPlayback::start(
            audio.clone(),
            control.clone(),
            timing,
            StreamParameters {
                codec: crate::receiver::session::AudioCodec::Pcm,
                ..StreamParameters::default()
            },
            events,
            Some(timing_peer.local_addr().expect("timing peer address")),
            None,
        );
        playback.set_paused(false);
        let sync = crate::protocol::rtp::raop::SyncPacket::new(
            0,
            crate::protocol::rtp::NtpTimestamp::now(),
            0,
            true,
        )
        .encode();
        sender_control
            .send_to(&sync, control.local_addr().expect("control address"))
            .await
            .expect("initial sync");
        for sequence in 0..=40_u16 {
            if sequence != 16 {
                sender_audio
                    .send_to(
                        &pcm_packet(sequence, u32::from(sequence) * 352),
                        audio.local_addr().expect("audio address"),
                    )
                    .await
                    .expect("continuous packet");
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }

        let mut requests = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while requests.len() < 4 && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let mut request = [0_u8; 64];
            let Ok(Ok(length)) =
                tokio::time::timeout(remaining, sender_control.recv(&mut request)).await
            else {
                break;
            };
            assert_eq!(length, 8);
            assert_eq!(&request[..4], &[0x80, 0xd5, 0, 1]);
            requests.push((
                u16::from_be_bytes([request[4], request[5]]),
                u16::from_be_bytes([request[6], request[7]]),
            ));
        }
        assert_eq!(requests, vec![(16, 1); 4]);
        drop(playback);
    }

    #[tokio::test(start_paused = false)]
    // The 100 ms concealment deadline is not met under tarpaulin's ptrace
    // instrumentation; the test still runs in the other test and coverage jobs.
    #[cfg_attr(tarpaulin, ignore = "concealment deadline fails under tarpaulin")]
    async fn recovers_lost_control_packet_in_sequence_order() {
        let audio = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("audio socket"));
        let control = Arc::new(
            UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("control socket"),
        );
        let timing = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("timing socket"));
        let sender_audio = UdpSocket::bind("127.0.0.1:0").await.expect("sender audio");
        let sender_control = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("sender control");
        let (event_tx, mut events) = broadcast::channel(32);
        let parameters = StreamParameters {
            codec: crate::receiver::session::AudioCodec::Pcm,
            ..StreamParameters::default()
        };
        let playback = RaopPlayback::start(
            audio.clone(),
            control.clone(),
            timing,
            parameters,
            event_tx,
            None,
            None,
        );
        let audio_addr = audio.local_addr().expect("local audio address");
        let control_addr = control.local_addr().expect("local control address");
        let sync = crate::protocol::rtp::raop::SyncPacket::new(
            0,
            crate::protocol::rtp::NtpTimestamp::now(),
            0,
            true,
        )
        .encode();
        sender_control
            .send_to(&sync, control_addr)
            .await
            .expect("initial sync");
        tokio::time::sleep(Duration::from_millis(10)).await;
        let packets: Vec<Vec<u8>> = (0..4)
            .map(|sequence| pcm_packet(50 + sequence, 1_000 + u32::from(sequence) * 352))
            .collect();
        for index in [0, 2, 3] {
            sender_audio
                .send_to(&packets[index], audio_addr)
                .await
                .expect("impaired RTP packet");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let mut request = [0u8; 2048];
        let size = tokio::time::timeout(Duration::from_secs(1), sender_control.recv(&mut request))
            .await
            .expect("receiver should request the missing RTP frame")
            .expect("retransmission read");
        assert_eq!(size, 8);
        assert_eq!(&request[..2], &[0x80, 0xd5]);
        assert_eq!(u16::from_be_bytes([request[4], request[5]]), 51);
        assert_eq!(u16::from_be_bytes([request[6], request[7]]), 1);
        let mut response = vec![0x80, 0xd6, 0, 51];
        response.extend_from_slice(&packets[1]);
        sender_control
            .send_to(&response, control_addr)
            .await
            .expect("recovered RTP packet");
        let mut timestamps = Vec::new();
        while timestamps.len() < 4 {
            if let ReceiverEvent::AudioData {
                timestamp,
                concealed,
                samples,
                ..
            } = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("decoded event within timeout")
                .expect("playback event channel")
            {
                assert!(!concealed);
                assert_eq!(samples[0], 1000);
                timestamps.push(timestamp);
            }
        }
        assert_eq!(timestamps, [1_000, 1_352, 1_704, 2_056]);
        sender_audio
            .send_to(&packets[1], audio_addr)
            .await
            .expect("stale duplicate");
        sender_audio
            .send_to(&packets[2], audio_addr)
            .await
            .expect("duplicate already delivered");
        match tokio::time::timeout(Duration::from_millis(150), events.recv()).await {
            Err(_) => {}
            Ok(Err(error)) => panic!("unexpected receiver channel error: {error}"),
            Ok(Ok(ReceiverEvent::AudioData { concealed, .. })) => {
                assert!(concealed);
            }
            Ok(Ok(_)) => panic!("duplicate packet produced a new decoded event"),
        }
        playback.stop().await;
    }

    fn pcm_packet(sequence: u16, timestamp: u32) -> Vec<u8> {
        let audio: Vec<u8> = vec![1_000i16; 704]
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect();
        crate::protocol::rtp::raop::RaopAudioPacket::new(sequence, timestamp, 44, audio).encode()
    }
}
