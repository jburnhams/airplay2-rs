//! RAOP timing protocol implementation

use super::packet::RtpDecodeError;
use super::timing::NtpTimestamp;

/// Timing request packet (sent every 3 seconds)
#[derive(Debug, Clone)]
pub struct RaopTimingRequest {
    /// Reference time (when we sent this request)
    pub reference_time: NtpTimestamp,
}

impl RaopTimingRequest {
    /// Packet size
    pub const SIZE: usize = 32;

    /// Create new timing request
    #[must_use]
    pub fn new() -> Self {
        Self {
            reference_time: NtpTimestamp::now(),
        }
    }

    /// A request whose reference/transmit field is zero.
    ///
    /// Used by the sender's own timing probe, which records its departure time
    /// locally (`RaopTiming::departure_time`) rather than trusting the echo.
    #[must_use]
    pub fn with_zero_reference() -> Self {
        Self {
            reference_time: NtpTimestamp::default(),
        }
    }

    /// Encode to bytes
    #[must_use]
    pub fn encode(&self, sequence: u16) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::SIZE);

        // RTP header (no SSRC)
        buf.push(0x80); // V=2
        buf.push(0xD2); // M=1, PT=0x52

        buf.extend_from_slice(&sequence.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes()); // Timestamp (unused)

        // Reference time
        buf.extend_from_slice(&self.reference_time.encode());

        // Receive time (0 for request)
        buf.extend_from_slice(&[0u8; 8]);

        // Send time (same as reference for request)
        buf.extend_from_slice(&self.reference_time.encode());

        buf
    }
}

impl Default for RaopTimingRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Timing response packet (from server)
#[derive(Debug, Clone)]
pub struct RaopTimingResponse {
    /// Original reference time (from our request)
    pub reference_time: NtpTimestamp,
    /// Time server received our request
    pub receive_time: NtpTimestamp,
    /// Time server sent this response
    pub send_time: NtpTimestamp,
}

impl RaopTimingResponse {
    /// Decode from bytes
    ///
    /// # Errors
    ///
    /// Returns `RtpDecodeError` if buffer is too small
    pub fn decode(buf: &[u8]) -> Result<Self, RtpDecodeError> {
        if buf.len() < 32 {
            return Err(RtpDecodeError::BufferTooSmall {
                needed: 32,
                have: buf.len(),
            });
        }
        if buf[1] & 0x7f != 0x53 {
            return Err(RtpDecodeError::UnknownPayloadType(buf[1]));
        }

        // Skip header (8 bytes)
        let reference_time = NtpTimestamp::decode(&buf[8..16]);
        let receive_time = NtpTimestamp::decode(&buf[16..24]);
        let send_time = NtpTimestamp::decode(&buf[24..32]);

        Ok(Self {
            reference_time,
            receive_time,
            send_time,
        })
    }

    /// Build a reply to a receiver's timing request.
    ///
    /// Classic RAOP requires the sender to act as a timing server. The response
    /// echoes the receiver's request transmit timestamp and supplies the two
    /// local timestamps used by the exchange.
    ///
    /// # Errors
    /// Returns an error if `request` is too short or is not a timing request.
    pub fn respond_to(
        request: &[u8],
        receive_time: NtpTimestamp,
        send_time: NtpTimestamp,
    ) -> Result<Vec<u8>, RtpDecodeError> {
        if request.len() < 32 {
            return Err(RtpDecodeError::BufferTooSmall {
                needed: 32,
                have: request.len(),
            });
        }
        if request[1] & 0x7f != 0x52 {
            return Err(RtpDecodeError::UnknownPayloadType(request[1]));
        }
        let mut response = vec![0u8; 32];
        response[0] = request[0];
        response[1] = 0x80 | 0x53;
        response[2..4].copy_from_slice(&request[2..4]);
        response[8..16].copy_from_slice(&request[24..32]);
        response[16..24].copy_from_slice(&receive_time.encode());
        response[24..32].copy_from_slice(&send_time.encode());
        Ok(response)
    }

    /// Calculate clock offset using the response's reference timestamp.
    #[must_use]
    pub fn calculate_offset(&self, client_receive: NtpTimestamp) -> i64 {
        self.calculate_offset_since(client_receive, self.reference_time)
    }

    /// Calculate clock offset with the locally recorded request departure.
    #[must_use]
    pub fn calculate_offset_since(
        &self,
        client_receive: NtpTimestamp,
        local_departure: NtpTimestamp,
    ) -> i64 {
        #[allow(
            clippy::cast_possible_wrap,
            reason = "Timestamp values converted to microseconds fit within i64 for typical \
                      operation"
        )]
        let t1 = local_departure.to_micros() as i64;
        #[allow(
            clippy::cast_possible_wrap,
            reason = "Timestamp values converted to microseconds fit within i64 for typical \
                      operation"
        )]
        let t2 = self.receive_time.to_micros() as i64;
        #[allow(
            clippy::cast_possible_wrap,
            reason = "Timestamp values converted to microseconds fit within i64 for typical \
                      operation"
        )]
        let t3 = self.send_time.to_micros() as i64;
        #[allow(
            clippy::cast_possible_wrap,
            reason = "Timestamp values converted to microseconds fit within i64 for typical \
                      operation"
        )]
        let t4 = client_receive.to_micros() as i64;

        ((t2 - t1) + (t3 - t4)) / 2
    }

    /// Calculate round-trip time using the response's reference timestamp.
    #[must_use]
    pub fn calculate_rtt(&self, client_receive: NtpTimestamp) -> u64 {
        self.calculate_rtt_since(client_receive, self.reference_time)
    }

    /// Calculate round-trip time using a locally recorded request departure.
    #[must_use]
    pub fn calculate_rtt_since(
        &self,
        client_receive: NtpTimestamp,
        local_departure: NtpTimestamp,
    ) -> u64 {
        let t1 = local_departure.to_micros();
        let t2 = self.receive_time.to_micros();
        let t3 = self.send_time.to_micros();
        let t4 = client_receive.to_micros();

        (t4 - t1).saturating_sub(t3 - t2)
    }
}

/// Timing synchronization manager
#[derive(Default)]
pub struct TimingSync {
    /// Sequence number for timing packets
    sequence: u16,
    /// Current clock offset (microseconds)
    offset: i64,
    /// Current RTT (microseconds)
    rtt: u64,
    /// Number of samples for averaging
    sample_count: u32,
    /// Last timing request sent
    last_request: Option<RaopTimingRequest>,
    /// Locally recorded send wall time of the most recent timing request
    departure_time: Option<NtpTimestamp>,
}

impl TimingSync {
    /// Create new timing sync manager
    #[must_use]
    pub fn new() -> Self {
        Self {
            sequence: 0,
            offset: 0,
            rtt: 0,
            sample_count: 0,
            last_request: None,
            departure_time: None,
        }
    }

    /// Get current clock offset
    #[must_use]
    pub fn offset(&self) -> i64 {
        self.offset
    }

    /// Get current RTT
    #[must_use]
    pub fn rtt(&self) -> u64 {
        self.rtt
    }

    /// Create a timing request packet
    pub fn create_request(&mut self) -> Vec<u8> {
        let request = RaopTimingRequest::with_zero_reference();
        self.departure_time = Some(NtpTimestamp::now());
        let data = request.encode(self.sequence);
        self.sequence = self.sequence.wrapping_add(1);
        self.last_request = Some(request);
        data
    }

    /// Process timing response
    ///
    /// # Errors
    ///
    /// Returns `RtpDecodeError` if the response buffer is invalid
    pub fn process_response(&mut self, data: &[u8]) -> Result<(), RtpDecodeError> {
        let receive_time = NtpTimestamp::now();
        // Consume the departure so a duplicate or late reply is not paired with a newer request.
        let departure_time = self.departure_time.take().unwrap_or(receive_time);
        self.process_response_with_timestamps(data, departure_time, receive_time)
    }

    /// Process a response using caller-supplied local timestamps for deterministic tests.
    pub(crate) fn process_response_with_timestamps(
        &mut self,
        data: &[u8],
        departure_time: NtpTimestamp,
        receive_time: NtpTimestamp,
    ) -> Result<(), RtpDecodeError> {
        let response = RaopTimingResponse::decode(data)?;

        let offset = response.calculate_offset_since(receive_time, departure_time);
        let rtt = response.calculate_rtt_since(receive_time, departure_time);

        // Exponential moving average
        if self.sample_count == 0 {
            self.offset = offset;
            self.rtt = rtt;
        } else {
            // α = 0.125 (1/8) for smoothing
            self.offset = self.offset + (offset - self.offset) / 8;
            self.rtt = self.rtt + (rtt.saturating_sub(self.rtt)) / 8;
        }

        self.sample_count += 1;
        Ok(())
    }

    /// Convert local RTP timestamp to synchronized timestamp
    #[must_use]
    #[allow(
        clippy::cast_sign_loss,
        reason = "Casting signed offset to unsigned for wrapping arithmetic is intended"
    )]
    pub fn local_to_remote(&self, local_ts: u32) -> u32 {
        // Adjust by offset (converted to RTP timestamp units)
        // 44100 samples/sec
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Offset in samples fits in i32 for typical clock drift"
        )]
        let offset_samples = (self.offset * 44100 / 1_000_000) as i32;
        local_ts.wrapping_add(offset_samples as u32)
    }

    /// Convert remote RTP timestamp to local timestamp
    #[must_use]
    #[allow(
        clippy::cast_sign_loss,
        reason = "Casting signed offset to unsigned for wrapping arithmetic is intended"
    )]
    pub fn remote_to_local(&self, remote_ts: u32) -> u32 {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Offset in samples fits in i32 for typical clock drift"
        )]
        let offset_samples = (self.offset * 44100 / 1_000_000) as i32;
        remote_ts.wrapping_sub(offset_samples as u32)
    }
}
