//! Control port receiver
//!
//! Handles sync packets and retransmission requests on the control UDP port.

use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// Control packet types
const PACKET_TYPE_SYNC: u8 = 0x54;
const PACKET_TYPE_RETRANSMIT_REQUEST: u8 = 0x55;
const PACKET_TYPE_RETRANSMIT_RESPONSE: u8 = 0x56;

/// Sync packet from sender
#[derive(Debug, Clone)]
pub struct SyncPacket {
    /// Extension bit
    pub extension: bool,
    /// RTP timestamp at next packet
    pub rtp_timestamp: u32,
    /// NTP timestamp (when sent)
    pub ntp_timestamp: u64,
    /// RTP timestamp at NTP time
    pub rtp_timestamp_at_ntp: u32,
}

/// Retransmit request (we receive these; respond on control port)
#[derive(Debug, Clone)]
pub struct RetransmitRequest {
    /// First sequence number to retransmit
    pub first_seq: u16,
    /// Number of packets to retransmit
    pub count: u16,
}

/// Events from control port
#[derive(Debug, Clone)]
pub enum ControlEvent {
    /// Sync packet
    Sync(SyncPacket),
    /// Retransmit request
    RetransmitRequest(RetransmitRequest),
    /// Recovered full RTP packet, carried with sequence 0x56.
    RetransmitResponse(Vec<u8>),
}

/// Control port receiver
pub struct ControlReceiver {
    socket: Arc<UdpSocket>,
    event_tx: mpsc::Sender<(ControlEvent, std::net::SocketAddr)>,
}

impl ControlReceiver {
    /// Create a new control receiver
    #[must_use]
    pub fn new(
        socket: Arc<UdpSocket>,
        event_tx: mpsc::Sender<(ControlEvent, std::net::SocketAddr)>,
    ) -> Self {
        Self { socket, event_tx }
    }

    /// Run the receive loop
    ///
    /// # Errors
    /// Returns `std::io::Error` if socket access fails.
    pub async fn run(self) -> Result<(), std::io::Error> {
        let mut buf = [0u8; 8192];

        loop {
            let (len, src) = self.socket.recv_from(&mut buf).await?;

            if len < 8 {
                continue;
            }

            if let Some(event) = Self::parse_packet(&buf[..len]) {
                if self.event_tx.send((event, src)).await.is_err() {
                    break;
                }
            }
        }

        Ok(())
    }

    fn parse_packet(data: &[u8]) -> Option<ControlEvent> {
        if data.len() < 8 {
            return None;
        }

        let packet_type = data[1] & 0x7F;

        match packet_type {
            PACKET_TYPE_RETRANSMIT_RESPONSE if data.len() >= 16 => {
                // 80 D6 seq(2) is followed by the complete original RTP packet.
                // Requiring the nested header and matching sequence prevents the alternate
                // suffix-only shape from being silently parsed with a four-byte offset error.
                let original = &data[4..];
                if original[0] & 0xc0 != 0x80
                    || !matches!(original[1] & 0x7f, 0x60 | 0x61)
                    || original[2..4] != data[2..4]
                {
                    return None;
                }
                Some(ControlEvent::RetransmitResponse(original.to_vec()))
            }
            PACKET_TYPE_SYNC => Self::parse_sync(data),
            PACKET_TYPE_RETRANSMIT_REQUEST => Self::parse_retransmit(data),
            _ => None,
        }
    }

    fn parse_sync(data: &[u8]) -> Option<ControlEvent> {
        // Sync packet format:
        // Byte 0: 0x80 | extension bit
        // Byte 1: 0x54 (marker + type)
        // Bytes 2-3: sequence (ignored)
        // Bytes 4-7: RTP timestamp (next packet)
        // Bytes 8-15: NTP timestamp
        // Bytes 16-19: RTP timestamp at NTP time

        if data.len() < 20 {
            return None;
        }

        let extension = (data[0] & 0x10) != 0;
        let rtp_timestamp = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let ntp_timestamp = u64::from_be_bytes([
            data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
        ]);
        let rtp_timestamp_at_ntp = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);

        Some(ControlEvent::Sync(SyncPacket {
            extension,
            rtp_timestamp,
            ntp_timestamp,
            rtp_timestamp_at_ntp,
        }))
    }

    fn parse_retransmit(data: &[u8]) -> Option<ControlEvent> {
        // Retransmit request format (8-byte UDP control packet):
        // Bytes 0-3: RTP control header
        // Bytes 4-5: First missing sequence
        // Bytes 6-7: Number of missing packets

        // Public RAOP senders use 8-byte requests; an optional 64-bit NTP value
        // after first/count gives an explicitly bounded 16-byte form. The RTP
        // control length counts 32-bit words including this four-byte header.
        // Some RAOP senders write the RTCP length as total words instead of
        // words-minus-one; the public reference's 8-byte example and builder
        // explicitly use 1 and 2. The legacy zero length also remains accepted
        // for the documented 8-byte shape. Its 16-byte builder writes 4.
        // Count always comes from bytes 6..8, never inferred from datagram size.
        let length_matches = matches!(
            (data.len(), u16::from_be_bytes([data[2], data[3]])),
            (8, 0..=2) | (16, 4)
        );
        if data[0] >> 6 != 2 || !length_matches {
            return None;
        }

        let first_seq = u16::from_be_bytes([data[4], data[5]]);
        let count = u16::from_be_bytes([data[6], data[7]]);

        Some(ControlEvent::RetransmitRequest(RetransmitRequest {
            first_seq,
            count,
        }))
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn parses_full_original_recovery_and_rejects_suffix_only_form() {
        let original =
            crate::protocol::rtp::raop::RaopAudioPacket::new(51, 1_352, 44, vec![0x12; 1_408])
                .encode();
        let mut response = vec![0x80, 0xd6, 0, 51];
        response.extend_from_slice(&original);
        match ControlReceiver::parse_packet(&response) {
            Some(ControlEvent::RetransmitResponse(packet)) => assert_eq!(packet, original),
            other => panic!("full original recovery was not parsed: {other:?}"),
        }

        let suffix = [&response[..4], &response[8..]].concat();
        assert!(ControlReceiver::parse_packet(&suffix).is_none());
    }

    #[test]
    fn rejects_nonstandard_recovery_request_length() {
        let request = [0x80, 0xd5, 0, 1, 0, 0, 0, 0, 0, 51, 0, 1];
        assert!(ControlReceiver::parse_packet(&request).is_none());
    }

    #[test]
    fn accepts_optional_timestamp_request_with_first_and_count_at_the_same_offsets() {
        let mut packet = [0x80, 0xd5, 0, 4, 0, 51, 0, 16].to_vec();
        packet.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        match ControlReceiver::parse_packet(&packet) {
            Some(ControlEvent::RetransmitRequest(request)) => {
                assert_eq!(request.first_seq, 51);
                assert_eq!(request.count, 16);
            }
            other => panic!("optional timestamp request not parsed: {other:?}"),
        }
        packet[3] = 1;
        assert!(ControlReceiver::parse_packet(&packet).is_none());
        packet[3] = 4;
        packet.push(0);
        assert!(ControlReceiver::parse_packet(&packet).is_none());
    }
}
