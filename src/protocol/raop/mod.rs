//! RAOP (`AirPlay` 1) protocol implementation

use std::fmt::Write as _;

mod auth;
pub(crate) mod digest;
pub mod encryption;
mod key_exchange;
pub mod session;

#[cfg(test)]
mod tests;

pub use auth::{
    AuthState, CHALLENGE_SIZE, RaopAuthenticator, build_response_message, decode_challenge,
    encode_challenge, generate_challenge, generate_response, generate_response_unprefixed,
    verify_response, verify_response_unprefixed,
};
pub use key_exchange::{AES_IV_SIZE, AES_KEY_SIZE, RaopSessionKeys, parse_session_keys};
pub use session::{RaopRtspSession, RaopSessionState, RaopTcpTransport, RaopTransport};

/// Return control metadata for a deliberate on-host differential trace.
///
/// Request bodies and authentication/key headers are not included. Callers
/// should store resulting addresses/identifiers only in private diagnostics.
#[must_use]
pub fn redacted_request_summary(request: &crate::protocol::rtsp::RtspRequest) -> String {
    let mut summary = format!(
        "{} {}",
        request.method.as_str(),
        request.uri.replace(['\r', '\n'], "?")
    );
    for name in [
        "CSeq",
        "User-Agent",
        "Client-Instance",
        "DACP-ID",
        "Active-Remote",
        "Session",
        "Transport",
        "Range",
        "RTP-Info",
        "Content-Type",
    ] {
        if let Some(value) = request.headers.get(name) {
            write!(summary, " {name}={}", value.replace(['\r', '\n'], "?"))
                .expect("formatting into String is infallible");
        }
    }
    summary
}

#[cfg(test)]
mod redaction_tests {
    use crate::protocol::rtsp::RtspRequest;

    #[test]
    fn trace_excludes_secrets_and_request_bodies() {
        let request =
            RtspRequest::builder(crate::protocol::rtsp::Method::Record, "rtsp://host/stream")
                .header("CSeq", "4")
                .header("Session", "1")
                .header("Authorization", "not-a-real-secret")
                .header("rsaaeskey", "not-a-session-key")
                .body(b"private-body-and-key-material".to_vec())
                .build();
        let summary = super::redacted_request_summary(&request);
        assert!(summary.contains("RECORD rtsp://host/stream CSeq=4 Session=1"));
        assert!(!summary.contains("not-a-real-secret"));
        assert!(!summary.contains("private-body-and-key-material"));
        assert!(!summary.contains("not-a-session-key"));
    }
}
