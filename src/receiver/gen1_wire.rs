//! RTSP framing as a real gen 1 `AirPort Express` (`AirTunes/105.1`) does it.
//!
//! The generic codec is strict where the device is forgiving and the reverse.
//! Every rule here was observed on the device.

use std::net::IpAddr;

use crate::protocol::crypto::RaopRsaPrivateKey;
use crate::protocol::raop::{CHALLENGE_SIZE, decode_challenge, generate_response_unprefixed};
use crate::protocol::rtsp::{Headers, Method, RtspRequest, RtspResponse};

/// Longest header section, including the blank line, the device accepts.
const MAX_HEADERS: usize = 4096;
/// Larger bodies than this are never buffered; the device just waits for them.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// What one pass over the receive buffer produced.
#[derive(Debug)]
pub(crate) enum Decoded {
    /// Wait for more bytes. The device waits forever on some bad input.
    Incomplete,
    /// A request with a method this receiver handles.
    Request(RtspRequest),
    /// A well-formed request with an unknown method: answered 501.
    UnknownMethod(RtspRequest),
    /// The device closes the connection without replying.
    Close,
}

/// Take the next request off `buffer`.
pub(crate) fn decode(buffer: &mut Vec<u8>) -> Decoded {
    // Lines may end in LF alone; a lone CR never ends one.
    let Some(end) = header_end(buffer) else {
        return if buffer.len() > MAX_HEADERS {
            Decoded::Close
        } else {
            Decoded::Incomplete
        };
    };
    if end > MAX_HEADERS {
        return Decoded::Close;
    }
    // The device treats headers as a C string, so a NUL hides the blank line.
    if buffer[..end].contains(&0) {
        return wait_bounded(buffer);
    }
    let text = String::from_utf8_lossy(&buffer[..end]).into_owned();
    // The request line runs to the first LF; among the headers a lone CR also
    // ends a line.
    let (first, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    let lines = rest.split(['\r', '\n']).filter(|line| !line.is_empty());
    let mut request_line = first.split_whitespace();
    // The protocol version, if any, is ignored.
    let (Some(method), Some(uri)) = (request_line.next(), request_line.next()) else {
        return Decoded::Close;
    };
    let mut headers = Headers::new();
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        let name = name.trim();
        // The first of a repeated header wins; lines without a colon are skipped.
        if headers.get(name).is_none() {
            headers.insert(name.to_string(), value.trim().to_string());
        }
    }
    let length = headers.get("Content-Length").map_or(Some(0), atoi);
    let Some(length) = length else {
        return Decoded::Close;
    };
    // The device just waits for a huge body. Do the same, but stay bounded.
    if length > MAX_BODY {
        return wait_bounded(buffer);
    }
    if buffer.len() < end + length {
        return Decoded::Incomplete;
    }
    let body = buffer[end..end + length].to_vec();
    buffer.drain(..end + length);
    let known = method.parse::<Method>();
    if known.is_err() {
        tracing::debug!(method, "unknown RTSP method");
    }
    let request = RtspRequest {
        method: known.unwrap_or(Method::Options),
        uri: uri.to_string(),
        headers,
        body,
    };
    if known.is_ok() {
        Decoded::Request(request)
    } else {
        Decoded::UnknownMethod(request)
    }
}

/// Stay silent, as the device does, but never buffer without limit.
fn wait_bounded(buffer: &[u8]) -> Decoded {
    if buffer.len() > MAX_BODY {
        Decoded::Close
    } else {
        Decoded::Incomplete
    }
}

/// Offset just past the blank line ending the headers.
fn header_end(buffer: &[u8]) -> Option<usize> {
    (0..buffer.len()).find_map(|at| {
        let rest = &buffer[at..];
        if rest.starts_with(b"\n\r\n") {
            Some(at + 3)
        } else if rest.starts_with(b"\n\n") {
            Some(at + 2)
        } else {
            None
        }
    })
}

/// C `atoi` for a length: text reads as zero, a negative value is refused.
fn atoi(value: &str) -> Option<usize> {
    if value.starts_with('-') {
        return None;
    }
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        Some(0)
    } else {
        Some(digits.parse().unwrap_or(usize::MAX))
    }
}

/// The `Apple-Response` for a request, on any method. `Err` means the device
/// would close: the challenge is not exactly 16 bytes of base64.
pub(crate) fn apple_response(
    request: &RtspRequest,
    local_ip: IpAddr,
    private_key: Option<&RaopRsaPrivateKey>,
    mac: Option<&[u8; 6]>,
) -> Result<Option<String>, ()> {
    let Some(challenge) = request.headers.get("Apple-Challenge") else {
        return Ok(None);
    };
    let challenge = decode_challenge(challenge).map_err(|_| ())?;
    if challenge.len() != CHALLENGE_SIZE {
        return Err(());
    }
    let (Some(key), Some(mac)) = (private_key, mac) else {
        return Ok(None);
    };
    generate_response_unprefixed(key, &challenge, &local_ip, mac)
        .map(Some)
        .map_err(|_| ())
}

/// Serialize a reply with the device's header order, names and fixed values.
pub(crate) fn encode(
    request: &RtspRequest,
    response: &RtspResponse,
    apple_response: Option<&str>,
) -> Vec<u8> {
    let status = response.status.as_u16();
    let reason = match status {
        451 => "Parameter Not Understood",
        455 => "Method Not Valid In This State",
        456 => "Header Field Not Valid",
        _ => response.reason.as_str(),
    };
    let mut text = format!("RTSP/1.0 {status} {reason}\r\n");
    let mut line = |name: &str, value: &str| {
        text.push_str(name);
        text.push_str(": ");
        text.push_str(value);
        text.push_str("\r\n");
    };
    for name in [
        "Content-Type",
        "Content-Length",
        "Transport",
        "WWW-Authenticate",
    ] {
        if let Some(value) = response.headers.get(name) {
            line(name, value);
        }
    }
    let ok = response.is_success();
    if ok && request.method == Method::Options {
        line(
            "Public",
            "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, \
             SET_PARAMETER, POST, GET",
        );
    }
    if ok && request.method == Method::Record {
        line("Audio-Latency", "15409");
    }
    if ok && request.method == Method::Flush {
        line("RTP-Info", "rtptime=0");
    }
    if ok && request.method == Method::Setup {
        line("Session", "1");
        line("Audio-Jack-Status", "connected; type=analog");
    }
    line("Server", "AirTunes/105.1");
    // Echoed as sent, and omitted when the request had none.
    if let Some(cseq) = request.headers.get("CSeq") {
        line("CSeq", cseq);
    }
    if let Some(value) = apple_response {
        line("Apple-Response", value);
    }
    text.push_str("\r\n");
    let mut reply = text.into_bytes();
    reply.extend_from_slice(&response.body);
    reply
}

#[cfg(test)]
#[path = "gen1_wire_tests.rs"]
mod tests;
