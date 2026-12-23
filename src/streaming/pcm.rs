//! PCM audio streaming to `AirPlay` devices

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{Mutex, RwLock, mpsc};

use super::ResamplingSource;
use super::source::AudioSource;
use crate::audio::aac_encoder::AacEncoder;
use crate::audio::{AudioFormat, AudioRingBuffer};
use crate::connection::ConnectionManager;
use crate::error::AirPlayError;
use crate::protocol::rtp::RtpCodec;

/// RTP packet sender trait
#[async_trait]
pub trait RtpSender: Send + Sync {
    /// Send RTP audio packet
    async fn send_rtp_audio(&self, packet: &[u8]) -> Result<(), AirPlayError>;

    /// Send PTP Time Announce control packet
    async fn send_time_announce(
        &self,
        rtp_timestamp: u32,
        sample_rate: u32,
    ) -> Result<(), AirPlayError>;

    /// Send RTCP control packet (e.g., `RetransmitResponse`)
    async fn send_rtcp_control(&self, packet: &[u8]) -> Result<(), AirPlayError>;

    /// Subscribe to connection events
    fn subscribe_events(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<crate::connection::ConnectionEvent>>;
}

#[async_trait]
impl RtpSender for ConnectionManager {
    async fn send_rtp_audio(&self, packet: &[u8]) -> Result<(), AirPlayError> {
        self.send_rtp_audio(packet).await
    }

    async fn send_time_announce(
        &self,
        rtp_timestamp: u32,
        sample_rate: u32,
    ) -> Result<(), AirPlayError> {
        self.send_time_announce(rtp_timestamp, sample_rate).await
    }

    async fn send_rtcp_control(&self, packet: &[u8]) -> Result<(), AirPlayError> {
        self.send_rtcp_control(packet).await
    }

    fn subscribe_events(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<crate::connection::ConnectionEvent>> {
        Some(self.subscribe())
    }
}

/// PCM streamer state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamerState {
    /// Idle, not streaming
    Idle,
    /// Buffering audio
    Buffering,
    /// Actively streaming
    Streaming,
    /// Paused
    Paused,
    /// Stream ended
    Finished,
    /// Error occurred
    #[allow(dead_code, reason = "Error variant is reserved for future use")]
    Error,
}

use crate::audio::AudioCodec;

/// PCM audio streamer
pub struct PcmStreamer {
    /// Connection manager
    connection: Arc<dyn RtpSender>,
    /// Audio format
    format: AudioFormat,
    /// RTP codec
    rtp_codec: Mutex<RtpCodec>,
    /// Audio buffer
    buffer: Arc<AudioRingBuffer>,
    /// Current state
    state: RwLock<StreamerState>,
    /// Command sender
    cmd_tx: mpsc::Sender<StreamerCommand>,
    /// Command receiver
    cmd_rx: Mutex<mpsc::Receiver<StreamerCommand>>,
    /// ALAC encoder
    encoder: Mutex<Option<crate::audio::alac_encoder::AlacEncoder>>,
    /// AAC encoder
    encoder_aac: Mutex<Option<AacEncoder>>,
    /// Codec type
    codec_type: RwLock<AudioCodec>,
    /// Outgoing packet buffer for retransmissions
    packet_buffer: Mutex<crate::protocol::rtp::packet_buffer::PacketBuffer>,
    /// Whether this streamer is sending buffered TCP audio (`type=103`).
    buffered_mode: std::sync::atomic::AtomicBool,
}

/// Commands for the streamer
#[derive(Debug)]
enum StreamerCommand {
    /// Pause streaming
    Pause,
    /// Resume streaming
    Resume,
    /// Stop streaming
    Stop,
    /// Seek to position
    Seek(Duration),
    /// Retransmit request
    Retransmit(u16, u16),
}

impl PcmStreamer {
    /// Frames per RTP packet (standard `AirPlay`)
    pub const FRAMES_PER_PACKET: usize = 352;

    /// Create a new PCM streamer
    #[must_use]
    pub fn new<C: RtpSender + 'static>(
        connection: Arc<C>,
        format: AudioFormat,
        buffer_frames: usize,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(16);

        // Buffer size in bytes based on frame count
        let buffer_size = buffer_frames * format.bytes_per_frame();
        let buffer = Arc::new(AudioRingBuffer::new(buffer_size));

        // SSRC for RTP
        let ssrc = rand::random::<u32>();
        let rtp_codec = RtpCodec::new(ssrc);

        Self {
            connection,
            format,
            rtp_codec: Mutex::new(rtp_codec),
            buffer,
            state: RwLock::new(StreamerState::Idle),
            cmd_tx,
            cmd_rx: Mutex::new(cmd_rx),
            encoder: Mutex::new(None),
            encoder_aac: Mutex::new(None),
            codec_type: RwLock::new(AudioCodec::Pcm),
            packet_buffer: Mutex::new(crate::protocol::rtp::packet_buffer::PacketBuffer::new(
                crate::protocol::rtp::packet_buffer::PacketBuffer::DEFAULT_SIZE,
            )),
            buffered_mode: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Map `(codec, sample_rate, sample_format)` to the `AirPlay` 2 buffered
    /// (`type=103`) SSRC format identifier (`audioFormat_bit_index << 24`).
    #[must_use]
    pub fn buffered_format_ssrc(
        codec: AudioCodec,
        sample_rate: crate::audio::SampleRate,
        sample_format: crate::audio::SampleFormat,
    ) -> u32 {
        use crate::audio::{SampleFormat, SampleRate};
        let is_24bit = sample_format == SampleFormat::I24;
        match (codec, sample_rate, is_24bit) {
            (AudioCodec::AacEld, SampleRate::Hz48000, _) => 0x1900_0000, // bit 25: AAC_ELD_48000_2
            (AudioCodec::AacEld, _, _) => 0x1800_0000,                   // bit 24: AAC_ELD_44100_2
            (AudioCodec::Aac, SampleRate::Hz48000, _) => 0x1700_0000,    // bit 23: AAC_48000_2
            (AudioCodec::Aac, _, _) => 0x1600_0000,                      // bit 22: AAC_44100_2
            (AudioCodec::Alac, SampleRate::Hz48000, true) => 0x1500_0000, // bit 21: ALAC_48000_24_2
            (AudioCodec::Alac, SampleRate::Hz48000, false) => 0x1400_0000, /* bit 20: ALAC_48000_16_2 */
            (AudioCodec::Alac, _, true) => 0x1300_0000, // bit 19: ALAC_44100_24_2
            (AudioCodec::Pcm, SampleRate::Hz48000, true) => 0x1100_0000, // bit 17: PCM_48000_24_2
            (AudioCodec::Pcm, SampleRate::Hz48000, false) => 0x0F00_0000, // bit 15: PCM_48000_16_2
            (AudioCodec::Pcm, _, true) => 0x0D00_0000,  // bit 13: PCM_44100_24_2
            (AudioCodec::Pcm, _, false) => 0x0B00_0000, // bit 11: PCM_44100_16_2
            _ => 0x1200_0000,                           // bit 18: ALAC_44100_16_2
        }
    }

    /// Enable or disable buffered TCP audio mode (`type=103`).
    ///
    /// In buffered mode, periodic UDP `TimeAnnounce` packets are skipped
    /// because timing is anchored via `SETRATEANCHORTIME`.
    pub async fn set_buffered_mode(&self, enabled: bool) {
        self.buffered_mode
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
        self.rtp_codec.lock().await.set_buffered_mode(enabled);
    }

    /// Set ChaCha20-Poly1305 encryption key
    pub async fn set_encryption_key(&self, key: [u8; 32]) {
        let mut codec = self.rtp_codec.lock().await;
        codec.set_chacha_encryption(key);
    }

    /// Get current state
    pub async fn state(&self) -> StreamerState {
        *self.state.read().await
    }

    /// Set the starting RTP sequence number, timestamp, and nonce counter.
    pub async fn set_rtp_position(&self, sequence: u16, timestamp: u32, nonce_counter: u64) {
        self.rtp_codec
            .lock()
            .await
            .set_position(sequence, timestamp, nonce_counter);
    }

    /// Get the current RTP sequence number, timestamp, and nonce counter.
    pub async fn rtp_position(&self) -> (u16, u32, u64) {
        let codec = self.rtp_codec.lock().await;
        (codec.sequence(), codec.timestamp(), codec.nonce_counter())
    }

    /// Start streaming from an audio source
    ///
    /// # Errors
    ///
    /// Returns error if streaming fails
    pub async fn stream<S: AudioSource + 'static>(
        &self,
        mut source: S,
    ) -> Result<(), AirPlayError> {
        // Check format compatibility
        if source.format() == self.format {
            *self.state.write().await = StreamerState::Buffering;

            // Fill buffer initially
            self.fill_buffer(&mut source)?;

            *self.state.write().await = StreamerState::Streaming;

            // Start streaming loop
            self.streaming_loop(source).await
        } else {
            tracing::info!(
                "Source format ({:?}) differs from output format ({:?}). Enabling resampling.",
                source.format(),
                self.format
            );

            let mut resampled =
                ResamplingSource::new(source, self.format).map_err(|e| AirPlayError::IoError {
                    message: format!("Failed to create resampler: {e}"),
                    source: Some(Box::new(e)),
                })?;

            *self.state.write().await = StreamerState::Buffering;

            // Fill buffer initially
            self.fill_buffer(&mut resampled)?;

            *self.state.write().await = StreamerState::Streaming;

            // Start streaming loop
            self.streaming_loop(resampled).await
        }
    }

    /// Fill the audio buffer from source
    fn fill_buffer<S: AudioSource>(&self, source: &mut S) -> Result<(), AirPlayError> {
        let bytes_per_packet = Self::FRAMES_PER_PACKET * self.format.bytes_per_frame();
        let mut temp_buffer = vec![0u8; bytes_per_packet * 4];

        tracing::debug!(
            "Filling buffer: capacity={}, high_watermark={}",
            self.buffer.capacity(),
            self.buffer.capacity() * 3 / 4
        );

        while !self.buffer.is_ready() {
            let n = source
                .read(&mut temp_buffer)
                .map_err(|e| AirPlayError::IoError {
                    message: "Failed to read from source".to_string(),
                    source: Some(Box::new(e)),
                })?;
            if n == 0 {
                tracing::debug!(
                    "Source EOF during buffer fill, available={}",
                    self.buffer.available()
                );
                break; // EOF
            }
            let written = self.buffer.write(&temp_buffer[..n]);
            tracing::trace!(
                "Buffer fill: read={}, written={}, available={}",
                n,
                written,
                self.buffer.available()
            );
        }

        tracing::debug!("Buffer filled: available={}", self.buffer.available());
        Ok(())
    }

    /// Main streaming loop
    #[allow(
        clippy::too_many_lines,
        reason = "Complexity is necessary for the main streaming logic"
    )]
    async fn streaming_loop<S: AudioSource>(&self, mut source: S) -> Result<(), AirPlayError> {
        let codec_type = *self.codec_type.read().await;
        let frames_per_packet = match codec_type {
            AudioCodec::Aac => 1024,
            AudioCodec::AacEld => {
                let guard = self.encoder_aac.lock().await;
                if let Some(encoder) = guard.as_ref() {
                    let len = encoder.get_frame_length().unwrap_or(512);
                    tracing::info!("Using AAC-ELD frame length: {}", len);
                    len as usize
                } else {
                    512
                }
            }
            _ => Self::FRAMES_PER_PACKET,
        };

        // Update RTP codec with correct frame size (and buffered format SSRC if in type=103 mode)
        {
            #[allow(clippy::cast_possible_truncation, reason = "Frame count fits in u32")]
            let frames = frames_per_packet as u32;
            let mut codec = self.rtp_codec.lock().await;
            codec.set_frames_per_packet(frames);
            if self
                .buffered_mode
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                let format_ssrc = Self::buffered_format_ssrc(
                    codec_type,
                    self.format.sample_rate,
                    self.format.sample_format,
                );
                codec.set_ssrc(format_ssrc);
            }
        }

        let bytes_per_packet = frames_per_packet * self.format.bytes_per_frame();
        let packet_duration = self.format.frames_to_duration(frames_per_packet);

        tracing::debug!(
            "Starting streaming loop: bytes_per_packet={}, packet_duration={:?}",
            bytes_per_packet,
            packet_duration
        );

        let mut packet_data = vec![0u8; bytes_per_packet];
        let mut cmd_rx = self.cmd_rx.lock().await;

        // Use interval for precise timing of audio packets
        let mut audio_interval = tokio::time::interval(packet_duration);
        audio_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        // The first tick completes immediately
        audio_interval.tick().await;

        // Use a separate interval for periodic time announcements (every 1 second)
        let mut announce_interval = tokio::time::interval(Duration::from_secs(1));
        announce_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Reusable buffer for refills
        let mut refill_buffer = vec![0u8; bytes_per_packet * 4];
        let mut packets_sent = 0u64;

        // Reusable buffer for RTP packet to avoid allocations
        let mut rtp_packet_buffer = Vec::with_capacity(bytes_per_packet + 64);

        // Reusable buffer for samples to avoid allocations
        let mut samples_buffer = Vec::with_capacity(bytes_per_packet / 2);

        // Reusable buffer for encoding output to avoid allocations
        let mut encoding_buffer = vec![0u8; 4096];

        // Subscribe to connection events so incoming RTCP RetransmitRequest (0xD5)
        // packets are answered immediately from our outgoing packet buffer.
        let mut event_rx = self.connection.subscribe_events();

        loop {
            tokio::select! {
                // Incoming connection events (RetransmitRequest 0xD5)
                ev = async {
                    match event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok(crate::connection::ConnectionEvent::RetransmitRequest {
                        seq_start,
                        count,
                    }) = ev
                    {
                        self.send_retransmit(seq_start, count).await;
                    }
                }

                // Audio packet processing
                _ = audio_interval.tick() => {
                    // Read from buffer
                    let mut bytes_read = self.buffer.read(&mut packet_data);
                    tracing::trace!(
                        "Read {} bytes from buffer, available={}",
                        bytes_read,
                        self.buffer.available()
                    );

                    if bytes_read == 0 {
                        // Try to fill buffer
                        let n = source
                            .read(&mut refill_buffer)
                            .map_err(|e| AirPlayError::IoError {
                                message: "Read failed".to_string(),
                                source: Some(Box::new(e)),
                            })?;

                        if n == 0 {
                            // EOF
                            tracing::debug!("Source EOF after {} packets sent", packets_sent);
                            *self.state.write().await = StreamerState::Finished;
                            return Ok(());
                        }

                        self.buffer.write(&refill_buffer[..n]);

                        // Try to read again from the refilled buffer
                        bytes_read = self.buffer.read(&mut packet_data);
                    }

                    // Pad if needed
                    if bytes_read < bytes_per_packet {
                        packet_data[bytes_read..].fill(0);
                    }

                    // Encode payload
                    let encoded_payload: Cow<'_, [u8]> = {
                        match codec_type {
                            AudioCodec::Alac => {
                                if self.format.sample_format == crate::audio::SampleFormat::I24 {
                                    crate::audio::alac24::encode_alac_24bit_stereo_verbatim(
                                        &packet_data,
                                        frames_per_packet,
                                        &mut encoding_buffer,
                                    );
                                    Cow::Borrowed(&encoding_buffer[..])
                                } else {
                                    let mut encoder_guard = self.encoder.lock().await;
                                    if let Some(encoder) = encoder_guard.as_mut() {
                                        // alac-encoder 0.3.0 expects byte slice of PCM data
                                        // and a FormatDescription for that input
                                        let input_format = crate::audio::alac_encoder::FormatDescription::pcm::<i16>(
                                            f64::from(self.format.sample_rate.as_u32()),
                                            u32::from(self.format.channels.channels()),
                                        );

                                        // Ensure encoding buffer has enough capacity
                                        if encoding_buffer.len() < 4096 {
                                            encoding_buffer.resize(4096, 0);
                                        }

                                        let size = encoder.encode(
                                            &input_format,
                                            &packet_data,
                                            &mut encoding_buffer,
                                        );
                                        let safe_size = size.min(encoding_buffer.len());
                                        Cow::Borrowed(&encoding_buffer[..safe_size])
                                    } else {
                                        Cow::Borrowed(&packet_data)
                                    }
                                }
                            }
                            AudioCodec::Aac | AudioCodec::AacEld => {
                                let mut encoder_guard = self.encoder_aac.lock().await;
                                if let Some(encoder) = encoder_guard.as_mut() {
                                    // Convert bytes to i16 (Little Endian)
                                    // We assume input is always I16 Little Endian (standard AirPlay/PCM)
                                    samples_buffer.clear();
                                    samples_buffer.extend(
                                        packet_data
                                            .chunks_exact(2)
                                            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]])),
                                    );

                                    match encoder.encode(&samples_buffer) {
                                        Ok(encoded) => {
                                            if codec_type == AudioCodec::Aac {
                                                // AirPlay 2 AAC-LC (ct=4, type=96) carries raw AAC
                                                // frames directly without an RFC 3640 AU header.
                                                Cow::Owned(encoded)
                                            } else {
                                                // AAC-ELD uses mpeg4-generic (RFC 3640) AU header:
                                                // AU-headers-length: 16 bits (0x0010),
                                                // AU-header: size (13 bits) | index (3 bits)
                                                let mut payload =
                                                    Vec::with_capacity(4 + encoded.len());
                                                payload.extend_from_slice(&[0x00, 0x10]);

                                                #[allow(
                                                    clippy::cast_possible_truncation,
                                                    reason = "AAC frame size fits in u16"
                                                )]
                                                let size = encoded.len() as u16;
                                                let header = (size << 3) & 0xFFF8;
                                                payload.extend_from_slice(&header.to_be_bytes());

                                                payload.extend_from_slice(&encoded);
                                                Cow::Owned(payload)
                                            }
                                        }
                                        Err(e) => {
                                            tracing::error!("AAC encoding error: {}", e);
                                            Cow::Borrowed(&packet_data) // Fallback (will likely sound like static)
                                        }
                                    }
                                } else {
                                    Cow::Borrowed(&packet_data)
                                }
                            }
                            AudioCodec::Pcm => {
                                // AirPlay RTP L16/L24 PCM (ct=1) is big-endian (network byte order,
                                // RFC 3551 / RFC 3190). Internal AudioSource buffers are
                                // little-endian.
                                match self.format.sample_format {
                                    crate::audio::SampleFormat::I16 => {
                                        encoding_buffer.clear();
                                        encoding_buffer.reserve(packet_data.len());
                                        for pair in packet_data.chunks_exact(2) {
                                            encoding_buffer.push(pair[1]);
                                            encoding_buffer.push(pair[0]);
                                        }
                                        Cow::Borrowed(&encoding_buffer[..])
                                    }
                                    crate::audio::SampleFormat::I24 => {
                                        // AirPlay RTP L24 PCM (ct=1) is big-endian (RFC 3190).
                                        encoding_buffer.clear();
                                        encoding_buffer.reserve(packet_data.len());
                                        for triple in packet_data.chunks_exact(3) {
                                            encoding_buffer.push(triple[2]);
                                            encoding_buffer.push(triple[1]);
                                            encoding_buffer.push(triple[0]);
                                        }
                                        Cow::Borrowed(&encoding_buffer[..])
                                    }
                                    _ => Cow::Borrowed(&packet_data),
                                }
                            }
                            AudioCodec::Opus => Cow::Borrowed(&packet_data),
                        }
                    };

                    // Encrypt and wrap in RTP
                    rtp_packet_buffer.clear();
                    {
                        let mut codec = self.rtp_codec.lock().await;
                        codec
                            .encode_arbitrary_payload(&encoded_payload, &mut rtp_packet_buffer)
                            .map_err(|e| AirPlayError::RtpError {
                                message: e.to_string(),
                            })?;
                    }

                    // Send packet
                    self.send_packet(&rtp_packet_buffer).await?;
                    packets_sent += 1;

                    // Buffer packet for retransmissions
                    if rtp_packet_buffer.len() >= 12 {
                        let seq = u16::from_be_bytes([rtp_packet_buffer[2], rtp_packet_buffer[3]]);
                        let ts = u32::from_be_bytes([
                            rtp_packet_buffer[4],
                            rtp_packet_buffer[5],
                            rtp_packet_buffer[6],
                            rtp_packet_buffer[7],
                        ]);
                        self.packet_buffer
                            .lock()
                            .await
                            .push(crate::protocol::rtp::packet_buffer::BufferedPacket {
                                sequence: seq,
                                timestamp: ts,
                                data: bytes::Bytes::copy_from_slice(&rtp_packet_buffer),
                            });
                    }
                    if packets_sent == 1 {
                        tracing::info!(
                            "First RTP audio packet sent ({} bytes)",
                            rtp_packet_buffer.len()
                        );
                    }
                    if packets_sent % 100 == 0 {
                        tracing::info!("Sent {} RTP packets", packets_sent);
                    }

                    // Refill buffer in background
                    if self.buffer.is_underrunning() {
                        if let Ok(n) = source.read(&mut refill_buffer) {
                            if n > 0 {
                                self.buffer.write(&refill_buffer[..n]);
                            }
                        }
                    }
                }

                // Time Announcement (UDP realtime type=96 only; buffered type=103 uses SETRATEANCHORTIME)
                _ = announce_interval.tick(), if !self.buffered_mode.load(std::sync::atomic::Ordering::Relaxed) => {
                     // Get current RTP timestamp from codec
                    let rtp_ts = self.rtp_codec.lock().await.timestamp();
                    if let Err(e) = self
                        .connection
                        .send_time_announce(rtp_ts, self.format.sample_rate.as_u32())
                        .await
                    {
                        tracing::warn!("Failed to send Time Announce: {}", e);
                    }
                }

                // Command processing
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(StreamerCommand::Pause) => {
                            *self.state.write().await = StreamerState::Paused;
                            // Wait for resume
                            loop {
                                match cmd_rx.recv().await {
                                    Some(StreamerCommand::Resume) => break,
                                    Some(StreamerCommand::Stop) => {
                                        *self.state.write().await = StreamerState::Idle;
                                        return Ok(());
                                    }
                                    _ => {}
                                }
                            }
                            *self.state.write().await = StreamerState::Streaming;
                            // Reset pacing intervals so resuming after a pause does not burst
                            // queued ticks, and immediately re-anchor the receiver timeline.
                            audio_interval.reset();
                            announce_interval.reset();
                            let rtp_ts = self.rtp_codec.lock().await.timestamp();
                            if let Err(e) = self
                                .connection
                                .send_time_announce(rtp_ts, self.format.sample_rate.as_u32())
                                .await
                            {
                                tracing::warn!("Failed to send resume Time Announce: {}", e);
                            }
                        }
                        Some(StreamerCommand::Stop) => {
                            *self.state.write().await = StreamerState::Idle;
                            return Ok(());
                        }
                        #[allow(clippy::collapsible_match, reason = "Collapsing introduces non-exhaustive pattern")]
                        Some(StreamerCommand::Seek(pos)) => {
                            if source.is_seekable() {
                                source.seek(pos).map_err(|e| AirPlayError::IoError {
                                    message: "Seek failed".to_string(),
                                    source: Some(Box::new(e)),
                                })?;
                                self.buffer.clear();
                                self.fill_buffer(&mut source)?;
                            }
                        }
                        Some(StreamerCommand::Retransmit(seq_start, count)) => {
                            self.send_retransmit(seq_start, count).await;
                        }
                        None => {
                            // Channel closed
                            tracing::debug!("Command channel closed, stopping streamer");
                            *self.state.write().await = StreamerState::Idle;
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Look up requested sequence numbers in the outgoing packet buffer and
    /// retransmit them via both RTCP `RetransmitResponse` (`0x80 0xD6`) on the
    /// control channel and the original RTP packet on the audio channel.
    async fn send_retransmit(&self, seq_start: u16, count: u16) {
        let packets_to_send: Vec<(bytes::Bytes, Vec<u8>)> = {
            let buffer = self.packet_buffer.lock().await;
            buffer
                .get_range(seq_start, count)
                .map(|p| {
                    // Retransmit response is [0x80, 0xD6, length_hi, length_lo, ...original packet]
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "Packet size is constrained by MTU (typically ~1500 bytes) \
                                  fitting well within u16 words"
                    )]
                    let len_words = (p.data.len() / 4) as u16;
                    let mut response = Vec::with_capacity(4 + p.data.len());
                    response.push(0x80);
                    response.push(0xD6);
                    response.extend_from_slice(&len_words.to_be_bytes());
                    response.extend_from_slice(&p.data);
                    (p.data.clone(), response)
                })
                .collect()
        };

        tracing::info!(
            "Retransmitting {} packet(s) for seq_start={} count={}",
            packets_to_send.len(),
            seq_start,
            count
        );
        for (raw_rtp, rtcp_resp) in packets_to_send {
            // AirPort Express (AirTunes/366.0) recovers lost packets seamlessly when the
            // original encrypted RTP packet is resent on the audio socket, while RAOP/Shairport
            // receivers expect the 0x80 0xD6 RetransmitResponse wrapper on the control socket.
            if let Err(e) = self.connection.send_rtp_audio(&raw_rtp).await {
                tracing::debug!("Failed to resend RTP packet on audio socket: {e}");
            }
            if let Err(e) = self.connection.send_rtcp_control(&rtcp_resp).await {
                tracing::warn!("Failed to send retransmit packet: {e}");
            }
        }
    }

    /// Send an RTP packet
    async fn send_packet(&self, packet: &[u8]) -> Result<(), AirPlayError> {
        tracing::trace!("Sending RTP packet: {} bytes", packet.len());
        self.connection.send_rtp_audio(packet).await?;
        Ok(())
    }

    /// Pause streaming
    ///
    /// # Errors
    ///
    /// Returns error if streamer is not running
    pub async fn pause(&self) -> Result<(), AirPlayError> {
        self.cmd_tx
            .send(StreamerCommand::Pause)
            .await
            .map_err(|_| AirPlayError::InvalidState {
                message: "Streamer not running".to_string(),
                current_state: "unknown".to_string(),
            })
    }

    /// Retransmit lost packets
    ///
    /// # Errors
    ///
    /// Returns error if streamer is not running
    pub async fn retransmit(&self, seq_start: u16, count: u16) -> Result<(), AirPlayError> {
        self.cmd_tx
            .send(StreamerCommand::Retransmit(seq_start, count))
            .await
            .map_err(|_| AirPlayError::InvalidState {
                message: "Streamer not running".to_string(),
                current_state: "unknown".to_string(),
            })
    }

    /// Resume streaming
    ///
    /// # Errors
    ///
    /// Returns error if streamer is not running
    pub async fn resume(&self) -> Result<(), AirPlayError> {
        self.cmd_tx
            .send(StreamerCommand::Resume)
            .await
            .map_err(|_| AirPlayError::InvalidState {
                message: "Streamer not running".to_string(),
                current_state: "unknown".to_string(),
            })
    }

    /// Stop streaming
    ///
    /// # Errors
    ///
    /// Returns error if streamer is not running
    pub async fn stop(&self) -> Result<(), AirPlayError> {
        self.cmd_tx
            .send(StreamerCommand::Stop)
            .await
            .map_err(|_| AirPlayError::InvalidState {
                message: "Streamer not running".to_string(),
                current_state: "unknown".to_string(),
            })
    }

    /// Seek to position
    ///
    /// # Errors
    ///
    /// Returns error if streamer is not running
    pub async fn seek(&self, position: Duration) -> Result<(), AirPlayError> {
        self.cmd_tx
            .send(StreamerCommand::Seek(position))
            .await
            .map_err(|_| AirPlayError::InvalidState {
                message: "Streamer not running".to_string(),
                current_state: "unknown".to_string(),
            })
    }

    /// Set codec to ALAC
    pub async fn use_alac(&self) {
        // FRAMES_PER_PACKET (352) fits in u32
        #[allow(
            clippy::cast_possible_truncation,
            reason = "FRAMES_PER_PACKET fits in u32"
        )]
        let format = crate::audio::alac_encoder::FormatDescription::alac(
            f64::from(self.format.sample_rate.as_u32()),
            Self::FRAMES_PER_PACKET as u32,
            u32::from(self.format.channels.channels()),
        );
        *self.encoder.lock().await = Some(crate::audio::alac_encoder::AlacEncoder::new(&format));
        *self.encoder_aac.lock().await = None;
        *self.codec_type.write().await = AudioCodec::Alac;
    }

    /// Set codec to AAC
    ///
    /// # Panics
    ///
    /// Panics if the AAC encoder cannot be initialized (e.g. invalid parameters).
    pub async fn use_aac(&self, bitrate: u32) {
        // Standard AAC-LC: 44100Hz, Stereo
        let encoder = AacEncoder::new(
            self.format.sample_rate.as_u32(),
            u32::from(self.format.channels.channels()),
            bitrate,
            fdk_aac::enc::AudioObjectType::Mpeg4LowComplexity,
        )
        .expect("Failed to initialize AAC encoder");

        *self.encoder_aac.lock().await = Some(encoder);
        *self.encoder.lock().await = None;
        *self.codec_type.write().await = AudioCodec::Aac;
    }

    /// Set codec to AAC-ELD
    ///
    /// # Panics
    ///
    /// Panics if the AAC encoder cannot be initialized (e.g. invalid parameters).
    pub async fn use_aac_eld(&self, bitrate: u32) {
        // AAC-ELD: 44100Hz, Stereo
        let encoder = AacEncoder::new(
            self.format.sample_rate.as_u32(),
            u32::from(self.format.channels.channels()),
            bitrate,
            fdk_aac::enc::AudioObjectType::Mpeg4EnhancedLowDelay,
        )
        .expect("Failed to initialize AAC-ELD encoder");

        *self.encoder_aac.lock().await = Some(encoder);
        *self.encoder.lock().await = None;
        *self.codec_type.write().await = AudioCodec::AacEld;
    }

    /// Set codec to PCM (default)
    pub async fn use_pcm(&self) {
        *self.encoder.lock().await = None;
        *self.encoder_aac.lock().await = None;
        *self.codec_type.write().await = AudioCodec::Pcm;
    }
}
