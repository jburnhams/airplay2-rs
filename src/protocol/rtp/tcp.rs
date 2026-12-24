//! PulseAudio-shaped gen 1 RAOP TCP framing and synchronization.
//!
//! `PulseAudio` v16.1 (`pulse_raop_send`) prefixes complete RTP packets, including
//! their RTP headers, with `$`, an audio channel byte, and a 16-bit big-endian
//! length. It opens this stream as a separate connection to SETUP's
//! `server_port`; it does not move timing or control onto that socket. The
//! four-byte form also resembles RFC-style interleaving, but the socket and
//! channel contract must not be inferred from generic RTSP/TCP behavior.
//!
//! This module is a transport spike, not a qualified `AirPort` 105.1 surrogate.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read};

use bytes::{Buf, BytesMut};

use super::{NtpTimestamp, PayloadType, RtpDecodeError, RtpHeader};

/// Prefix marking a framed packet.
pub const INTERLEAVED_MARKER: u8 = 0x24;
/// `PulseAudio`'s separate audio socket always uses this channel.
pub const RAOP_AUDIO_CHANNEL: u8 = 0;
/// Marker, channel, and 16-bit length.
pub const FRAME_HEADER_LEN: usize = 4;
/// The fixed RTP header counted by the wire length.
pub const RTP_HEADER_LEN: usize = RtpHeader::SIZE;
/// Largest representable complete RTP packet, including the RTP header.
pub const MAX_RTP_PACKET_LEN: usize = u16::MAX as usize;
/// Bytes consumed by the Pulse-style 28-byte UDP synchronization packet.
pub const PULSE_SYNC_LEN: usize = 28;
/// Bytes consumed by each incremental socket read.
const READ_CHUNK_LEN: usize = 4096;

/// Framing failures. All length limits include the complete RTP packet.
#[derive(Debug, thiserror::Error)]
pub enum TcpFramingError {
    /// Fewer than 12 RTP-header bytes were supplied.
    #[error("complete RTP packet must contain at least {RTP_HEADER_LEN} header bytes; got {0}")]
    PacketTooShort(usize),
    /// The packet exceeds the caller's budget or the 16-bit wire length.
    #[error("complete RTP packet length {length} exceeds limit {limit}")]
    PacketTooLong {
        /// Offered or received length, excluding the framing prefix.
        length: usize,
        /// Configured complete-packet limit.
        limit: usize,
    },
    /// A read would exceed the retained byte budget (`3 * (4 + limit)`).
    #[error("TCP read ({read} bytes) exceeds retained byte budget ({budget})")]
    ReadBudgetExceeded { read: usize, budget: usize },
    #[error("expected 0x24 framing marker; got 0x{0:02x}")]
    InvalidMarker(u8),
    /// A control socket or generic interleaved channel is not RAOP audio.
    #[error("expected RAOP audio channel 0; got {0}")]
    InvalidChannel(u8),
    /// A configured decode budget is impossible.
    #[error("RTP decode limit {0} is outside {RTP_HEADER_LEN}..={MAX_RTP_PACKET_LEN}")]
    InvalidLimit(usize),
    /// The packet cannot represent this fixed-header legacy audio profile.
    #[error("framed RTP packet has an unsupported profile: {0}")]
    UnsupportedRtp(String),
    /// The legacy UDP recovery wrapper is not a nested RTP audio packet.
    #[error("invalid legacy UDP retransmission wrapper: {0}")]
    InvalidRetransmission(&'static str),
    /// Parsed RTP header after the four-byte framing prefix.
    #[error("invalid complete RTP packet: {0}")]
    Rtp(#[from] RtpDecodeError),
    /// EOF with a retained partial prefix or packet is an error, not a packet.
    #[error("stream ended with {0} bytes of an incomplete framed RTP packet")]
    UnexpectedEof(usize),
    /// An underlying socket read or write failed.
    #[error("TCP I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// A decoded packet whose length includes, rather than excludes, its RTP header.
#[derive(Clone)]
pub struct FramedRaopPacket {
    channel: u8,
    header: RtpHeader,
    packet: Vec<u8>,
}

impl std::fmt::Debug for FramedRaopPacket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FramedRaopPacket")
            .field("channel", &self.channel)
            .field("framed_len", &self.packet.len())
            .finish_non_exhaustive()
    }
}

impl FramedRaopPacket {
    /// Interleaving channel; this spike accepts only channel zero.
    #[must_use]
    pub fn channel(&self) -> u8 {
        self.channel
    }
    /// Header decoded from bytes after the framing prefix.
    #[must_use]
    pub fn header(&self) -> &RtpHeader {
        &self.header
    }
    /// Complete, unmodified RTP packet (header plus audio body).
    #[must_use]
    pub fn complete_packet(&self) -> &[u8] {
        &self.packet
    }
    /// Consume the framing object without losing any RTP bytes.
    #[must_use]
    pub fn into_complete_packet(self) -> Vec<u8> {
        self.packet
    }
    /// Byte count represented by the wire length field, excluding four prefix bytes.
    #[must_use]
    pub fn framed_len(&self) -> usize {
        self.packet.len()
    }
}

/// Encode one legacy ALAC stereo Channel Pair Element in its uncompressed form.
///
/// `PulseAudio` 16.1 writes this form for ordinary source PCM. The explicit
/// 32-bit sample count is included so each block may contain exactly 352
/// stereo frames. This is an ALAC escape frame, not PCM relabelled as RTP audio.
/// All samples are valid native signed16 stereo PCM supplied by the caller.
///
/// # Errors
/// Rejects odd/misaligned PCM, empty input, or a sample count beyond `u32`.
pub fn pulse_alac_stereo_escape(pcm: &[u8]) -> std::io::Result<Vec<u8>> {
    if pcm.is_empty() || pcm.len() % 4 != 0 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "ALAC stereo escape requires nonempty native signed16 stereo PCM",
        ));
    }
    let frames = u32::try_from(pcm.len() / 4)
        .map_err(|_| std::io::Error::other("ALAC stereo escape exceeds u32 frame count"))?;
    let bits = 58usize
        .checked_add(pcm.len() * 8)
        .ok_or_else(|| std::io::Error::other("ALAC escape bit budget overflow"))?;
    let mut encoded = vec![0u8; bits.div_ceil(8)];
    let mut position = 0usize;
    let mut put = |value: u32, count: usize| {
        for index in (0..count).rev() {
            let bit = ((value >> index) & 1) as u8;
            encoded[position / 8] |= bit << (7 - position % 8);
            position += 1;
        }
    };
    put(1, 3); // Channel Pair Element.
    put(0, 4); // Element instance tag.
    put(0, 12); // Unused ALAC element header bits.
    put(1, 1); // Explicit sample count is present.
    put(0, 2); // No shifted tail bits.
    put(1, 1); // Uncompressed ALAC escape.
    put(frames, 32);
    for sample in pcm.chunks_exact(2) {
        put(u32::from(u16::from_ne_bytes([sample[0], sample[1]])), 16);
    }
    put(7, 3); // ID_END.
    Ok(encoded)
}

fn validate_packet(packet: &[u8], limit: usize) -> Result<RtpHeader, TcpFramingError> {
    validate_limit(limit)?;
    if packet.len() < RTP_HEADER_LEN {
        return Err(TcpFramingError::PacketTooShort(packet.len()));
    }
    if packet.len() > limit {
        return Err(TcpFramingError::PacketTooLong {
            length: packet.len(),
            limit,
        });
    }
    let header = RtpHeader::decode(packet)?;
    if header.padding
        || header.extension
        || header.csrc_count != 0
        || !matches!(
            header.payload_type,
            PayloadType::AudioRealtime | PayloadType::AudioBuffered
        )
    {
        return Err(TcpFramingError::UnsupportedRtp(format!(
            "padding={}, extension={}, csrc_count={}, payload={:?}",
            header.padding, header.extension, header.csrc_count, header.payload_type
        )));
    }
    Ok(header)
}

fn validate_limit(limit: usize) -> Result<(), TcpFramingError> {
    if (RTP_HEADER_LEN..=MAX_RTP_PACKET_LEN).contains(&limit) {
        Ok(())
    } else {
        Err(TcpFramingError::InvalidLimit(limit))
    }
}

/// Prefix a complete RTP packet with `[0x24, 0x00, len_hi, len_lo]`.
///
/// # Errors
/// Returns an error for a short, oversized, or non-audio/extended RTP packet.
pub fn frame_raop_audio(packet: &[u8]) -> Result<Vec<u8>, TcpFramingError> {
    frame_raop_audio_with_limit(packet, MAX_RTP_PACKET_LEN)
}

/// [`frame_raop_audio`] with an explicit complete-packet budget.
///
/// # Errors
/// See [`frame_raop_audio`] and [`TcpFramingError::InvalidLimit`].
pub fn frame_raop_audio_with_limit(
    packet: &[u8],
    limit: usize,
) -> Result<Vec<u8>, TcpFramingError> {
    validate_packet(packet, limit)?;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "enforced wire limit is u16::MAX"
    )]
    let length = packet.len() as u16;
    let mut framed = Vec::with_capacity(FRAME_HEADER_LEN + packet.len());
    framed.extend_from_slice(&[INTERLEAVED_MARKER, RAOP_AUDIO_CHANNEL]);
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(packet);
    Ok(framed)
}

fn validate_prefix(buffer: &[u8], limit: usize) -> Result<(), TcpFramingError> {
    if buffer[0] != INTERLEAVED_MARKER {
        return Err(TcpFramingError::InvalidMarker(buffer[0]));
    }
    if buffer[1] != RAOP_AUDIO_CHANNEL {
        return Err(TcpFramingError::InvalidChannel(buffer[1]));
    }
    let length = usize::from(u16::from_be_bytes([buffer[2], buffer[3]]));
    if length < RTP_HEADER_LEN {
        return Err(TcpFramingError::PacketTooShort(length));
    }
    if length > limit {
        return Err(TcpFramingError::PacketTooLong { length, limit });
    }
    Ok(())
}

/// Remove exactly the four-byte UDP recovery header from `RaopStreamer`.
///
/// Ordinary framed RTP decoding intentionally rejects payload type `0x56`.
/// TCP recovery sends the original nested audio RTP, never this UDP wrapper.
/// This is a bounded test-spike behavior, not an `AirPort` 105.1 hardware claim.
///
/// # Errors
/// Rejects an incorrect UDP header, sequence mismatch, or invalid nested audio packet.
pub fn recover_original_retransmission(response: &[u8]) -> Result<&[u8], TcpFramingError> {
    if response.len() < FRAME_HEADER_LEN + RTP_HEADER_LEN {
        return Err(TcpFramingError::InvalidRetransmission("truncated packet"));
    }
    if response[..2] != [0x80, 0xd6] {
        return Err(TcpFramingError::InvalidRetransmission(
            "expected exactly 0x80 0xd6",
        ));
    }
    let original = &response[4..];
    let header = validate_packet(original, MAX_RTP_PACKET_LEN)?;
    if response[2..4] != header.sequence.to_be_bytes() {
        return Err(TcpFramingError::InvalidRetransmission(
            "recovery sequence does not match nested RTP",
        ));
    }
    Ok(original)
}

/// Incremental decoder with bounded decoded packets and incomplete-frame bytes.
#[derive(Clone)]
pub struct RaopTcpDecoder {
    buffer: BytesMut,
    /// A bounded queue for coalesced frames read from the TCP stream.
    ready: VecDeque<FramedRaopPacket>,
    limit: usize,
}

impl std::fmt::Debug for RaopTcpDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RaopTcpDecoder")
            .field("ready_packets", &self.ready.len())
            .field("buffered_len", &self.buffer.len())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl Default for RaopTcpDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl RaopTcpDecoder {
    /// Decode at most 65,535 RTP bytes, including 12 RTP header bytes.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(MAX_RTP_PACKET_LEN)
    }

    /// Create a decoder with a smaller exact packet budget.
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        debug_assert!((RTP_HEADER_LEN..=MAX_RTP_PACKET_LEN).contains(&limit));
        Self {
            buffer: BytesMut::with_capacity(FRAME_HEADER_LEN + limit),
            ready: VecDeque::new(),
            limit,
        }
    }

    /// Create a decoder, checking the supplied packet budget.
    ///
    /// # Errors
    /// Returns an error if the limit is outside `12..=65535`.
    pub fn try_with_limit(limit: usize) -> Result<Self, TcpFramingError> {
        validate_limit(limit)?;
        Ok(Self::with_limit(limit))
    }

    /// Bytes retained only for an incomplete frame, bounded by `4 + limit`.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Discard a partial or decoded packet before abandoning the stream.
    /// A framing error is permanent for that stream; do not treat reset as resync.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.ready.clear();
    }

    fn retained_wire_bytes(&self) -> usize {
        self.ready
            .iter()
            .map(|packet| FRAME_HEADER_LEN + packet.packet.len())
            .sum::<usize>()
            + self.buffer.len()
    }

    /// Buffer arbitrary fragments, preserving every accepted byte.
    ///
    /// Up to two complete packets and a partial third frame can be retained.
    /// The prefix is counted for every queued packet. No caller input can cause
    /// a length assertion; invalid data or an exceeded budget is an explicit error.
    ///
    /// # Errors
    /// Returns an error for invalid framing, an invalid RTP profile, or an exceeded queue budget.
    pub fn push(&mut self, input: &[u8]) -> Result<(), TcpFramingError> {
        // Decode complete, valid packets first, but never scan for boundaries.
        self.extract()?;
        if self.buffer.len() >= FRAME_HEADER_LEN {
            self.packet_len()?;
        } else if self.buffer.is_empty() && input.len() >= FRAME_HEADER_LEN {
            validate_prefix(input, self.limit)?;
        }

        let retained = 3usize
            .saturating_mul(FRAME_HEADER_LEN + self.limit)
            .saturating_sub(self.retained_wire_bytes());
        if input.len() > retained {
            return Err(TcpFramingError::ReadBudgetExceeded {
                read: input.len(),
                budget: retained,
            });
        }
        self.buffer.extend_from_slice(input);
        self.extract()
    }

    fn extract(&mut self) -> Result<(), TcpFramingError> {
        while self.ready.len() < 2 {
            let Some(length) = self.packet_len()? else {
                break;
            };
            let end = FRAME_HEADER_LEN + length;
            if self.buffer.len() < end {
                break;
            }
            let packet = self.buffer[FRAME_HEADER_LEN..end].to_vec();
            let header = validate_packet(&packet, self.limit)?;
            self.buffer.advance(end);
            self.ready.push_back(FramedRaopPacket {
                channel: RAOP_AUDIO_CHANNEL,
                header,
                packet,
            });
        }
        Ok(())
    }

    fn packet_len(&self) -> Result<Option<usize>, TcpFramingError> {
        if self.buffer.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        validate_prefix(&self.buffer, self.limit)?;
        Ok(Some(usize::from(u16::from_be_bytes([
            self.buffer[2],
            self.buffer[3],
        ]))))
    }

    /// Return one decoded packet, or `None` when more input bytes are required.
    ///
    /// # Errors
    /// Returns an error if buffered bytes encode an invalid or oversized frame.
    pub fn next_packet(&mut self) -> Result<Option<FramedRaopPacket>, TcpFramingError> {
        self.extract()?;
        Ok(self.ready.pop_front())
    }

    /// Read a complete packet, supporting partial and coalesced TCP reads.
    ///
    /// Each socket read is limited to 4096 bytes and buffered storage to the
    /// configured packet bound. `Ok(None)` means an orderly EOF between packets;
    /// EOF within a prefix or packet is an error. This function blocks in the
    /// caller's I/O model; put a deadline around it where appropriate.
    ///
    /// # Errors
    /// Rejects malformed/oversized input, I/O failure, or a truncated final packet.
    pub fn read_framed_packet<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<FramedRaopPacket>, TcpFramingError> {
        if let Some(packet) = self.next_packet()? {
            return Ok(Some(packet));
        }
        let mut chunk = [0u8; READ_CHUNK_LEN];
        loop {
            let count = reader.read(&mut chunk)?;
            if count == 0 {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                return Err(TcpFramingError::UnexpectedEof(self.buffer.len()));
            }
            self.push(&chunk[..count])?;
            if let Some(packet) = self.next_packet()? {
                return Ok(Some(packet));
            }
        }
    }

    /// Convert a framing error into an I/O error for a std-socket boundary.
    #[must_use]
    pub fn into_io_error(error: TcpFramingError) -> std::io::Error {
        std::io::Error::new(ErrorKind::InvalidData, error)
    }
}

/// PulseAudio-shaped UDP sync, kept out of the TCP audio stream.
///
/// The standard RTCP length field is `0x0007`. This is deliberately separate
/// from the existing UDP sender's sequence-field variation. The last 32 bits
/// contain the NTP-style latency fields used by `PulseAudio` and `node_airtunes2`;
/// they are not a compatibility claim about `AirPort` 105.1 playback quality.
#[derive(Debug, Clone, Copy)]
pub struct PulseRaopSync {
    /// `PulseAudio` sets the first-sync extension bit (`0x90`).
    pub first: bool,
    /// Extended sequence supplied by the media clock owner.
    pub extended_sequence: u32,
    /// RTP time of the next audio packet.
    pub next_rtp_timestamp: u32,
    /// Wall-clock timestamp paired with this sync.
    pub ntp_time: NtpTimestamp,
    /// High 32 bits (seconds word) of the receiver-buffer latency timestamp.
    pub latency_seconds: u32,
    /// Low 32 bits (fraction word) of the receiver-buffer latency timestamp.
    pub latency_fraction: u32,
}

impl PulseRaopSync {
    /// Serialize exactly 28 bytes for UDP control transmission.
    #[must_use]
    pub fn encode(&self) -> [u8; PULSE_SYNC_LEN] {
        let mut packet = [0u8; PULSE_SYNC_LEN];
        packet[0] = if self.first { 0x90 } else { 0x80 };
        packet[1] = 0xd4;
        packet[2..4].copy_from_slice(&0x0007u16.to_be_bytes());
        packet[4..8].copy_from_slice(&self.extended_sequence.to_be_bytes());
        packet[8..16].copy_from_slice(&self.ntp_time.encode());
        packet[16..20].copy_from_slice(&self.next_rtp_timestamp.to_be_bytes());
        packet[20..24].copy_from_slice(&self.latency_seconds.to_be_bytes());
        packet[24..28].copy_from_slice(&self.latency_fraction.to_be_bytes());
        packet
    }
}
