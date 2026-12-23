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

    /// Create a sync packet for the current media clock position.
    pub fn create_sync_packet(&mut self) -> Vec<u8> {
        let packet = SyncPacket::new(
            self.timestamp.wrapping_sub(self.config.start_latency),
            crate::protocol::rtp::NtpTimestamp::now(),
            self.timestamp,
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
