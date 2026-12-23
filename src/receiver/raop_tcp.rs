//! Legacy RAOP audio framed over a separate TCP connection.
//!
//! The RTSP socket remains RTSP. Only the explicitly negotiated gen-1 draft
//! profile binds this listener; audio arrives on its own connection in
//! `$`, channel-zero, big-endian-length frames. UDP control and timing stay
//! independent services owned by the same playback lifetime.

use std::net::SocketAddr;
use std::sync::Arc;
use std::{fmt, io};

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, watch};

use super::control_receiver::{ControlEvent, SyncPacket};
use crate::protocol::rtp::NtpTimestamp;

/// A receiver-bound legacy TCP audio listener and its UDP service ports.
///
/// This is separate from RTSP. It does not use or modify the RTSP connection.
pub(crate) struct RaopTcpSetup {
    pub(crate) listener: TcpListener,
    pub(crate) control: Arc<UdpSocket>,
    pub(crate) timing: Arc<UdpSocket>,
    pub(crate) record: watch::Receiver<bool>,
}

impl RaopTcpSetup {
    pub(crate) fn server_port(&self) -> io::Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub(crate) fn control_port(&self) -> io::Result<u16> {
        Ok(self.control.local_addr()?.port())
    }

    pub(crate) fn timing_port(&self) -> io::Result<u16> {
        Ok(self.timing.local_addr()?.port())
    }
}

impl fmt::Debug for RaopTcpSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaopTcpSetup")
            .field("local_addr", &self.listener.local_addr())
            .finish_non_exhaustive()
    }
}

/// Parse only the exact legacy draft request, never a profile token.
///
/// Sender control and timing ports are allowed. `Transport::parse` already validates that there are
/// no unknown parameters or malformed ranges. This additional check intentionally rejects omitted
/// `unicast`, `interleaved`, or `mode` tokens and any channel other than 0-1.
pub(crate) fn is_explicit_transport(value: &str) -> bool {
    let mut fields = value.split(';');
    if !fields
        .next()
        .is_some_and(|value| value.eq_ignore_ascii_case("RTP/AVP/TCP"))
    {
        return false;
    }

    let mut unicast = false;
    let mut interleaved = false;
    let mut record = false;
    for field in fields {
        if field.eq_ignore_ascii_case("unicast") {
            if unicast {
                return false;
            }
            unicast = true;
        } else if field.eq_ignore_ascii_case("mode=record") {
            if record {
                return false;
            }
            record = true;
        } else if let Some(range) = field.strip_prefix("interleaved=") {
            if interleaved || parse_channel_zero(range).is_none() {
                return false;
            }
            interleaved = true;
        } else if !["control_port=", "timing_port="].iter().any(|name| {
            field
                .strip_prefix(name)
                // Like the device, any number is taken, even above 65535.
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        }) {
            // A gen 1 also accepts the sender's UDP ports here.
            return false;
        }
    }
    unicast && interleaved && record
}

fn parse_channel_zero(value: &str) -> Option<()> {
    let (first, last) = value.split_once('-')?;
    if last.contains('-')
        || first.parse::<u8>().ok()? != crate::protocol::rtp::tcp::RAOP_AUDIO_CHANNEL
    {
        return None;
    }
    // The request names RTSP's channel pair 0-1. Audio itself is only `$`,0.
    (last.parse::<u8>().ok()? == 1).then_some(())
}

pub(crate) async fn bind(
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    record: watch::Receiver<bool>,
) -> io::Result<RaopTcpSetup> {
    if local_addr.ip().is_loopback() != peer_addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing a mixed loopback/non-loopback audio route",
        ));
    }
    let listener = TcpListener::bind(SocketAddr::new(local_addr.ip(), 0)).await?;
    let control = Arc::new(UdpSocket::bind(SocketAddr::new(local_addr.ip(), 0)).await?);
    let timing = Arc::new(UdpSocket::bind(SocketAddr::new(local_addr.ip(), 0)).await?);
    Ok(RaopTcpSetup {
        listener,
        control,
        timing,
        record,
    })
}

/// Read UDP control in the dedicated TCP circuit without treating an ordinary
/// UDP datagram as audio. A timing request received on control is answered
/// from the separate 521 peer (timing), using the existing native response
/// builder. The caller owns and cancels this task with the playback stream.
pub(crate) async fn run_control(
    control: Arc<UdpSocket>,
    timing: Arc<UdpSocket>,
    sender: mpsc::Sender<(ControlEvent, SocketAddr)>,
) -> io::Result<()> {
    let mut data = [0; 8_192];
    loop {
        let (length, peer) = control.recv_from(&mut data).await?;
        let datagram = &data[..length];
        tracing::debug!(
            length,
            kind = datagram.first().and_then(|_| datagram.get(1)),
            "legacy UDP control datagram"
        );
        if length >= 8 && datagram[0] >> 6 == 2 && datagram[1] & 0x7f == 0x52 {
            if length != crate::protocol::rtp::raop_timing::RaopTimingRequest::SIZE {
                continue;
            }
            let response = crate::protocol::rtp::raop_timing::RaopTimingResponse::respond_to(
                datagram,
                NtpTimestamp::now(),
                NtpTimestamp::now(),
            )
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            timing.send_to(&response, peer).await?;
            continue;
        }
        let Some(event) = parse_control(datagram) else {
            tracing::debug!(length, "legacy UDP control datagram not accepted");
            continue;
        };
        if sender.send((event, peer)).await.is_err() {
            return Ok(());
        }
    }
}

fn parse_control(data: &[u8]) -> Option<ControlEvent> {
    if data.len() < 8 || data[0] >> 6 != 2 {
        return None;
    }
    match data[1] & 0x7f {
        0x54 if data.len() == 20 || data.len() == 28 => {
            let ntp_timestamp = u64::from_be_bytes(data[8..16].try_into().ok()?);
            Some(ControlEvent::Sync(SyncPacket {
                extension: data[0] & 0x10 != 0,
                rtp_timestamp: u32::from_be_bytes(data[4..8].try_into().ok()?),
                ntp_timestamp,
                rtp_timestamp_at_ntp: u32::from_be_bytes(data[16..20].try_into().ok()?),
            }))
        }
        0x55 => {
            let word_length = u16::from_be_bytes(data[2..4].try_into().ok()?);
            if !matches!((data.len(), word_length), (8, 0..=2) | (16, 4)) {
                return None;
            }
            Some(ControlEvent::RetransmitRequest(
                super::control_receiver::RetransmitRequest {
                    first_seq: u16::from_be_bytes([data[4], data[5]]),
                    count: u16::from_be_bytes([data[6], data[7]]),
                },
            ))
        }
        0x56 if data.len() >= 16 => {
            let mut envelope = Vec::with_capacity(data.len());
            envelope.extend_from_slice(&[0x80, 0xd6]);
            envelope.extend_from_slice(&data[2..]);
            Some(ControlEvent::RetransmitResponse(
                crate::protocol::rtp::tcp::recover_original_retransmission(&envelope)
                    .ok()?
                    .to_vec(),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_legacy_transport_is_selected() {
        assert!(is_explicit_transport(
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record"
        ));
        assert!(is_explicit_transport(
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;control_port=2;timing_port=3"
        ));
        assert!(is_explicit_transport(
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;control_port=70000"
        ));
        for value in [
            "RTP/AVP/TCP",
            "RTP/AVP/TCP;unicast;mode=record",
            "RTP/AVP/TCP;unicast;interleaved=1-2;mode=record",
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=play",
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;server_port=2",
            "RTP/AVP/TCP;unicast;unicast;interleaved=0-1;mode=record",
        ] {
            assert!(!is_explicit_transport(value), "accepted {value}");
        }
    }
}
