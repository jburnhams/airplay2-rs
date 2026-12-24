//! RAOP RTSP session management

use super::auth::RaopAuthenticator;
use super::key_exchange::RaopSessionKeys;
use crate::protocol::daap::{Artwork, DmapProgress, TrackMetadata};
use crate::protocol::rtsp::headers::{names, raop};
use crate::protocol::rtsp::{Method, RtspRequest, RtspRequestBuilder, RtspResponse};

/// RAOP session states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaopSessionState {
    /// Initial state
    Init,
    /// OPTIONS sent, checking authentication
    OptionsExchange,
    /// ANNOUNCE sent with stream params
    Announcing,
    /// SETUP sent, configuring transport
    SettingUp,
    /// RECORD sent, streaming
    Recording,
    /// Paused (FLUSH sent)
    Paused,
    /// Session terminated
    Terminated,
}

/// Transport configuration from SETUP
#[derive(Debug, Clone)]
pub struct RaopTransport {
    /// Server audio data port
    pub server_port: u16,
    /// Server control port
    pub control_port: u16,
    /// Server timing port
    pub timing_port: u16,
    /// Client control port
    pub client_control_port: u16,
    /// Client timing port
    pub client_timing_port: u16,
}

/// RAOP RTSP session manager
/// Negotiated destination for the separate PulseAudio-shaped audio socket.
///
/// UDP control/timing ports and the offered interleaved range remain explicit;
/// they are not folded into the new TCP audio connection. This is intentionally
/// separate from [`RaopTransport`], so choosing TCP cannot activate UDP media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaopTcpTransport {
    /// Server port for a new outgoing TCP audio connection.
    pub server_port: u16,
    /// Optional server UDP control port, retained for the control service.
    pub control_port: Option<u16>,
    /// Optional server UDP timing port, retained for the clock service.
    pub timing_port: Option<u16>,
    /// Negotiated range, or the Pulse-style offer `(0, 1)` if omitted.
    pub interleaved: (u8, u8),
}

fn negotiated_port(transport: &str, name: &str) -> Result<Option<u16>, String> {
    let mut result = None;
    for parameter in transport.split(';').skip(1) {
        let Some((key, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        let port = value
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("invalid or zero {name} in TCP Transport"))?;
        if result.is_some_and(|previous| previous != port) {
            return Err(format!("conflicting {name} in TCP Transport"));
        }
        result = Some(port);
    }
    Ok(result)
}

impl RaopTcpTransport {
    /// Validate a SETUP reply without silently falling back to UDP or another channel.
    /// Parameter names are matched independently of their case. The mode token
    /// may be quoted, as emitted by `node_airtunes2`, but only `record` is accepted.
    pub(crate) fn parse_response(transport: &str) -> Result<Self, String> {
        use crate::protocol::rtsp::transport::{CastMode, LowerTransport, TransportHeader};

        let parsed = TransportHeader::parse(transport).map_err(|error| error.to_string())?;
        if parsed.lower_transport != LowerTransport::Tcp {
            return Err("TCP SETUP was not acknowledged as RTP/AVP/TCP".to_string());
        }
        if parsed.cast != CastMode::Unicast {
            return Err("TCP RAOP requires unicast".to_string());
        }
        if let Some(mode) = parsed.mode {
            if !mode.trim_matches('"').eq_ignore_ascii_case("record") {
                return Err("TCP RAOP requires mode=record".to_string());
            }
        }
        let interleaved = parsed.interleaved.unwrap_or((0, 1));
        if interleaved != (0, 1) {
            return Err(format!(
                "TCP RAOP requested interleaved=0-1; receiver selected {}-{}",
                interleaved.0, interleaved.1
            ));
        }
        let server_port = negotiated_port(transport, "server_port")?
            .ok_or_else(|| "missing server_port in TCP Transport".to_string())?;
        Ok(Self {
            server_port,
            control_port: negotiated_port(transport, "control_port")?,
            timing_port: negotiated_port(transport, "timing_port")?,
            interleaved,
        })
    }
}

/// RAOP RTSP session manager
#[allow(clippy::struct_excessive_bools, reason = "independent options")]
pub struct RaopRtspSession {
    /// Current state
    state: RaopSessionState,
    /// `CSeq` counter
    cseq: u32,
    /// Server session ID
    pub(crate) session_id: Option<String>,
    /// Client instance ID (64-bit hex)
    pub(crate) client_instance: String,
    /// Shared 32-bit media/RTSP stream identifier
    stream_id: u32,
    /// Sender address used in legacy `AirPlay` 1 request URIs
    client_addr: Option<String>,
    /// DACP ID for remote control
    dacp_id: String,
    /// Active remote token
    active_remote: String,
    /// Server address
    server_addr: String,
    /// Server port
    server_port: u16,
    /// Session encryption key wrapping key; defaults to the device-compatible Apple key.
    rsa_public_key: Option<crate::protocol::crypto::AppleRsaPublicKey>,
    /// Use unencrypted 44.1 kHz PCM rather than RSA-encrypted ALAC.
    unencrypted_pcm: bool,
    /// Require this receiver MAC identity when verifying Apple-Response.
    /// An absent value preserves the legacy behavior for callers that do not
    /// have a validated peer identity.
    expected_server_mac: Option<[u8; 6]>,
    /// Leave `Apple-Challenge` out of `OPTIONS`
    skip_challenge: bool,
    /// Authentication state
    authenticator: RaopAuthenticator,
    /// Session encryption keys
    session_keys: Option<RaopSessionKeys>,
    /// Transport configuration
    transport: Option<RaopTransport>,
    /// Separate-audio-socket TCP transport, if explicitly negotiated.
    tcp_transport: Option<RaopTcpTransport>,
    /// Whether the next SETUP response must acknowledge the TCP offer.
    tcp_setup_pending: bool,
    /// `CSeq` attached to the most recently emitted request.
    expected_response_cseq: Option<u32>,
    /// Strict response matching is opt-in to retain generic legacy callers.
    strict_response_cseq: bool,
    /// Audio latency (samples)
    audio_latency: u32,
}

impl RaopRtspSession {
    /// Create a new RAOP session
    #[must_use]
    pub fn new(server_addr: &str, server_port: u16) -> Self {
        use rand::RngExt;

        let mut rng = rand::rng();

        Self {
            state: RaopSessionState::Init,
            cseq: 0,
            session_id: None,
            client_instance: format!("{:016X}", rng.random::<u64>()),
            stream_id: rng.random(),
            client_addr: None,
            dacp_id: format!("{:016X}", rng.random::<u64>()),
            active_remote: rng.random::<u32>().to_string(),
            server_addr: server_addr.to_string(),
            server_port,
            rsa_public_key: None,
            expected_server_mac: None,
            unencrypted_pcm: false,
            skip_challenge: false,
            authenticator: RaopAuthenticator::new(),
            session_keys: None,
            transport: None,
            tcp_transport: None,
            tcp_setup_pending: false,
            expected_response_cseq: None,
            strict_response_cseq: false,
            audio_latency: 11025, // Default ~250ms at 44.1kHz
        }
    }

    /// Set the RSA public key of a development surrogate.
    ///
    /// Physical RAOP receivers keep the default Apple-compatible public key unless
    /// the surrogate's own key is explicitly supplied.
    #[must_use]
    pub fn with_rsa_public_key(mut self, key: rsa::RsaPublicKey) -> Self {
        self.authenticator = self
            .authenticator
            .with_expected_peer_key(key.clone().into());
        self.rsa_public_key = Some(key.into());
        self
    }

    /// Do not ask the receiver to prove it is an Apple device unless the
    /// answer will be checked. A gen 1 `AirPort` Express takes 0.45 s over it.
    #[must_use]
    pub fn without_unchecked_challenge(mut self) -> Self {
        self.skip_challenge = true;
        self
    }

    /// Require cryptographic verification of Apple-Response using the
    /// receiver's advertised MAC identity. The configured transport address
    /// must be the same numeric IP address used in that identity.
    #[must_use]
    pub fn with_expected_server_mac(mut self, mac: [u8; 6]) -> Self {
        self.expected_server_mac = Some(mac);
        self
    }

    /// Require verification from the identity of an explicitly selected
    /// discovered peer. Returns an error if discovery didn't supply a usable
    /// RAOP MAC identity, rather than accepting any unsigned alternative.
    ///
    /// # Errors
    ///
    /// Returns an error if discovery did not supply a usable MAC identity.
    pub fn with_discovered_peer(
        self,
        device: &crate::types::AirPlayDevice,
    ) -> Result<Self, String> {
        let mac = device.raop_peer_mac().ok_or_else(|| {
            "RAOP peer verification requires an advertised MAC identity".to_string()
        })?;
        Ok(self.with_expected_server_mac(mac))
    }

    /// Create a session for unencrypted 44.1 kHz stereo PCM.
    #[must_use]
    pub fn new_unencrypted_pcm(server_addr: &str, server_port: u16) -> Self {
        let mut session = Self::new(server_addr, server_port);
        session.unencrypted_pcm = true;
        session
    }

    /// Whether this session uses unencrypted PCM rather than RSA-encrypted ALAC.
    #[must_use]
    pub fn is_unencrypted_pcm(&self) -> bool {
        self.unencrypted_pcm
    }

    /// Get the shared media/RTSP stream identifier used as the RTP SSRC.
    #[must_use]
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Get current state
    #[must_use]
    pub fn state(&self) -> RaopSessionState {
        self.state
    }

    /// Enable validation of response `CSeq` against the latest emitted request.
    ///
    /// The existing default remains compatibility-only for older callers. A TCP
    /// route must enable this and must require every RECORD response; no status
    /// may be fabricated by this helper. Requests are processed sequentially.
    #[must_use]
    pub fn with_strict_response_cseq(mut self, strict: bool) -> Self {
        self.strict_response_cseq = strict;
        self
    }

    /// Negotiated TCP audio/control/timing destinations, if TCP was selected.
    #[must_use]
    pub fn tcp_transport(&self) -> Option<&RaopTcpTransport> {
        self.tcp_transport.as_ref()
    }

    /// Get transport configuration
    #[must_use]
    pub fn transport(&self) -> Option<&RaopTransport> {
        self.transport.as_ref()
    }

    /// Get session keys
    #[must_use]
    pub fn session_keys(&self) -> Option<&RaopSessionKeys> {
        self.session_keys.as_ref()
    }

    /// Get the opaque client identifier used by legacy headers.
    #[must_use]
    pub fn client_instance(&self) -> &str {
        &self.client_instance
    }

    /// Get session ID
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Get next `CSeq`
    fn next_cseq(&mut self) -> u32 {
        self.cseq += 1;
        self.expected_response_cseq = Some(self.cseq);
        self.cseq
    }

    /// Get base URI
    fn uri(&self, path: &str) -> String {
        if path.is_empty() {
            self.client_addr.as_ref().map_or_else(
                || {
                    format!(
                        "rtsp://{}:{}/{}",
                        self.server_addr, self.server_port, self.stream_id
                    )
                },
                |client_addr| format!("rtsp://{client_addr}/{}", self.stream_id),
            )
        } else {
            format!("rtsp://{}:{}/{}", self.server_addr, self.server_port, path)
        }
    }

    /// Add common headers to request
    fn add_common_headers(&self, builder: RtspRequestBuilder, cseq: u32) -> RtspRequestBuilder {
        let mut b = builder
            .cseq(cseq)
            .header(names::USER_AGENT, "iTunes/12.0 (Macintosh)")
            .header(raop::CLIENT_INSTANCE, &self.client_instance)
            .header(raop::DACP_ID, &self.dacp_id)
            .header(raop::ACTIVE_REMOTE, &self.active_remote);

        if let Some(ref session) = self.session_id {
            b = b.session(session);
        }

        b
    }

    /// Create OPTIONS request
    pub fn options_request(&mut self) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Options, "*");

        let builder = self.add_common_headers(builder, cseq);
        if self.skip_challenge && self.expected_server_mac.is_none() {
            return builder.build();
        }
        // The emitted request carries this authenticator's current challenge;
        // subsequent verification must apply to that same exchange.
        self.authenticator.mark_sent();
        builder
            .header(raop::APPLE_CHALLENGE, self.authenticator.challenge_header())
            .build()
    }

    /// Create ANNOUNCE request with SDP
    pub fn announce_request(&mut self, sdp: &str) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Announce, self.uri(""));

        self.add_common_headers(builder, cseq)
            .header(names::CONTENT_TYPE, "application/sdp")
            .body(sdp.as_bytes().to_vec())
            .build()
    }

    /// Create SETUP request, preserving the existing UDP media default.
    pub fn setup_request(&mut self, control_port: u16, timing_port: u16) -> RtspRequest {
        self.tcp_setup_pending = false;
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Setup, self.uri(""));

        let transport = format!(
            "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={control_port};\
             timing_port={timing_port}"
        );

        self.add_common_headers(builder, cseq)
            .header(names::TRANSPORT, &transport)
            .build()
    }

    /// Create `PulseAudio`'s legacy TCP-media SETUP offer.
    ///
    /// SDP remains in the RTP/AVP namespace. Only SETUP selects RTP/AVP/TCP;
    /// the successful response opens a new outgoing connection to `server_port`.
    /// The control and timing ports are not part of the TCP offer: `PulseAudio`'s
    /// legacy form carries no `control_port`/`timing_port` keys, so they are
    /// accepted for call-site symmetry with UDP SETUP and deliberately not sent.
    pub fn setup_tcp_request(&mut self, _control_port: u16, _timing_port: u16) -> RtspRequest {
        self.tcp_setup_pending = true;
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Setup, self.uri(""));
        let transport = "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".to_string();

        self.add_common_headers(builder, cseq)
            .header(names::TRANSPORT, &transport)
            .build()
    }

    /// Create RECORD request
    pub fn record_request(&mut self, seq: u16, rtptime: u32) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Record, self.uri(""));

        self.add_common_headers(builder, cseq)
            .header(raop::RANGE, "npt=0-")
            .header("RTP-Info", format!("seq={seq};rtptime={rtptime}"))
            .build()
    }

    /// Create PAUSE request
    pub fn pause_request(&mut self) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Pause, self.uri(""));

        self.add_common_headers(builder, cseq).build()
    }

    /// Create `SET_PARAMETER` request for volume
    pub fn set_volume_request(&mut self, volume_db: f32) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::SetParameter, self.uri(""));

        let body = format!("volume: {volume_db:.6}\r\n");

        self.add_common_headers(builder, cseq)
            .header(names::CONTENT_TYPE, "text/parameters")
            .body(body.into_bytes())
            .build()
    }

    /// Send track metadata
    pub fn set_metadata_request(&mut self, metadata: &TrackMetadata, rtptime: u32) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::SetParameter, self.uri(""));

        let body = metadata.encode_dmap();

        self.add_common_headers(builder, cseq)
            .header(names::CONTENT_TYPE, "application/x-dmap-tagged")
            .header("RTP-Info", format!("rtptime={rtptime}"))
            .body(body)
            .build()
    }

    /// Send artwork
    pub fn set_artwork_request(&mut self, artwork: &Artwork, rtptime: u32) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::SetParameter, self.uri(""));

        self.add_common_headers(builder, cseq)
            .header(names::CONTENT_TYPE, artwork.mime_type())
            .header("RTP-Info", format!("rtptime={rtptime}"))
            .body(artwork.data.clone())
            .build()
    }

    /// Create `SET_PARAMETER` request for progress
    pub fn set_progress_request(&mut self, progress: &DmapProgress) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::SetParameter, self.uri(""));

        self.add_common_headers(builder, cseq)
            .header(names::CONTENT_TYPE, "text/parameters")
            .body(progress.encode().into_bytes())
            .build()
    }

    /// Create FLUSH request
    pub fn flush_request(&mut self, seq: u16, rtptime: u32) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Flush, self.uri(""));

        self.add_common_headers(builder, cseq)
            .header("RTP-Info", format!("seq={seq};rtptime={rtptime}"))
            .build()
    }

    /// Create TEARDOWN request
    pub fn teardown_request(&mut self) -> RtspRequest {
        let cseq = self.next_cseq();
        let builder = RtspRequest::builder(Method::Teardown, self.uri(""));

        self.add_common_headers(builder, cseq).build()
    }

    /// Process response and update state
    ///
    /// # Errors
    ///
    /// Returns `String` (error message) if response indicates failure or is invalid.
    pub fn process_response(
        &mut self,
        method: Method,
        response: &RtspResponse,
    ) -> Result<(), String> {
        self.validate_response_cseq(method, response)?;
        if !response.is_success() {
            return Err(format!(
                "{} failed: {} {}",
                method.as_str(),
                response.status.as_u16(),
                response.reason
            ));
        }

        // Extract session ID
        if let Some(session) = response.session() {
            let session_id = session.split(';').next().unwrap_or(session);
            self.session_id = Some(session_id.to_string());
        }

        match method {
            Method::Options => {
                // `verify` records Authenticated/Failed; `options_request` already
                // marked the challenge as sent, so it must not be reset here.
                self.apply_expected_apple_response(response)?;
                self.state = RaopSessionState::OptionsExchange;
            }
            Method::Announce => {
                self.state = RaopSessionState::Announcing;
            }
            Method::Setup => {
                if self.tcp_setup_pending {
                    let transport = response
                        .headers
                        .get(names::TRANSPORT)
                        .ok_or_else(|| "missing Transport in TCP SETUP response".to_string())?;
                    self.tcp_transport = Some(RaopTcpTransport::parse_response(transport)?);
                    self.tcp_setup_pending = false;
                } else if let Some(transport) = response.headers.get(names::TRANSPORT) {
                    // Preserve the legacy parser and its defaults for existing UDP callers.
                    self.transport = Some(Self::parse_transport(transport)?);
                }
                // Extract audio latency
                if let Some(latency) = response.headers.get(raop::AUDIO_LATENCY) {
                    self.audio_latency = latency.parse().unwrap_or(11025);
                }
                self.state = RaopSessionState::SettingUp;
            }
            Method::Record => {
                self.state = RaopSessionState::Recording;
            }
            Method::Flush | Method::Pause => {
                self.state = RaopSessionState::Paused;
            }
            Method::Teardown => {
                self.state = RaopSessionState::Terminated;
            }
            _ => {}
        }

        Ok(())
    }

    fn validate_response_cseq(
        &self,
        method: Method,
        response: &RtspResponse,
    ) -> Result<(), String> {
        if !self.strict_response_cseq {
            return Ok(());
        }
        let expected = self.expected_response_cseq.ok_or_else(|| {
            format!(
                "{} response has no corresponding emitted request",
                method.as_str()
            )
        })?;
        let actual = response.headers.get(names::CSEQ).ok_or_else(|| {
            format!(
                "{} response lacks required CSeq; expected {expected}",
                method.as_str()
            )
        })?;
        if actual.trim() != expected.to_string() {
            return Err(format!(
                "{} response CSeq mismatch: expected {expected}, got {}",
                method.as_str(),
                actual.trim()
            ));
        }
        Ok(())
    }

    fn apply_expected_apple_response(
        &mut self,
        response: &crate::protocol::rtsp::RtspResponse,
    ) -> Result<(), String> {
        let Some(expected_mac) = self.expected_server_mac else {
            // Preserve legacy behavior when no validated peer identity is supplied.
            return Ok(());
        };
        let server_ip = self.server_addr.parse().map_err(|_| {
            "RAOP signature verification needs a numeric server IP address".to_string()
        })?;
        let expected = response
            .headers
            .get(raop::APPLE_RESPONSE)
            .ok_or_else(|| "RAOP peer did not supply the required Apple-Response".to_string())?;
        self.authenticator
            .verify(expected, &server_ip, &expected_mac)
            .map_err(|error| format!("Apple-Response verification failed: {error}"))
    }

    pub(crate) fn parse_transport(transport: &str) -> Result<RaopTransport, String> {
        // Parse transport header like:
        // RTP/AVP/UDP;unicast;mode=record;server_port=6000;control_port=6001;timing_port=6002

        let mut server_port = 0u16;
        let mut control_port = 0u16;
        let mut timing_port = 0u16;

        for part in transport.split(';') {
            let part = part.trim();
            if let Some((key, value)) = part.split_once('=') {
                match key {
                    "server_port" => server_port = value.parse().unwrap_or(0),
                    "control_port" => control_port = value.parse().unwrap_or(0),
                    "timing_port" => timing_port = value.parse().unwrap_or(0),
                    _ => {}
                }
            }
        }

        if server_port == 0 {
            return Err("missing server_port in transport".to_string());
        }

        Ok(RaopTransport {
            server_port,
            control_port,
            timing_port,
            client_control_port: 0, // Set by caller
            client_timing_port: 0,
        })
    }

    /// Generate session keys and prepare the legacy zero-argument ANNOUNCE.
    ///
    /// This keeps the original client-instance and placeholder-address API.
    /// Use [`Self::prepare_announce_for_client`] when the actual sender address
    /// is available, as during gen 1 network validation.
    ///
    /// # Errors
    ///
    /// Returns `String` error if key generation fails.
    pub fn prepare_announce(&mut self) -> Result<String, String> {
        if self.unencrypted_pcm {
            self.session_keys = None;
            return Ok(
                crate::protocol::sdp::create_raop_announce_sdp_unencrypted_pcm(
                    &self.client_instance,
                    "0.0.0.0",
                    &self.server_addr,
                ),
            );
        }
        let keys = self.create_session_keys()?;
        let sdp = crate::protocol::sdp::create_raop_announce_sdp(
            &self.client_instance,
            "0.0.0.0",
            &self.server_addr,
            &keys.rsaaeskey(),
            &keys.aesiv(),
        );

        self.session_keys = Some(keys);
        Ok(sdp)
    }

    /// Prepare an ANNOUNCE using the actual sender and shared media-stream ID.
    ///
    /// # Errors
    ///
    /// Returns `String` error if key generation fails.
    pub fn prepare_announce_for_client(&mut self, client_ip: &str) -> Result<String, String> {
        self.client_addr = Some(client_ip.to_string());
        let stream_id = self.stream_id.to_string();
        if self.unencrypted_pcm {
            self.session_keys = None;
            return Ok(
                crate::protocol::sdp::create_raop_announce_sdp_unencrypted_pcm(
                    &stream_id,
                    client_ip,
                    &self.server_addr,
                ),
            );
        }

        let keys = self.create_session_keys()?;

        let sdp = crate::protocol::sdp::create_raop_announce_sdp(
            &stream_id,
            client_ip,
            &self.server_addr,
            &keys.rsaaeskey(),
            &keys.aesiv(),
        );

        self.session_keys = Some(keys);
        Ok(sdp)
    }

    fn create_session_keys(&self) -> Result<RaopSessionKeys, String> {
        if let Some(public_key) = &self.rsa_public_key {
            RaopSessionKeys::generate_for_public_key(public_key)
        } else {
            RaopSessionKeys::generate()
        }
        .map_err(|e| e.to_string())
    }
}
