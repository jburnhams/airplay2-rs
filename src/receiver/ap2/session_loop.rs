//! Live async TCP session loop for [`crate::receiver::ap2::AirPlay2Receiver`].
//!
//! Handles plaintext and HAP-encrypted RTSP/HTTP traffic over a single TCP
//! connection, enforcing the active [`DeviceProfile`] wire identity and quirks,
//! binding real `eventPort`/`timingPort`/`dataPort`/`controlPort` sockets during
//! two-phase `SETUP`, and decrypting incoming `type=96` (UDP) and `type=103`
//! (buffered TCP) ChaCha20-Poly1305 audio streams.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;

#[allow(deprecated, reason = "Matches HapSecureSession aead usage")]
use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit, Nonce, Tag};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::broadcast;

use super::config::Ap2Config;
use super::decoder::Ap2AudioDecoder;
use super::pairing_server::{PairingServer, PairingServerState};
use super::profile::ProfileSpec;
use super::receiver::ReceiverEvent;
use crate::net::secure::HapSecureSession;
use crate::net::{AsyncReadExt, AsyncWriteExt};
use crate::protocol::crypto::Ed25519KeyPair;
use crate::protocol::plist::{PlistValue, decode as plist_decode, encode as plist_encode};
use crate::protocol::rtp::NtpTimestamp;
use crate::protocol::rtsp::StatusCode;

/// Maximum allowed RTSP/HTTP header block size (16 KiB) to prevent unbounded buffering.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum allowed RTSP/HTTP body size (2 MiB).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum encrypted raw buffer size before closing a misbehaving connection.
const MAX_RAW_BUFFER_BYTES: usize = MAX_BODY_BYTES + 64 * 1024;

/// Parsed raw HTTP/RTSP request from the wire.
#[derive(Debug)]
struct WireRequest {
    method: String,
    uri: String,
    version: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl WireRequest {
    fn cseq(&self) -> u32 {
        self.headers
            .get("cseq")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    }

    fn path(&self) -> &str {
        if let Some(idx) = self.uri.find("://") {
            let after = &self.uri[idx + 3..];
            after.find('/').map_or("/", |p| &after[p..])
        } else {
            self.uri.as_str()
        }
    }
}

/// Active audio stream metadata captured during `SETUP Step 2`.
#[derive(Debug, Clone)]
struct ActiveStreamMeta {
    stream_type: u64,
    compression_type: u64,
    sample_rate: u32,
    bit_depth: u8,
    spf: u32,
    shk: Option<[u8; 32]>,
    aac_asc: Option<Vec<u8>>,
}

/// Per-connection session state.
#[allow(
    clippy::struct_excessive_bools,
    reason = "Independent per-connection session flags"
)]
struct ConnectionSession {
    config: Ap2Config,
    spec: ProfileSpec,
    public_key: [u8; 32],
    pairing_identity: String,
    pairing: PairingServer,
    hap: Option<HapSecureSession>,
    authenticated: bool,
    session_setup: bool,
    recording: bool,
    timing_is_ptp: bool,
    volume_db: f32,
    event_tx: broadcast::Sender<ReceiverEvent>,
    disconnected_emitted: bool,
    session_tasks: Vec<tokio::task::JoinHandle<()>>,
    stream_tasks: Vec<tokio::task::JoinHandle<()>>,
    active_stream: Option<ActiveStreamMeta>,
    announced_aac_asc: Option<Vec<u8>>,
}

impl Drop for ConnectionSession {
    fn drop(&mut self) {
        for task in self.stream_tasks.drain(..) {
            task.abort();
        }
        for task in self.session_tasks.drain(..) {
            task.abort();
        }
        if !self.disconnected_emitted {
            self.disconnected_emitted = true;
            let _ = self.event_tx.send(ReceiverEvent::Disconnected);
        }
    }
}

impl ConnectionSession {
    fn new(
        config: Ap2Config,
        identity: Ed25519KeyPair,
        pairing_identity: String,
        event_tx: broadcast::Sender<ReceiverEvent>,
    ) -> Self {
        let public_key = *identity.public_key().as_bytes();
        let spec = config.profile.spec();
        let initial_volume_db = f32::from(spec.initial_volume_db);
        let mut pairing = PairingServer::new(identity);
        let pin = config.password.as_deref().unwrap_or("3939");
        pairing.set_password(pin);

        Self {
            config,
            spec,
            public_key,
            pairing_identity,
            pairing,
            hap: None,
            authenticated: false,
            session_setup: false,
            recording: false,
            timing_is_ptp: false,
            volume_db: initial_volume_db,
            event_tx,
            disconnected_emitted: false,
            session_tasks: Vec::new(),
            stream_tasks: Vec::new(),
            active_stream: None,
            announced_aac_asc: None,
        }
    }

    fn build_response(
        &self,
        version: &str,
        status: StatusCode,
        cseq: u32,
        extra_headers: &[(&str, String)],
        body: Option<(&str, &[u8])>,
    ) -> Vec<u8> {
        let proto = if version.starts_with("HTTP/") {
            "HTTP/1.1"
        } else {
            "RTSP/1.0"
        };
        let reason = status_reason(status);
        let mut out = format!("{proto} {} {reason}\r\n", status.0).into_bytes();
        for (k, v) in extra_headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if let Some((ct, bytes)) = body {
            out.extend_from_slice(format!("Content-Length: {}\r\n", bytes.len()).as_bytes());
            if !ct.is_empty() {
                out.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
            }
        } else if version.starts_with("HTTP/")
            && !extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        {
            out.extend_from_slice(b"Content-Length: 0\r\n");
        }
        out.extend_from_slice(format!("Server: {}\r\n", self.spec.server_header).as_bytes());
        if !version.starts_with("HTTP/") && cseq > 0 {
            out.extend_from_slice(format!("CSeq: {cseq}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if let Some((_, bytes)) = body {
            out.extend_from_slice(bytes);
        }
        out
    }

    fn empty_error(&self, version: &str, status: StatusCode, cseq: u32) -> Vec<u8> {
        self.build_response(
            version,
            status,
            cseq,
            &[("Content-Length", "0".into())],
            None,
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Central RTSP/HTTP method dispatcher for AirPlay 2 receiver"
    )]
    async fn handle_request(
        &mut self,
        req: &WireRequest,
        local_addr: SocketAddr,
    ) -> (Vec<u8>, Option<HapSecureSession>) {
        let cseq = req.cseq();
        let method = req.method.as_str();
        let path = req.path();

        match (method, path) {
            ("OPTIONS", _) => {
                let resp = self.build_response(
                    &req.version,
                    StatusCode::OK,
                    cseq,
                    &[("Public", self.spec.public_methods.to_string())],
                    None,
                );
                (resp, None)
            }
            ("GET", "/info") => {
                let plist = self.config.profile.build_info_plist(
                    &self.config,
                    &self.public_key,
                    &self.pairing_identity,
                );
                let body = plist_encode(&plist).unwrap_or_default();
                let resp = self.build_response(
                    &req.version,
                    StatusCode::OK,
                    cseq,
                    &[],
                    Some(("application/x-apple-binary-plist", &body)),
                );
                (resp, None)
            }
            ("POST", "/pair-setup") => {
                if req.body.is_empty() {
                    return (
                        self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq),
                        None,
                    );
                }
                let _ = self.event_tx.send(ReceiverEvent::PairingStarted);
                let res = self.pairing.process_pair_setup(&req.body);
                let mut activate_hap = None;
                if res.new_state == PairingServerState::PairSetupComplete {
                    self.authenticated = true;
                    let _ = self.event_tx.send(ReceiverEvent::PairingComplete);
                    if let Some(keys) = self.pairing.encryption_keys() {
                        // Server encrypts with Control-Read-Encryption-Key (keys.decrypt_key)
                        // and decrypts with Control-Write-Encryption-Key (keys.encrypt_key).
                        activate_hap =
                            Some(HapSecureSession::new(&keys.decrypt_key, &keys.encrypt_key));
                    }
                }
                let resp = self.build_response(
                    &req.version,
                    StatusCode::OK,
                    cseq,
                    &[],
                    Some(("application/octet-stream", &res.response)),
                );
                (resp, activate_hap)
            }
            ("POST", "/pair-verify") => {
                if req.body.is_empty() {
                    return (
                        self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq),
                        None,
                    );
                }
                // Reject standalone /pair-verify from unauthenticated clients so a
                // newly-generated keypair cannot bypass password-protected /pair-setup.
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, StatusCode::FORBIDDEN, cseq),
                        None,
                    );
                }
                let res = self.pairing.process_pair_verify(&req.body);
                let mut activate_hap = None;
                if res.complete {
                    self.authenticated = true;
                    let _ = self.event_tx.send(ReceiverEvent::PairingComplete);
                    if let Some(keys) = self.pairing.encryption_keys() {
                        activate_hap =
                            Some(HapSecureSession::new(&keys.decrypt_key, &keys.encrypt_key));
                    }
                }
                let resp = self.build_response(
                    &req.version,
                    StatusCode::OK,
                    cseq,
                    &[],
                    Some(("application/octet-stream", &res.response)),
                );
                (resp, activate_hap)
            }
            ("POST", "/feedback") => {
                if !self.authenticated && !self.spec.allow_unauth_feedback {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                if let Some(ref active) = self.active_stream {
                    let mut sdict = HashMap::new();
                    sdict.insert("type".to_string(), PlistValue::from(active.stream_type));
                    sdict.insert(
                        "sr".to_string(),
                        PlistValue::Real(f64::from(active.sample_rate)),
                    );
                    let mut root = HashMap::new();
                    root.insert(
                        "streams".to_string(),
                        PlistValue::Array(vec![PlistValue::Dictionary(sdict)]),
                    );
                    let body = plist_encode(&PlistValue::Dictionary(root)).unwrap_or_default();
                    return (
                        self.build_response(
                            &req.version,
                            StatusCode::OK,
                            cseq,
                            &[],
                            Some(("application/x-apple-binary-plist", &body)),
                        ),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("POST", "/command") => {
                let empty =
                    plist_encode(&PlistValue::Dictionary(HashMap::new())).unwrap_or_default();
                (
                    self.build_response(
                        &req.version,
                        StatusCode::OK,
                        cseq,
                        &[],
                        Some(("application/x-apple-binary-plist", &empty)),
                    ),
                    None,
                )
            }
            ("POST", "/auth-setup" | "/audioMode") => (
                self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                None,
            ),
            ("GET" | "POST", _) => (
                self.empty_error(&req.version, StatusCode::NOT_FOUND, cseq),
                None,
            ),
            ("SETUP", _) => {
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                (self.handle_setup(req, cseq, local_addr).await, None)
            }
            ("RECORD", _) => {
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                self.recording = true;
                let _ = self.event_tx.send(ReceiverEvent::StreamingStarted);
                (
                    self.build_response(
                        &req.version,
                        StatusCode::OK,
                        cseq,
                        &[("Audio-Latency", "0".to_string())],
                        None,
                    ),
                    None,
                )
            }
            ("SETRATEANCHORTIME", _) => {
                let valid = plist_decode(&req.body)
                    .ok()
                    .and_then(|v| v.as_dict().map(|d| d.contains_key("rate")))
                    .unwrap_or(false);
                if !valid {
                    return (
                        self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq),
                        None,
                    );
                }
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("ANNOUNCE", _) => {
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                if let Ok(sdp) = std::str::from_utf8(&req.body) {
                    if let Some(asc) = extract_sdp_aac_config(sdp) {
                        self.announced_aac_asc = Some(asc);
                    }
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("FLUSH", _) => {
                if !self.authenticated || (self.spec.require_record_for_flush && !self.recording) {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                if !req.headers.contains_key("rtp-info") {
                    return (
                        self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("FLUSHBUFFERED", _) => {
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                let valid = plist_decode(&req.body)
                    .ok()
                    .and_then(|v| {
                        v.as_dict().map(|d| {
                            d.contains_key("flushUntilSeq") || d.contains_key("flushUntilTS")
                        })
                    })
                    .unwrap_or(false);
                if !valid {
                    return (
                        self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("PAUSE", _) => {
                if !self.spec.pause_implemented {
                    return (
                        self.empty_error(&req.version, StatusCode::NOT_IMPLEMENTED, cseq),
                        None,
                    );
                }
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("SETPEERS", _) => {
                if !self.authenticated {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("SET_PARAMETER", _) => {
                if !self.authenticated
                    || (self.spec.require_setup_for_parameters && !self.session_setup)
                {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                let content_type = req.headers.get("content-type").map_or("", String::as_str);
                if content_type.starts_with("image/") {
                    if !self.spec.accept_dmap_and_artwork {
                        return (self.empty_error(&req.version, StatusCode(456), cseq), None);
                    }
                    if !req.body.is_empty() {
                        let _ = self.event_tx.send(ReceiverEvent::ArtworkUpdated {
                            data: req.body.clone(),
                            mime_type: content_type.to_string(),
                        });
                    }
                } else if content_type.eq_ignore_ascii_case("application/x-dmap-tagged") {
                    if !self.spec.accept_dmap_and_artwork {
                        return (self.empty_error(&req.version, StatusCode(456), cseq), None);
                    }
                    if !req.body.is_empty() {
                        let (title, artist) = parse_dmap_title_artist(&req.body);
                        let _ = self
                            .event_tx
                            .send(ReceiverEvent::MetadataUpdated { title, artist });
                    }
                } else if let Ok(text) = std::str::from_utf8(&req.body) {
                    let mut recognized = false;
                    let mut has_non_empty_line = false;
                    for line in text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        has_non_empty_line = true;
                        if let Some(val) = trimmed.strip_prefix("volume:") {
                            recognized = true;
                            if let Ok(db) = val.trim().parse::<f32>() {
                                // -144 dB is the AirPlay mute sentinel: AirPort10,115 mutes
                                // output without overwriting the stored volume readback.
                                if db > -144.0 {
                                    self.volume_db = db;
                                }
                                let _ = self
                                    .event_tx
                                    .send(ReceiverEvent::VolumeChanged { volume_db: db });
                            }
                        } else if trimmed.starts_with("progress:") {
                            recognized = true;
                        }
                    }
                    if has_non_empty_line && !recognized {
                        return (self.empty_error(&req.version, StatusCode(451), cseq), None);
                    }
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            ("GET_PARAMETER", _) => {
                if !self.authenticated
                    || (self.spec.require_setup_for_parameters && !self.session_setup)
                {
                    return (
                        self.empty_error(&req.version, self.spec.unauth_session_status, cseq),
                        None,
                    );
                }
                let wants_volume = std::str::from_utf8(&req.body).is_ok_and(|text| {
                    let mut saw_key = false;
                    for line in text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if !trimmed.eq_ignore_ascii_case("volume") {
                            return false;
                        }
                        saw_key = true;
                    }
                    saw_key
                });
                if !wants_volume {
                    return (self.empty_error(&req.version, StatusCode(451), cseq), None);
                }
                let body = format!("volume: {:.6}\r\n", self.volume_db);
                (
                    self.build_response(
                        &req.version,
                        StatusCode::OK,
                        cseq,
                        &[],
                        Some(("text/parameters", body.as_bytes())),
                    ),
                    None,
                )
            }
            ("TEARDOWN", _) => {
                let is_stream_only = !req.body.is_empty()
                    && plist_decode(&req.body)
                        .ok()
                        .and_then(|v| v.as_dict().map(|d| d.contains_key("streams")))
                        .unwrap_or(false);
                for task in self.stream_tasks.drain(..) {
                    task.abort();
                }
                self.active_stream = None;
                self.recording = false;
                if !is_stream_only {
                    for task in self.session_tasks.drain(..) {
                        task.abort();
                    }
                    self.session_setup = false;
                    if !self.disconnected_emitted {
                        self.disconnected_emitted = true;
                        let _ = self.event_tx.send(ReceiverEvent::Disconnected);
                    }
                }
                (
                    self.build_response(&req.version, StatusCode::OK, cseq, &[], None),
                    None,
                )
            }
            _ => (
                self.empty_error(&req.version, StatusCode::NOT_IMPLEMENTED, cseq),
                None,
            ),
        }
    }

    async fn handle_setup(
        &mut self,
        req: &WireRequest,
        cseq: u32,
        local_addr: SocketAddr,
    ) -> Vec<u8> {
        let Ok(PlistValue::Dictionary(dict)) = plist_decode(&req.body) else {
            return self.empty_error(&req.version, StatusCode::BAD_REQUEST, cseq);
        };

        if let Some(PlistValue::Array(streams)) = dict.get("streams") {
            self.handle_setup_step2(req, cseq, streams).await
        } else {
            self.handle_setup_step1(req, cseq, &dict, local_addr).await
        }
    }

    async fn handle_setup_step1(
        &mut self,
        req: &WireRequest,
        cseq: u32,
        dict: &HashMap<String, PlistValue>,
        local_addr: SocketAddr,
    ) -> Vec<u8> {
        self.session_setup = true;
        let timing_proto = dict
            .get("timingProtocol")
            .and_then(PlistValue::as_str)
            .unwrap_or("NTP");
        self.timing_is_ptp = timing_proto.eq_ignore_ascii_case("PTP");

        // Bind a real TCP eventPort listener
        let bind_ip = self.config.bind_addr.as_str();
        let event_port = match TcpListener::bind(format!("{bind_ip}:0")).await {
            Ok(listener) => {
                let port = listener.local_addr().map_or(0, |a| a.port());
                let task = tokio::spawn(async move {
                    if let Ok((mut s, _)) = listener.accept().await {
                        let mut buf = [0u8; 1024];
                        while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
                    }
                });
                self.session_tasks.push(task);
                port
            }
            Err(_) => 0,
        };

        // For NTP, bind a real UDP timing socket and answer 0x80 0xD2 -> 0x80 0xD3
        let timing_port = if self.timing_is_ptp {
            0u16
        } else {
            match UdpSocket::bind(format!("{bind_ip}:0")).await {
                Ok(sock) => {
                    let port = sock.local_addr().map_or(0, |a| a.port());
                    let task = tokio::spawn(async move {
                        let mut buf = [0u8; 64];
                        while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                            if n >= 32 && (buf[1] & 0x7F) == 0x52 {
                                let now = NtpTimestamp::now();
                                let mut resp = [0u8; 32];
                                resp[0] = 0x80;
                                resp[1] = 0xD3;
                                resp[3] = 0x07;
                                resp[8..16].copy_from_slice(&buf[24..32]);
                                resp[16..20].copy_from_slice(&now.seconds.to_be_bytes());
                                resp[20..24].copy_from_slice(&now.fraction.to_be_bytes());
                                resp[24..28].copy_from_slice(&now.seconds.to_be_bytes());
                                resp[28..32].copy_from_slice(&now.fraction.to_be_bytes());
                                let _ = sock.send_to(&resp, src).await;
                            }
                        }
                    });
                    self.session_tasks.push(task);
                    port
                }
                Err(_) => 0,
            }
        };

        let mut resp_dict = HashMap::new();
        resp_dict.insert(
            "eventPort".to_string(),
            PlistValue::Integer(i64::from(event_port)),
        );
        resp_dict.insert(
            "timingPort".to_string(),
            PlistValue::Integer(i64::from(timing_port)),
        );
        if self.timing_is_ptp {
            let mut peer_info = HashMap::new();
            peer_info.insert(
                "Addresses".to_string(),
                PlistValue::Array(vec![PlistValue::String(local_addr.ip().to_string())]),
            );
            peer_info.insert(
                "ID".to_string(),
                PlistValue::String(self.config.device_id.clone()),
            );
            resp_dict.insert(
                "timingPeerInfo".to_string(),
                PlistValue::Dictionary(peer_info),
            );
        }

        let body = plist_encode(&PlistValue::Dictionary(resp_dict)).unwrap_or_default();
        self.build_response(
            &req.version,
            StatusCode::OK,
            cseq,
            &[],
            Some(("application/x-apple-binary-plist", &body)),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Binds buffered TCP or realtime UDP audio/control sockets and builds SETUP Step \
                  2 plist"
    )]
    async fn handle_setup_step2(
        &mut self,
        req: &WireRequest,
        cseq: u32,
        streams: &[PlistValue],
    ) -> Vec<u8> {
        let Some(PlistValue::Dictionary(sdict)) = streams.first() else {
            let empty = plist_encode(&PlistValue::Dictionary(HashMap::new())).unwrap_or_default();
            return self.build_response(
                &req.version,
                StatusCode::OK,
                cseq,
                &[],
                Some(("application/x-apple-binary-plist", &empty)),
            );
        };

        let stream_type = plist_u64(sdict.get("type")).unwrap_or(96);
        if stream_type != 96 && stream_type != 103 {
            let empty = plist_encode(&PlistValue::Dictionary(HashMap::new())).unwrap_or_default();
            return self.build_response(
                &req.version,
                StatusCode::OK,
                cseq,
                &[],
                Some(("application/x-apple-binary-plist", &empty)),
            );
        }
        let ct = plist_u64(sdict.get("ct")).unwrap_or(1);
        #[allow(clippy::cast_possible_truncation, reason = "Sample rate fits in u32")]
        let sr = plist_u64(sdict.get("sr")).unwrap_or(44100) as u32;
        #[allow(clippy::cast_possible_truncation, reason = "Bit depth is 16 or 24")]
        let bit_depth = plist_u64(sdict.get("ss")).unwrap_or(16) as u8;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Samples per frame fits in u32"
        )]
        let spf = plist_u64(sdict.get("spf")).unwrap_or(352) as u32;
        let shk: Option<[u8; 32]> = sdict.get("shk").and_then(|v| {
            if let PlistValue::Data(d) = v {
                d.as_slice().try_into().ok()
            } else {
                None
            }
        });

        let meta = ActiveStreamMeta {
            stream_type,
            compression_type: ct,
            sample_rate: sr,
            bit_depth,
            spf,
            shk,
            aac_asc: self.announced_aac_asc.clone(),
        };
        // Abort any previously active stream tasks before binding replacement sockets.
        for task in self.stream_tasks.drain(..) {
            task.abort();
        }
        self.active_stream = Some(meta.clone());

        let bind_ip = self.config.bind_addr.as_str();
        let event_tx = self.event_tx.clone();
        let mut resp_stream = HashMap::new();
        resp_stream.insert("type".to_string(), PlistValue::from(stream_type));

        if stream_type == 103 {
            // Buffered TCP audio listener + UDP control port (matching AirPort10,115)
            let Ok(listener) = TcpListener::bind(format!("{bind_ip}:0")).await else {
                return self.empty_error(&req.version, StatusCode::INTERNAL_ERROR, cseq);
            };
            let Ok(ctrl_sock) = UdpSocket::bind(format!("{bind_ip}:0")).await else {
                return self.empty_error(&req.version, StatusCode::INTERNAL_ERROR, cseq);
            };
            let data_port = listener.local_addr().map_or(0, |a| a.port());
            let ctrl_port = ctrl_sock.local_addr().map_or(0, |a| a.port());
            let task = tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await {
                    run_buffered_tcp_receiver(stream, meta, event_tx).await;
                }
            });
            let ctrl_task = tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while ctrl_sock.recv_from(&mut buf).await.is_ok() {}
            });
            self.stream_tasks.push(task);
            self.stream_tasks.push(ctrl_task);
            resp_stream.insert(
                "dataPort".to_string(),
                PlistValue::Integer(i64::from(data_port)),
            );
            resp_stream.insert(
                "controlPort".to_string(),
                PlistValue::Integer(i64::from(ctrl_port)),
            );
            resp_stream.insert(
                "audioBufferSize".to_string(),
                PlistValue::Integer(3 * 1024 * 1024),
            );
        } else {
            // Realtime UDP data + control sockets
            let Ok(data_sock) = UdpSocket::bind(format!("{bind_ip}:0")).await else {
                return self.empty_error(&req.version, StatusCode::INTERNAL_ERROR, cseq);
            };
            let Ok(ctrl_sock) = UdpSocket::bind(format!("{bind_ip}:0")).await else {
                return self.empty_error(&req.version, StatusCode::INTERNAL_ERROR, cseq);
            };
            let data_port = data_sock.local_addr().map_or(0, |a| a.port());
            let ctrl_port = ctrl_sock.local_addr().map_or(0, |a| a.port());

            let data_task = tokio::spawn(async move {
                run_realtime_udp_receiver(data_sock, meta, event_tx).await;
            });
            let ctrl_task = tokio::spawn(async move {
                let mut buf = [0u8; 512];
                while ctrl_sock.recv_from(&mut buf).await.is_ok() {}
            });
            self.stream_tasks.push(data_task);
            self.stream_tasks.push(ctrl_task);

            resp_stream.insert(
                "dataPort".to_string(),
                PlistValue::Integer(i64::from(data_port)),
            );
            resp_stream.insert(
                "controlPort".to_string(),
                PlistValue::Integer(i64::from(ctrl_port)),
            );
        }

        let mut resp_dict = HashMap::new();
        resp_dict.insert(
            "streams".to_string(),
            PlistValue::Array(vec![PlistValue::Dictionary(resp_stream)]),
        );
        let body = plist_encode(&PlistValue::Dictionary(resp_dict)).unwrap_or_default();
        self.build_response(
            &req.version,
            StatusCode::OK,
            cseq,
            &[],
            Some(("application/x-apple-binary-plist", &body)),
        )
    }
}

/// Result of attempting to parse the next HTTP/RTSP request from a byte buffer.
enum ParseStatus {
    /// Complete request parsed along with the number of bytes consumed.
    Complete(WireRequest, usize),
    /// More bytes are needed (within configured header/body size limits).
    Incomplete,
    /// Request exceeded size limits or was malformed; connection should close.
    TooLargeOrMalformed,
}

/// Run a single accepted TCP client connection to completion or until `shutdown_rx` fires.
pub async fn handle_connection(
    mut stream: TcpStream,
    config: Ap2Config,
    identity: Ed25519KeyPair,
    pairing_identity: String,
    event_tx: broadcast::Sender<ReceiverEvent>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let local_addr = stream
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 7000)));
    let mut session = ConnectionSession::new(config, identity, pairing_identity, event_tx);
    let mut raw_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut plain_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];

    loop {
        // Try to extract all complete requests from plain_buf
        loop {
            match parse_next_request(&plain_buf) {
                ParseStatus::Complete(req, consumed) => {
                    plain_buf.drain(..consumed);
                    let (resp, next_hap) = session.handle_request(&req, local_addr).await;

                    let wire_out = if let Some(ref mut hap) = session.hap {
                        match hap.encrypt(&resp) {
                            Ok(enc) => enc,
                            Err(e) => {
                                tracing::error!("Receiver HAP encrypt error: {e}");
                                return;
                            }
                        }
                    } else {
                        resp
                    };

                    if stream.write_all(&wire_out).await.is_err() {
                        return;
                    }
                    if let Some(new_hap) = next_hap {
                        session.hap = Some(new_hap);
                    }
                }
                ParseStatus::Incomplete => break,
                ParseStatus::TooLargeOrMalformed => {
                    tracing::warn!("Closing connection: request exceeded size limit or malformed");
                    return;
                }
            }
        }

        let n = tokio::select! {
            _ = shutdown_rx.recv() => {
                tracing::debug!("Session shutting down on receiver stop");
                return;
            }
            res = stream.read(&mut tmp) => {
                match res {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                }
            }
        };

        if let Some(ref mut hap) = session.hap {
            if raw_buf.len() + n > MAX_RAW_BUFFER_BYTES {
                tracing::warn!("Closing connection: encrypted buffer exceeded limit");
                return;
            }
            raw_buf.extend_from_slice(&tmp[..n]);
            loop {
                if raw_buf.len() < 2 {
                    break;
                }
                let block_len = u16::from_le_bytes([raw_buf[0], raw_buf[1]]) as usize;
                let total_frame = 2 + block_len + 16;
                if raw_buf.len() < total_frame {
                    break;
                }
                match hap.decrypt_block(&raw_buf[..total_frame]) {
                    Ok((dec, _)) => {
                        if plain_buf.len() + dec.len() > MAX_HEADER_BYTES + MAX_BODY_BYTES {
                            tracing::warn!("Closing connection: plaintext buffer exceeded limit");
                            return;
                        }
                        plain_buf.extend_from_slice(&dec);
                        raw_buf.drain(..total_frame);
                    }
                    Err(e) => {
                        tracing::error!("Receiver HAP decrypt error: {e}");
                        return;
                    }
                }
            }
        } else {
            if plain_buf.len() + n > MAX_HEADER_BYTES + MAX_BODY_BYTES {
                tracing::warn!("Closing connection: plaintext buffer exceeded limit");
                return;
            }
            plain_buf.extend_from_slice(&tmp[..n]);
        }
    }
}

fn parse_next_request(buf: &[u8]) -> ParseStatus {
    let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEADER_BYTES {
            ParseStatus::TooLargeOrMalformed
        } else {
            ParseStatus::Incomplete
        };
    };
    if hdr_end > MAX_HEADER_BYTES {
        return ParseStatus::TooLargeOrMalformed;
    }
    let Ok(hdr_str) = std::str::from_utf8(&buf[..hdr_end]) else {
        return ParseStatus::TooLargeOrMalformed;
    };
    let mut lines = hdr_str.split("\r\n");
    let Some(first) = lines.next() else {
        return ParseStatus::TooLargeOrMalformed;
    };
    let mut parts = first.split_whitespace();
    let (Some(method), Some(uri)) = (parts.next(), parts.next()) else {
        return ParseStatus::TooLargeOrMalformed;
    };
    let method = method.to_string();
    let uri = uri.to_string();
    let version = parts.next().unwrap_or("RTSP/1.0").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = match headers.get("content-length") {
        Some(v) => match v.parse() {
            Ok(len) if len <= MAX_BODY_BYTES => len,
            _ => return ParseStatus::TooLargeOrMalformed,
        },
        None => 0,
    };

    let Some(total) = hdr_end
        .checked_add(4)
        .and_then(|v| v.checked_add(content_len))
    else {
        return ParseStatus::TooLargeOrMalformed;
    };
    if buf.len() < total {
        return ParseStatus::Incomplete;
    }

    let body = buf[hdr_end + 4..total].to_vec();
    ParseStatus::Complete(
        WireRequest {
            method,
            uri,
            version,
            headers,
            body,
        },
        total,
    )
}

/// Sequence-aware reordering and deduplication buffer for realtime UDP RTP packets.
///
/// Tracks an unwrapped monotonic `u64` expected sequence number so rebasing is
/// never needed and `u16` sequence wraparound (`65535 -> 0`) is handled seamlessly.
struct RealtimeReorderBuffer<T> {
    next_seq: Option<u64>,
    pending: BTreeMap<u64, T>,
    max_window: usize,
}

impl<T> RealtimeReorderBuffer<T> {
    fn new(max_window: usize) -> Self {
        Self {
            next_seq: None,
            pending: BTreeMap::new(),
            max_window,
        }
    }

    /// Insert an item with RTP `seq`, returning any items now ready to process
    /// in strict sequence order.
    fn push(&mut self, seq: u16, item: T) -> Vec<T> {
        let mut ready = Vec::new();
        let expected = *self.next_seq.get_or_insert_with(|| u64::from(seq));
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_possible_wrap,
            reason = "RFC 3550 wrapping 16-bit sequence delta"
        )]
        let delta = seq.wrapping_sub(expected as u16) as i16;

        if delta < 0 {
            // Late duplicate or already played out — drop
            return ready;
        }

        #[allow(clippy::cast_sign_loss, reason = "Guarded by delta >= 0")]
        let abs_seq = expected + delta as u64;
        self.pending.entry(abs_seq).or_insert(item);

        // If buffer exceeds max_window, advance past missing gap to avoid stalling
        if self.pending.len() > self.max_window {
            if let Some(&min_seq) = self.pending.keys().next() {
                self.next_seq = Some(min_seq);
            }
        }

        let mut cur = self.next_seq.unwrap_or(expected);
        while let Some(next_item) = self.pending.remove(&cur) {
            ready.push(next_item);
            cur += 1;
        }
        self.next_seq = Some(cur);
        ready
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Advance past the oldest missing sequence gap and drain contiguous
    /// buffered items (invoked when the playout deadline expires).
    fn drain_next_gap(&mut self) -> Vec<T> {
        let mut ready = Vec::new();
        let Some(&min_seq) = self.pending.keys().next() else {
            return ready;
        };
        let mut cur = min_seq;
        while let Some(next_item) = self.pending.remove(&cur) {
            ready.push(next_item);
            cur += 1;
        }
        self.next_seq = Some(cur);
        ready
    }
}

async fn run_realtime_udp_receiver(
    sock: UdpSocket,
    meta: ActiveStreamMeta,
    event_tx: broadcast::Sender<ReceiverEvent>,
) {
    let mut buf = [0u8; 4096];
    let cipher = meta.shk.map(|k| ChaCha20Poly1305::new(&Key::from(k)));
    let mut reorder: RealtimeReorderBuffer<Vec<u8>> = RealtimeReorderBuffer::new(32);
    let mut decoder = Ap2AudioDecoder::new(
        meta.compression_type,
        meta.sample_rate,
        meta.bit_depth,
        meta.spf,
        meta.aac_asc.as_deref(),
    );
    let gap_deadline = std::time::Duration::from_millis(40);
    loop {
        if reorder.is_empty() {
            let Ok((n, _)) = sock.recv_from(&mut buf).await else {
                break;
            };
            if n < 12 {
                continue;
            }
            let seq = u16::from_be_bytes([buf[2], buf[3]]);
            if let Some(plain) = decrypt_rtp_audio(&buf[..n], cipher.as_ref()) {
                for ordered in reorder.push(seq, plain) {
                    if let Some(samples) = decoder.decode(&ordered) {
                        let _ = event_tx.send(ReceiverEvent::AudioData {
                            samples,
                            sample_rate: meta.sample_rate,
                        });
                    }
                }
            }
        } else {
            tokio::select! {
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, _)) = res else {
                        break;
                    };
                    if n < 12 {
                        continue;
                    }
                    let seq = u16::from_be_bytes([buf[2], buf[3]]);
                    if let Some(plain) = decrypt_rtp_audio(&buf[..n], cipher.as_ref()) {
                        for ordered in reorder.push(seq, plain) {
                            if let Some(samples) = decoder.decode(&ordered) {
                                let _ = event_tx.send(ReceiverEvent::AudioData {
                                    samples,
                                    sample_rate: meta.sample_rate,
                                });
                            }
                        }
                    }
                }
                () = tokio::time::sleep(gap_deadline) => {
                    for ordered in reorder.drain_next_gap() {
                        if let Some(samples) = decoder.decode(&ordered) {
                            let _ = event_tx.send(ReceiverEvent::AudioData {
                                samples,
                                sample_rate: meta.sample_rate,
                            });
                        }
                    }
                }
            }
        }
    }
}

async fn run_buffered_tcp_receiver(
    mut stream: TcpStream,
    meta: ActiveStreamMeta,
    event_tx: broadcast::Sender<ReceiverEvent>,
) {
    let cipher = meta.shk.map(|k| ChaCha20Poly1305::new(&Key::from(k)));
    let mut decoder = Ap2AudioDecoder::new(
        meta.compression_type,
        meta.sample_rate,
        meta.bit_depth,
        meta.spf,
        meta.aac_asc.as_deref(),
    );
    let mut len_buf = [0u8; 2];
    let mut pkt_buf = Vec::with_capacity(4096);
    while stream.read_exact(&mut len_buf).await.is_ok() {
        let total_len = usize::from(u16::from_be_bytes(len_buf));
        if total_len < 14 {
            break;
        }
        let pkt_len = total_len - 2;
        pkt_buf.resize(pkt_len, 0);
        if stream.read_exact(&mut pkt_buf).await.is_err() {
            break;
        }
        if let Some(plain) = decrypt_rtp_audio(&pkt_buf, cipher.as_ref()) {
            if let Some(samples) = decoder.decode(&plain) {
                let _ = event_tx.send(ReceiverEvent::AudioData {
                    samples,
                    sample_rate: meta.sample_rate,
                });
            }
        }
    }
}

/// Extract `minm` (title) and `asar` (artist) UTF-8 strings from a DMAP/DAAP
/// `mlit` container payload.
fn parse_dmap_title_artist(data: &[u8]) -> (Option<String>, Option<String>) {
    let mut title = None;
    let mut artist = None;
    let slice = if data.len() >= 8 && &data[0..4] == b"mlit" {
        &data[8..]
    } else {
        data
    };
    let mut offset = 0;
    while offset + 8 <= slice.len() {
        let tag = &slice[offset..offset + 4];
        let len = u32::from_be_bytes([
            slice[offset + 4],
            slice[offset + 5],
            slice[offset + 6],
            slice[offset + 7],
        ]) as usize;
        offset += 8;
        if offset + len > slice.len() {
            break;
        }
        let val = &slice[offset..offset + len];
        if tag == b"minm" {
            title = std::str::from_utf8(val).ok().map(String::from);
        } else if tag == b"asar" {
            artist = std::str::from_utf8(val).ok().map(String::from);
        }
        offset += len;
    }
    (title, artist)
}

/// Extract hex-encoded `config=<hex>` (`AudioSpecificConfig`) from an `ANNOUNCE` SDP body.
fn extract_sdp_aac_config(sdp: &str) -> Option<Vec<u8>> {
    for line in sdp.lines() {
        if let Some(idx) = line.find("config=") {
            let rest = &line[idx + 7..];
            let hex_str = rest.split([';', ' ', '\r', '\n']).next().unwrap_or("");
            if !hex_str.is_empty() {
                if let Ok(bytes) = hex::decode(hex_str) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

fn decrypt_rtp_audio(packet: &[u8], cipher: Option<&ChaCha20Poly1305>) -> Option<Vec<u8>> {
    if packet.len() < 12 {
        return None;
    }
    let Some(cipher) = cipher else {
        return Some(packet[12..].to_vec());
    };
    if packet.len() < 12 + 16 + 8 {
        return None;
    }
    let aad = &packet[4..12];
    let nonce_offset = packet.len() - 8;
    let tag_offset = nonce_offset - 16;
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes[4..12].copy_from_slice(&packet[nonce_offset..]);
    let nonce = Nonce::from(nonce_bytes);
    let tag_bytes: [u8; 16] = packet[tag_offset..nonce_offset].try_into().ok()?;
    let tag = Tag::from(tag_bytes);
    let mut plaintext = packet[12..tag_offset].to_vec();
    #[allow(deprecated, reason = "Matches HapSecureSession aead usage")]
    cipher
        .decrypt_in_place_detached(&nonce, aad, &mut plaintext, &tag)
        .ok()?;
    Some(plaintext)
}

fn plist_u64(val: Option<&PlistValue>) -> Option<u64> {
    match val? {
        PlistValue::UnsignedInteger(u) => Some(*u),
        PlistValue::Integer(i) if *i >= 0 =>
        {
            #[allow(clippy::cast_sign_loss, reason = "Guarded by *i >= 0")]
            Some(*i as u64)
        }
        _ => None,
    }
}

const fn status_reason(status: StatusCode) -> &'static str {
    match status.0 {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        451 => "Parameter Not Understood",
        455 => "Method Not Valid In This State",
        456 => "Header Field Not Valid",
        470 => "Connection Authorization Required",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    }
}

/// Fuzzing harness exercising RTSP framing, SDP config extraction, RTP
/// ChaCha20-Poly1305 decryption, sequence reordering, and audio decoding on
/// arbitrary untrusted bytes.
#[doc(hidden)]
pub fn fuzz_session_primitives(data: &[u8]) {
    let _ = parse_next_request(data);

    if let Ok(s) = std::str::from_utf8(data) {
        let _ = extract_sdp_aac_config(s);
    }

    let cipher = ChaCha20Poly1305::new(&Key::from([0x42u8; 32]));
    let _ = decrypt_rtp_audio(data, None);
    let _ = decrypt_rtp_audio(data, Some(&cipher));

    // Exercise sequence reordering buffer invariants on arbitrary u16 sequences
    let mut reorder: RealtimeReorderBuffer<u16> = RealtimeReorderBuffer::new(16);
    for pair in data.chunks_exact(2).take(64) {
        let seq = u16::from_be_bytes([pair[0], pair[1]]);
        let _ = reorder.push(seq, seq);
    }
    while !reorder.is_empty() {
        let _ = reorder.drain_next_gap();
    }

    // Exercise PCM, ALAC, and AAC decoders on arbitrary payload bytes
    if let Some((&mode, payload)) = data.split_first() {
        let (ct, sr, depth, spf) = match mode % 6 {
            0 => (0x1, 44_100, 16, 352),
            1 => (0x1, 48_000, 24, 352),
            2 => (0x2, 44_100, 16, 352),
            3 => (0x2, 48_000, 24, 352),
            4 => (0x4, 44_100, 16, 1024),
            _ => (0x8, 44_100, 16, 512),
        };
        let mut dec = Ap2AudioDecoder::new(ct, sr, depth, spf, None);
        let _ = dec.decode(payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reorder_buffer_multi_step_reordering_and_duplicates() {
        let mut buf = RealtimeReorderBuffer::new(8);
        let empty: Vec<Vec<i16>> = Vec::new();
        assert_eq!(buf.push(100, vec![100]), vec![vec![100]]);
        assert_eq!(buf.push(103, vec![103]), empty);
        assert_eq!(buf.push(101, vec![101]), vec![vec![101]]);
        // Duplicate of already-played packet must be dropped
        assert_eq!(buf.push(101, vec![999]), empty);
        // Packet 102 unlocks BOTH 102 and 103 in order!
        assert_eq!(buf.push(102, vec![102]), vec![vec![102], vec![103]]);
    }

    #[test]
    fn test_reorder_buffer_u16_wraparound() {
        let mut buf = RealtimeReorderBuffer::new(8);
        let empty: Vec<Vec<i16>> = Vec::new();
        assert_eq!(buf.push(65534, vec![1]), vec![vec![1]]);
        assert_eq!(buf.push(1, vec![4]), empty);
        assert_eq!(buf.push(65535, vec![2]), vec![vec![2]]);
        assert_eq!(buf.push(0, vec![3]), vec![vec![3], vec![4]]);
    }

    #[test]
    fn test_reorder_buffer_drain_gap_on_deadline() {
        let mut buf = RealtimeReorderBuffer::new(8);
        let empty: Vec<Vec<i16>> = Vec::new();
        assert_eq!(buf.push(100, vec![100]), vec![vec![100]]);
        // Packet 101 lost; 102 and 103 buffered at end of stream
        assert_eq!(buf.push(102, vec![102]), empty);
        assert_eq!(buf.push(103, vec![103]), empty);
        assert!(!buf.is_empty());
        // Deadline drains 102 and 103 in order without needing more arrivals
        assert_eq!(buf.drain_next_gap(), vec![vec![102], vec![103]]);
        assert!(buf.is_empty());
    }
}
