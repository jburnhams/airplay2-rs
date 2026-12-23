//! RTSP request handlers for the receiver
//!
//! This module provides the logic for handling each RTSP method.
//! Handlers are pure functions that take a request and session state,
//! returning a response. No I/O is performed.

use crate::protocol::rtsp::server_codec::ResponseBuilder;
use crate::protocol::rtsp::transport::TransportHeader;
use crate::protocol::rtsp::{Method, RtspRequest, RtspResponse, StatusCode};
use crate::receiver::announce_handler;
use crate::receiver::session::{ReceiverSession, SessionState, StreamParameters};
use crate::receiver::set_parameter_handler::{self, ParameterUpdate};

/// Result of handling an RTSP request
#[derive(Debug)]
pub struct HandleResult {
    /// Response to send back
    pub response: RtspResponse,
    /// New session state (if changed)
    pub new_state: Option<SessionState>,
    /// Allocated ports (for SETUP)
    pub allocated_ports: Option<AllocatedPorts>,
    pub(crate) raop_tcp: Option<crate::receiver::raop_tcp::RaopTcpSetup>,
    /// Stream parameters parsed from ANNOUNCE
    pub stream_params: Option<StreamParameters>,
    /// Should start streaming (for RECORD)
    pub start_streaming: bool,
    /// Should stop streaming (for TEARDOWN)
    pub stop_streaming: bool,
    /// Parameter updates (from `SET_PARAMETER`)
    pub parameter_updates: Vec<ParameterUpdate>,
}

/// Ports allocated during SETUP
#[derive(Debug, Clone, Copy)]
pub struct AllocatedPorts {
    /// UDP port for audio stream
    pub audio_port: u16,
    /// UDP port for control stream
    pub control_port: u16,
    /// UDP port for timing/sync
    pub timing_port: u16,
    /// Client's control port
    pub client_control_port: Option<u16>,
    /// Client's timing port
    pub client_timing_port: Option<u16>,
}

/// Handle an incoming RTSP request
#[must_use]
pub fn handle_request(
    request: &RtspRequest,
    session: &ReceiverSession,
    rsa_private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
) -> HandleResult {
    handle_request_for_profile(
        request,
        session,
        rsa_private_key,
        crate::receiver::config::RaopReceiverProfile::Generic,
    )
}

fn handle_request_for_profile(
    request: &RtspRequest,
    session: &ReceiverSession,
    rsa_private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
    profile: crate::receiver::config::RaopReceiverProfile,
) -> HandleResult {
    let cseq = request.headers.cseq().unwrap_or(0);

    match request.method {
        Method::Options => handle_options(cseq),
        Method::Announce => handle_announce(request, cseq, session, rsa_private_key),
        Method::Setup => handle_setup(request, cseq, profile, session.stream_params()),
        Method::Record => handle_record(request, cseq, session),
        Method::Pause => handle_pause(cseq, session),
        Method::Flush => handle_flush(request, cseq, session),
        Method::Teardown => handle_teardown(cseq, session),
        Method::GetParameter => handle_get_parameter(request, cseq, session),
        Method::SetParameter => handle_set_parameter(request, cseq, session),
        Method::Post => handle_post(request, cseq, session),
        _ => handle_unknown(cseq),
    }
}

/// Apply explicitly selected hardware-profile behavior without making the
/// generic receiver emulate an unprofiled device.
#[must_use]
pub fn handle_request_with_profile(
    request: &RtspRequest,
    session: &ReceiverSession,
    rsa_private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
    profile: crate::receiver::config::RaopReceiverProfile,
) -> HandleResult {
    let cseq = request.headers.cseq().unwrap_or(0);
    let draft = profile == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft;
    if draft {
        if let Some(status) = gen1_rejection(request, session) {
            return error_result(status, cseq);
        }
        // Gen 1 accepts a corrected ANNOUNCE before SETUP.
        if request.method == Method::Announce {
            return gen1_announce(request, cseq, rsa_private_key);
        }
    }
    handle_request_for_profile(request, session, rsa_private_key, profile)
}

/// Statuses a real gen 1 `AirPort Express` (`AirTunes/105.1`) returned where the
/// generic receiver is more forgiving. Found with `tools/raop_rtsp_fuzz.py`.
fn gen1_rejection(request: &RtspRequest, session: &ReceiverSession) -> Option<StatusCode> {
    let state = session.state();
    let negotiating = matches!(state, SessionState::Connected | SessionState::Announced);
    let content_type = request.headers.get("Content-Type");
    match request.method {
        // PAUSE is not implemented; senders pause with FLUSH.
        Method::Pause | Method::Play => Some(StatusCode::NOT_IMPLEMENTED),
        Method::Get => Some(StatusCode::BAD_REQUEST),
        Method::Announce | Method::Setup if !negotiating => Some(StatusCode::METHOD_NOT_VALID),
        // SETUP before any ANNOUNCE, with a Transport to act on.
        Method::Setup
            if state == SessionState::Connected && request.headers.get("Transport").is_some() =>
        {
            Some(StatusCode(456))
        }
        Method::Setup => request
            .headers
            .get("Transport")
            .filter(|transport| {
                parse_transport(
                    transport,
                    crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft,
                )
                .is_err()
                    || !transport.contains(';')
            })
            .map(|_| StatusCode(456)),
        Method::Flush
            if matches!(state, SessionState::Streaming | SessionState::Paused)
                && !has_rtptime(request) =>
        {
            Some(StatusCode::BAD_REQUEST)
        }
        Method::GetParameter | Method::SetParameter if negotiating => {
            Some(StatusCode::METHOD_NOT_VALID)
        }
        Method::GetParameter | Method::SetParameter => match content_type {
            None => Some(StatusCode::BAD_REQUEST),
            Some(kind)
                if request.method == Method::SetParameter
                    && !(kind == "text/parameters"
                        || kind == "application/x-dmap-tagged"
                        || kind.starts_with("image/")) =>
            {
                Some(StatusCode(456))
            }
            Some(_)
                if request.method == Method::GetParameter
                    && String::from_utf8_lossy(&request.body).trim() != "volume" =>
            {
                Some(StatusCode(451))
            }
            Some(_) => None,
        },
        _ => None,
    }
}

fn has_rtptime(request: &RtspRequest) -> bool {
    request.headers.get("RTP-Info").is_some_and(|info| {
        info.split(';')
            .filter_map(|part| part.trim().strip_prefix("rtptime="))
            .any(|value| value.parse::<u32>().is_ok())
    })
}

/// Gen 1 answers every unusable ANNOUNCE with 406.
fn gen1_announce(
    request: &RtspRequest,
    cseq: u32,
    rsa_private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
) -> HandleResult {
    use crate::receiver::session::AudioCodec;

    let params = (request.headers.get("Content-Type") == Some("application/sdp"))
        .then(|| announce_handler::process_announce(request, rsa_private_key).ok())
        .flatten()
        .filter(|params| {
            matches!(params.codec, AudioCodec::Alac | AudioCodec::Pcm)
                && params.sample_rate == 44_100
                && params.channels == 2
        });
    let Some(params) = params else {
        return error_result(StatusCode::NOT_ACCEPTABLE, cseq);
    };
    HandleResult {
        response: ResponseBuilder::ok().cseq(cseq).build(),
        new_state: Some(SessionState::Announced),
        allocated_ports: None,
        raop_tcp: None,
        stream_params: Some(params),
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle OPTIONS request
fn handle_options(cseq: u32) -> HandleResult {
    let methods = [
        "ANNOUNCE",
        "SETUP",
        "RECORD",
        "PAUSE",
        "FLUSH",
        "TEARDOWN",
        "OPTIONS",
        "GET_PARAMETER",
        "SET_PARAMETER",
        "POST",
    ]
    .join(", ");

    let response = ResponseBuilder::ok()
        .cseq(cseq)
        .header("Public", &methods)
        .build();

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle ANNOUNCE request (SDP body with stream parameters)
fn handle_announce(
    request: &RtspRequest,
    cseq: u32,
    session: &ReceiverSession,
    rsa_private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
) -> HandleResult {
    // Verify state
    if session.state() != SessionState::Connected {
        return error_result(StatusCode::METHOD_NOT_VALID, cseq);
    }

    match announce_handler::process_announce(request, rsa_private_key) {
        Ok(params) => {
            let response = ResponseBuilder::ok().cseq(cseq).build();
            HandleResult {
                response,
                new_state: Some(SessionState::Announced),
                allocated_ports: None,
                raop_tcp: None,
                stream_params: Some(params),
                start_streaming: false,
                stop_streaming: false,
                parameter_updates: Vec::new(),
            }
        }
        Err(e) => {
            tracing::warn!(client = %session.client_addr(), "Failed to process ANNOUNCE request: {}", e);
            error_result(StatusCode::BAD_REQUEST, cseq)
        }
    }
}

/// Handle SETUP request
fn handle_setup(
    request: &RtspRequest,
    cseq: u32,
    profile: crate::receiver::config::RaopReceiverProfile,
    stream_params: Option<&crate::receiver::session::StreamParameters>,
) -> HandleResult {
    // Parse Transport header
    let Some(transport_str) = request.headers.get("Transport") else {
        return error_result(StatusCode::BAD_REQUEST, cseq);
    };

    let Ok(client_transport) = parse_transport(transport_str, profile) else {
        return error_result(StatusCode::BAD_REQUEST, cseq);
    };

    if client_transport.lower_transport == crate::protocol::rtsp::transport::LowerTransport::Tcp
        && (profile != crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft
            || !crate::receiver::raop_tcp::is_explicit_transport(transport_str))
    {
        return error_result(StatusCode(461), cseq);
    }
    if crate::receiver::raop_tcp::is_explicit_transport(transport_str)
        && profile == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft
        && !stream_params.is_some_and(parameters_supported_by_tcp)
    {
        // The bounded draft is 16-bit stereo ALAC, encrypted or not, not a
        // blanket TCP variant for PCM or AirPlay 2 negotiation.
        return error_result(StatusCode::BAD_REQUEST, cseq);
    }

    // Ports will be allocated by the session manager
    // Here we return placeholder that will be filled in by caller
    let ports = AllocatedPorts {
        audio_port: 0, // Placeholder
        control_port: 0,
        timing_port: 0,
        client_control_port: client_transport.control_port,
        client_timing_port: client_transport.timing_port,
    };

    // Generate session ID
    let session_id = generate_session_id();

    // Build response Transport header
    let response_transport = client_transport.to_response_header(
        ports.audio_port,
        ports.control_port,
        ports.timing_port,
    );

    let response = ResponseBuilder::ok()
        .cseq(cseq)
        .session(&session_id)
        .header("Transport", &response_transport)
        .build();

    HandleResult {
        response,
        new_state: Some(SessionState::Setup),
        allocated_ports: Some(ports),
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// A gen 1 accepts a port above 65535, where the generic parser does not.
fn parse_transport(
    value: &str,
    profile: crate::receiver::config::RaopReceiverProfile,
) -> Result<TransportHeader, crate::protocol::rtsp::transport::TransportParseError> {
    TransportHeader::parse(value).or_else(|error| {
        if profile != crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft {
            return Err(error);
        }
        let usable: Vec<&str> = value
            .split(';')
            .filter(|field| {
                field
                    .trim()
                    .split_once('=')
                    .filter(|(name, _)| matches!(*name, "control_port" | "timing_port"))
                    .is_none_or(|(_, port)| {
                        port.parse::<u16>().is_ok() || !port.bytes().all(|b| b.is_ascii_digit())
                    })
            })
            .collect();
        TransportHeader::parse(&usable.join(";"))
    })
}

fn parameters_supported_by_tcp(parameters: &crate::receiver::session::StreamParameters) -> bool {
    parameters.codec == crate::receiver::session::AudioCodec::Alac
        && parameters.sample_rate == 44_100
        && parameters.bits_per_sample == 16
        && parameters.channels == 2
        && parameters.frames_per_packet == 352
        && parameters.aes_key.is_some() == parameters.aes_iv.is_some()
}

/// Handle RECORD request (start streaming)
fn handle_record(request: &RtspRequest, cseq: u32, session: &ReceiverSession) -> HandleResult {
    if !matches!(session.state(), SessionState::Setup | SessionState::Paused) {
        return error_result(StatusCode::METHOD_NOT_VALID, cseq);
    }

    // Parse RTP-Info header for initial sequence/timestamp
    // Format: seq=<seq>;rtptime=<timestamp>
    let _rtp_info = request.headers.get("RTP-Info");

    // Report our audio latency (in samples at 44.1kHz)
    // 2 seconds = 88200 samples
    let latency_samples: u32 = 88200;

    let response = ResponseBuilder::ok()
        .cseq(cseq)
        .audio_latency(latency_samples)
        .build();

    HandleResult {
        response,
        new_state: Some(SessionState::Streaming),
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: true,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle PAUSE request
fn handle_pause(cseq: u32, session: &ReceiverSession) -> HandleResult {
    if session.state() != SessionState::Streaming {
        return error_result(StatusCode::METHOD_NOT_VALID, cseq);
    }

    let response = ResponseBuilder::ok().cseq(cseq).build();

    HandleResult {
        response,
        new_state: Some(SessionState::Paused),
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false, // Keep session alive, just pause output
        parameter_updates: Vec::new(),
    }
}

/// Handle FLUSH request (clear buffer)
fn handle_flush(_request: &RtspRequest, cseq: u32, session: &ReceiverSession) -> HandleResult {
    if !matches!(
        session.state(),
        SessionState::Streaming | SessionState::Paused
    ) {
        return error_result(StatusCode::METHOD_NOT_VALID, cseq);
    }

    let response = ResponseBuilder::ok().cseq(cseq).build();

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle TEARDOWN request
fn handle_teardown(cseq: u32, _session: &ReceiverSession) -> HandleResult {
    let response = ResponseBuilder::ok().cseq(cseq).build();

    HandleResult {
        response,
        new_state: Some(SessionState::Teardown),
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: true,
        parameter_updates: Vec::new(),
    }
}

/// Handle `GET_PARAMETER` (keep-alive, status queries)
fn handle_get_parameter(
    request: &RtspRequest,
    cseq: u32,
    session: &ReceiverSession,
) -> HandleResult {
    // Body may contain parameter names to query
    // Empty body = keep-alive ping

    let body_str = String::from_utf8_lossy(&request.body);

    let response_body = if body_str.contains("volume") {
        format!("volume: {:.6}\r\n", session.volume())
    } else {
        String::new()
    };

    let response = if response_body.is_empty() {
        ResponseBuilder::ok().cseq(cseq).build()
    } else {
        ResponseBuilder::ok()
            .cseq(cseq)
            .text_body(&response_body)
            .build()
    };

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle `SET_PARAMETER` (volume, metadata, etc.)
fn handle_set_parameter(
    request: &RtspRequest,
    cseq: u32,
    _session: &ReceiverSession,
) -> HandleResult {
    // Process parameter updates
    let parameter_updates = set_parameter_handler::process_set_parameter(request);

    let response = ResponseBuilder::ok().cseq(cseq).build();

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates,
    }
}

/// Handle POST (pairing, auth)
fn handle_post(_request: &RtspRequest, cseq: u32, _session: &ReceiverSession) -> HandleResult {
    // POST is used for pairing endpoints like /pair-setup, /pair-verify
    // For now, return not implemented

    let response = ResponseBuilder::error(StatusCode::NOT_IMPLEMENTED)
        .cseq(cseq)
        .build();

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Handle unknown method
fn handle_unknown(cseq: u32) -> HandleResult {
    error_result(StatusCode::METHOD_NOT_ALLOWED, cseq)
}

/// Generate an error result
fn error_result(status: StatusCode, cseq: u32) -> HandleResult {
    let response = ResponseBuilder::error(status).cseq(cseq).build();

    HandleResult {
        response,
        new_state: None,
        allocated_ports: None,
        raop_tcp: None,
        stream_params: None,
        start_streaming: false,
        stop_streaming: false,
        parameter_updates: Vec::new(),
    }
}

/// Generate a random session ID
fn generate_session_id() -> String {
    use rand::RngExt;
    // Decimal, as real devices send: some senders parse it as an integer.
    let id: u32 = rand::rng().random();
    id.to_string()
}

#[cfg(test)]
mod session_id_tests {
    #[test]
    fn is_a_decimal_integer() {
        let id = super::generate_session_id();
        assert!(id.parse::<u32>().is_ok(), "{id}");
    }
}
