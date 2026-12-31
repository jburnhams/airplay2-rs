//! RAOP audio streaming coordinator

use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};

use crate::protocol::raop::RaopSessionKeys;
use crate::protocol::raop::encryption::cbc_encrypt_payload;
use crate::protocol::rtp::packet_buffer::{BufferedPacket, PacketBuffer};
use crate::protocol::rtp::raop::{RaopAudioPacket, SyncPacket};
use crate::protocol::rtp::raop_timing::TimingSync;

/// RAOP streaming configuration
#[derive(Debug, Clone)]
pub struct RaopStreamConfig {
    /// Sample rate (Hz)
    pub sample_rate: u32,
    /// Samples per packet (352 for ALAC)
    pub samples_per_packet: u32,
    /// Initial RTP sequence number. The default keeps the legacy zero anchor.
    pub initial_sequence: u16,
    /// Initial RTP timestamp, including any desired lead. `None` retains the
    /// legacy anchor of `start_latency`; use a clock-derived value for RFC-style startup.
    pub initial_timestamp: Option<u32>,
    /// Initial receiver-buffer latency in samples, added to the first RTP timestamp
    pub start_latency: u32,
    /// SSRC for RTP packets
    pub ssrc: u32,
    /// Encrypt audio payloads with the session AES key and IV
    pub encrypt: bool,
    /// Enable retransmission buffer
    pub enable_retransmit: bool,
}

impl Default for RaopStreamConfig {
    fn default() -> Self {
        Self {
            sample_rate: 44100,
            samples_per_packet: 352,
            initial_sequence: 0,
            initial_timestamp: None,
            start_latency: 0,
            ssrc: rand::random(),
            encrypt: true,
            enable_retransmit: true,
        }
    }
}

/// Sync packets over which the stream clock averages its error
const SYNC_SMOOTHING: u32 = 16;

/// A clock at the sample rate, anchored to the stream
#[derive(Debug)]
struct SyncClock {
    started: Instant,
    base: u32,
    /// Frames added to the elapsed count to track the stream
    correction: f64,
    samples: u32,
}

/// RAOP audio streamer
pub struct RaopStreamer {
    /// Configuration
    config: RaopStreamConfig,
    /// Current sequence number
    sequence: u16,
    /// Current RTP timestamp
    timestamp: u32,
    /// AES key for the audio payloads
    aes_key: [u8; 16],
    /// AES IV, reused for every packet
    aes_iv: [u8; 16],
    /// Packet buffer for retransmission
    buffer: PacketBuffer,
    /// Pool of encode buffers to avoid repeated allocations
    encode_buffers: Vec<BytesMut>,
    /// Index into the encode buffer pool
    encode_buffer_index: usize,
    /// Timing synchronization
    timing: TimingSync,
    /// Is first packet after start/flush
    is_first_packet: bool,
    /// Is first sync packet after RECORD/FLUSH
    is_first_sync: bool,
    /// When audio was last encoded, to tell when the stream has gone idle.
    last_packet: Instant,
    /// Smoothed stream clock behind sync packets
    clock: Option<SyncClock>,
}

impl RaopStreamer {
    /// Create new streamer
    ///
    /// # Panics
    ///
    /// Panics if the session keys have invalid length (must be 16 bytes for key and IV).
    #[must_use]
    pub fn new(keys: &RaopSessionKeys, config: RaopStreamConfig) -> Self {
        let aes_key = *keys.aes_key();
        let aes_iv = *keys.aes_iv();

        let pool_size = if config.enable_retransmit {
            // Pool size must be larger than retransmission buffer size
            // to ensure buffers drop their references and can be reused without allocation.
            PacketBuffer::DEFAULT_SIZE + 16
        } else {
            // Minimal pool if retransmit is disabled
            2
        };

        // Initialize pool of buffers
        let encode_buffers = (0..pool_size)
            .map(|_| BytesMut::with_capacity(4096))
            .collect();

        let initial_sequence = config.initial_sequence;
        let initial_timestamp = config.initial_timestamp.unwrap_or(config.start_latency);

        Self {
            config,
            sequence: initial_sequence,
            timestamp: initial_timestamp,
            aes_key,
            aes_iv,
            buffer: PacketBuffer::new(PacketBuffer::DEFAULT_SIZE),
            encode_buffers,
            encode_buffer_index: 0,
            timing: TimingSync::new(),
            is_first_packet: true,
            is_first_sync: true,
            last_packet: Instant::now(),
            clock: None,
        }
    }

    /// Get current sequence number
    #[must_use]
    pub fn sequence(&self) -> u16 {
        self.sequence
    }

    /// Configured receiver-buffer latency in samples. This is the RECORD anchor
    /// and the first packet's timestamp only when `initial_timestamp` is `None`.
    #[must_use]
    pub fn start_latency(&self) -> u32 {
        self.config.start_latency
    }

    /// Sample rate the timestamps count at
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate
    }

    /// Get current timestamp
    #[must_use]
    pub fn timestamp(&self) -> u32 {
        self.timestamp
    }

    /// Encode audio frame to RTP packet
    ///
    /// Audio should be encoded ALAC data (or raw PCM depending on codec)
    pub fn encode_frame(&mut self, audio_data: &[u8]) -> Bytes {
        let packet_size = RaopAudioPacket::HEADER_SIZE + audio_data.len();

        let encode_buffer = &mut self.encode_buffers[self.encode_buffer_index];
        // clear() keeps the capacity and allows reuse of the allocation if unique
        encode_buffer.clear();
        encode_buffer.reserve(packet_size);

        // Write header directly
        RaopAudioPacket::write_header(
            encode_buffer,
            self.is_first_packet,
            self.sequence,
            self.timestamp,
            self.config.ssrc,
        );

        if self.is_first_packet {
            self.is_first_packet = false;
        }

        // Append audio data
        encode_buffer.put_slice(audio_data);

        // Encrypt the payload in place: AES-128-CBC from the session IV,
        // whole blocks only (see protocol::raop::encryption).
        let len = encode_buffer.len();
        let payload_start = len - audio_data.len();
        if self.config.encrypt {
            cbc_encrypt_payload(
                &self.aes_key,
                &self.aes_iv,
                &mut encode_buffer[payload_start..],
            );
        }

        // Extract the packet as Bytes
        // split() returns a new BytesMut containing [0, len), leaving self empty but with capacity
        let encoded_bytes = encode_buffer.split().freeze();

        // Increment the buffer index
        self.encode_buffer_index = (self.encode_buffer_index + 1) % self.encode_buffers.len();

        // Buffer for retransmission
        if self.config.enable_retransmit {
            self.buffer.push(BufferedPacket {
                sequence: self.sequence,
                timestamp: self.timestamp,
                data: encoded_bytes.clone(),
            });
        }

        // Update state
        self.last_packet = Instant::now();
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(self.config.samples_per_packet);

        encoded_bytes
    }

    /// Handle retransmit request
    #[must_use]
    pub fn handle_retransmit(&self, seq_start: u16, count: u16) -> Vec<Vec<u8>> {
        self.buffer
            .get_range(seq_start, count)
            .map(|p| {
                // Wrap in retransmit response header
                let mut response = Vec::with_capacity(4 + p.data.len());
                response.push(0x80);
                response.push(0xD6); // PT=0x56 (retransmit response)
                response.extend_from_slice(&p.sequence.to_be_bytes());
                response.extend_from_slice(&p.data); // Original full RTP packet
                response
            })
            .collect()
    }

    /// Check whether a periodic sync is due after the elapsed interval.
    #[must_use]
    pub fn sync_due_since(last_sync: Instant, interval: Duration) -> bool {
        last_sync.elapsed() >= interval
    }

    /// The stream position at `now`, free of packet-sized jitter.
    ///
    /// `timestamp` only moves a packet at a time, as the caller gets round to
    /// sending, so reporting it directly is wrong by a different amount each
    /// sync and the device keeps changing speed to follow. Run a clock at the
    /// sample rate instead and steer it gently towards the stream.
    fn clock_timestamp(&mut self, now: Instant) -> u32 {
        let rate = f64::from(self.config.sample_rate);
        if let Some(clock) = &mut self.clock {
            let run =
                (now.duration_since(clock.started).as_secs_f64() * rate + clock.correction).round();
            // RTP timestamps wrap, so keep only the low 32 bits.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "wraps like RTP"
            )]
            let predicted = clock.base.wrapping_add((run as i64) as u32);
            #[allow(
                clippy::cast_possible_wrap,
                reason = "signed distance between timestamps"
            )]
            let error = f64::from(self.timestamp.wrapping_sub(predicted) as i32);
            // The caller has stopped sending for a moment. Time goes on for
            // the device, which is still playing what it holds.
            if error <= -rate / 10.0 {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "wraps like RTP"
                )]
                return predicted;
            }
            // Further ahead than this the stream skipped: start again.
            if error < rate / 10.0 {
                clock.samples = (clock.samples + 1).min(SYNC_SMOOTHING);
                let step = error / f64::from(clock.samples);
                clock.correction += step;
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "under a tenth of a second"
                )]
                return predicted.wrapping_add(step.round() as i32 as u32);
            }
        }
        self.clock = Some(SyncClock {
            started: now,
            base: self.timestamp,
            correction: 0.0,
            samples: 1,
        });
        self.timestamp
    }

    /// The sync packet to send just ahead of the first audio of a stream, so
    /// that the device times that audio from the moment it is sent.
    pub fn opening_sync_packet(&mut self) -> Option<Vec<u8>> {
        self.restart_if_drained(Instant::now());
        self.is_first_sync.then(|| self.create_sync_packet())
    }

    /// How long to wait before a keepalive, given the usual wait `idle`: audio
    /// still queued on the device must have played, as the keepalive re-times
    /// the stream. Capped well inside the device's own limit.
    #[must_use]
    pub fn keepalive_idle(&self, idle: Duration) -> Duration {
        let lead = Duration::from_secs_f64(
            f64::from(self.config.start_latency) / f64::from(self.config.sample_rate),
        );
        idle.max(lead + Duration::from_secs(1))
            .min(Duration::from_secs(20))
    }

    /// A packet of silence, with its opening sync, once nothing has been sent
    /// for `idle`. A gen 1 `AirPort` Express ends a session which gets no audio
    /// for about 30 seconds. Audio sent afterwards starts a new stretch.
    pub fn keepalive_packets(
        &mut self,
        idle: Duration,
        silence: &[u8],
    ) -> Option<(Vec<u8>, Bytes)> {
        if self.last_packet.elapsed() < idle {
            return None;
        }
        self.is_first_packet = true;
        self.is_first_sync = true;
        let sync = self.create_sync_packet();
        let packet = self.encode_frame(silence);
        self.is_first_packet = true;
        self.is_first_sync = true;
        Some((sync, packet))
    }

    /// After a stall long enough for the device to have run out of audio,
    /// what comes next is the start of a new stretch and is timed afresh.
    fn restart_if_drained(&mut self, now: Instant) {
        let (Some(clock), false) = (&self.clock, self.is_first_sync) else {
            return;
        };
        let rate = self.config.sample_rate;
        let elapsed = now.duration_since(clock.started).as_secs_f64() * f64::from(rate);
        let sent = f64::from(self.timestamp.wrapping_sub(clock.base)) - clock.correction;
        // A tenth of a second in hand, and never less than a fifth overdue.
        let drained = self
            .config
            .start_latency
            .saturating_sub(rate / 10)
            .max(rate / 5);
        if elapsed - sent >= f64::from(drained) {
            self.is_first_packet = true;
            self.is_first_sync = true;
        }
    }

    /// Whether any audio has been encoded since the stream started or flushed.
    #[must_use]
    pub fn has_audio(&self) -> bool {
        !self.is_first_packet
    }

    /// Create a sync packet for the current media clock position.
    pub fn create_sync_packet(&mut self) -> Vec<u8> {
        if self.is_first_sync {
            self.clock = None;
        }
        let now = self.clock_timestamp(Instant::now());
        let packet = SyncPacket::new(
            now.wrapping_sub(self.config.start_latency),
            crate::protocol::rtp::NtpTimestamp::now(),
            now,
            self.is_first_sync,
        );
        self.is_first_sync = false;
        packet.encode()
    }

    /// Always `true`: sending a sender-originated timing query is opt-in at the
    /// call site (`create_timing_request`), and the sender always answers
    /// receiver-originated timing queries. There is no interval gating.
    #[must_use]
    pub fn should_send_timing(&self) -> bool {
        true
    }

    /// Builder used only by an explicit timing-query probe.
    #[must_use]
    pub fn create_timing_request(&mut self) -> Vec<u8> {
        self.timing.create_request()
    }

    /// Get the current estimated clock offset in microseconds.
    #[must_use]
    pub fn timing_offset(&self) -> i64 {
        self.timing.offset()
    }

    /// Get the latest round-trip estimate in microseconds.
    #[must_use]
    pub fn timing_rtt(&self) -> u64 {
        self.timing.rtt()
    }

    /// Process timing response
    ///
    /// # Errors
    ///
    /// Returns error string if response invalid (legacy reasons, should probably be Result<(),
    /// Error>)
    pub fn process_timing_response(&mut self, data: &[u8]) -> Result<(), String> {
        self.timing
            .process_response(data)
            .map_err(|e| e.to_string())
    }

    /// Flush and prepare for new playback
    pub fn flush(&mut self) {
        self.is_first_packet = true;
        self.is_first_sync = true;
        self.buffer.clear();
    }

    /// Reset to initial state
    pub fn reset(&mut self) {
        self.sequence = self.config.initial_sequence;
        self.timestamp = self
            .config
            .initial_timestamp
            .unwrap_or(self.config.start_latency);
        self.is_first_packet = true;
        self.is_first_sync = true;
        self.buffer.clear();
        self.timing = TimingSync::new();
    }
}

#[cfg(test)]
mod tests {
    use super::{RaopStreamConfig, RaopStreamer};
    use crate::protocol::raop::RaopSessionKeys;

    #[test]
    fn raw_l16_packet_and_retransmission_preserve_payload_and_sequence() {
        let mut streamer = RaopStreamer::new(
            &RaopSessionKeys {
                aes_key: [1; 16],
                aes_iv: [2; 16],
                encrypted_key: Vec::new(),
            },
            RaopStreamConfig {
                encrypt: false,
                ssrc: 0x1234_5678,
                ..RaopStreamConfig::default()
            },
        );
        // The packet encoder takes wire-format L16 (two byte-swapped native samples).
        let wire_pcm = [0x12u8, 0x34, 0x56, 0x78];
        let original = streamer.encode_frame(&wire_pcm);
        assert_eq!(&original[12..], &[0x12, 0x34, 0x56, 0x78]);
        let recovered = streamer.handle_retransmit(0, 1);
        assert_eq!(recovered.len(), 1);
        assert_eq!(&recovered[0][..4], &[0x80, 0xd6, 0, 0]);
        assert_eq!(&recovered[0][4..], original.as_ref());
        assert_eq!(
            u32::from_be_bytes(recovered[0][8..12].try_into().expect("timestamp")),
            0
        );
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_wrap)]
mod sync_clock_tests {
    use super::*;

    fn streamer(initial: u32) -> RaopStreamer {
        let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
        RaopStreamer::new(
            &keys,
            RaopStreamConfig {
                initial_timestamp: Some(initial),
                ..RaopStreamConfig::default()
            },
        )
    }

    /// Sync about once a second while packets go out in whole steps.
    #[test]
    fn packet_steps_do_not_reach_the_sync_position() {
        // Start just below the wrap.
        let initial = u32::MAX - 100_000;
        let mut streamer = streamer(initial);
        let start = Instant::now();
        let mut errors = Vec::new();
        for sync in 0..600u32 {
            let elapsed = f64::from(sync) * 1.0037;
            let ideal = elapsed * 44_100.0;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sent = (ideal / 352.0).ceil() as u32 * 352;
            streamer.timestamp = initial.wrapping_add(sent);
            let at = streamer.clock_timestamp(start + Duration::from_secs_f64(elapsed));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let expected = initial.wrapping_add(ideal as u32);
            errors.push(f64::from(at.wrapping_sub(expected) as i32));
        }
        let settled = &errors[100..];
        let spread = settled.iter().copied().fold(f64::MIN, f64::max)
            - settled.iter().copied().fold(f64::MAX, f64::min);
        // Raw timestamps would spread over a whole packet, 352 frames.
        assert!(spread < 120.0, "spread {spread}");
    }

    #[test]
    fn time_goes_on_while_a_stream_stalls() {
        let mut streamer = streamer(1_000);
        let start = Instant::now();
        assert_eq!(streamer.clock_timestamp(start), 1_000);
        // Nothing was sent for five seconds.
        assert_eq!(
            streamer.clock_timestamp(start + Duration::from_secs(5)),
            1_000 + 5 * 44_100
        );
    }
}
#[cfg(test)]
mod sync_restart_tests {
    use super::*;

    #[test]
    fn the_first_sync_after_a_flush_restarts_the_clock() {
        let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
        let mut streamer = RaopStreamer::new(&keys, RaopStreamConfig::default());
        let next = |packet: &[u8]| u32::from_be_bytes(packet[16..20].try_into().expect("u32"));
        streamer.create_sync_packet();
        streamer.encode_frame(&[0; 4]);
        streamer.flush();
        let _ = streamer.encode_frame(&[0; 4]);
        let expected = streamer.timestamp();
        // Without the restart this would follow the clock from before.
        assert_eq!(next(&streamer.create_sync_packet()), expected);
    }

    #[test]
    fn an_idle_stream_is_kept_alive_and_then_starts_afresh() {
        let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
        let mut streamer = RaopStreamer::new(&keys, RaopStreamConfig::default());
        let idle = std::time::Duration::from_secs(5);
        let _ = streamer.encode_frame(&[0; 4]);
        assert!(streamer.keepalive_packets(idle, &[0; 4]).is_none());
        let expected = streamer.timestamp();
        let (_, packet) = streamer
            .keepalive_packets(std::time::Duration::ZERO, &[0; 4])
            .expect("idle");
        assert_eq!(packet[4..8], expected.to_be_bytes());
        assert!(!streamer.has_audio());
        assert!(streamer.opening_sync_packet().is_some());
    }

    #[test]
    fn a_long_lead_puts_off_the_keepalive() {
        let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
        let wait = |start_latency| {
            RaopStreamer::new(
                &keys,
                RaopStreamConfig {
                    start_latency,
                    ..RaopStreamConfig::default()
                },
            )
            .keepalive_idle(std::time::Duration::from_secs(5))
            .as_secs()
        };
        assert_eq!(wait(22_050), 5);
        assert_eq!(wait(441_000), 11);
        assert_eq!(wait(2_000_000), 20);
    }

    #[test]
    fn a_stall_is_ridden_out_until_the_device_runs_dry() {
        let keys = crate::protocol::raop::RaopSessionKeys::generate().expect("keys");
        let mut streamer = RaopStreamer::new(
            &keys,
            RaopStreamConfig {
                start_latency: 22_050,
                ..RaopStreamConfig::default()
            },
        );
        let marked = |packet: &[u8]| packet[1] & 0x80 != 0;
        assert!(streamer.opening_sync_packet().is_some());
        let started = Instant::now();
        assert!(marked(&streamer.encode_frame(&[0; 4])));

        // Still playing: syncs keep the device's clock running.
        let later = started + std::time::Duration::from_millis(300);
        let reported = streamer.clock_timestamp(later);
        assert!(reported.wrapping_sub(streamer.timestamp()) > 11_000);
        streamer.restart_if_drained(later);
        assert!(!marked(&streamer.encode_frame(&[0; 4])));

        // Run dry: the next packet opens a new stretch, without a jump in RTP.
        let expected = streamer.timestamp();
        streamer.restart_if_drained(started + std::time::Duration::from_secs(3));
        let packet = streamer.encode_frame(&[0; 4]);
        assert!(marked(&packet));
        assert_eq!(packet[4..8], expected.to_be_bytes());
    }
}
