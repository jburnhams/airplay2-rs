//! Main `AirPlay` receiver implementation

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, broadcast, mpsc};

use super::config::ReceiverConfig;
use super::events::ReceiverEvent;
use super::gen1_wire;
use super::playback_owner::PlaybackOwner;
use super::raop_playback::RaopPlayback;
use super::session_manager::{SessionManager, SessionManagerConfig};
use super::set_parameter_handler::ParameterUpdate;
use crate::discovery::advertiser::{AdvertiserConfig, AsyncRaopAdvertiser};
use crate::net::{AsyncReadExt, AsyncWriteExt};
use crate::protocol::rtsp::transport::TransportHeader;
use crate::protocol::rtsp::{RtspRequest, RtspServerCodec, encode_response};

/// `AirPlay` 1 receiver
pub struct AirPlayReceiver {
    config: ReceiverConfig,
    session_manager: Option<Arc<SessionManager>>,
    state: Arc<RwLock<ReceiverState>>,
    event_tx: broadcast::Sender<ReceiverEvent>,
    shutdown_tx: Option<mpsc::Sender<()>>,
    server_task: Option<tokio::task::JoinHandle<()>>,
}

/// Receiver state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverState {
    /// Receiver is stopped
    Stopped,
    /// Receiver is starting
    Starting,
    /// Receiver is running and accepting connections
    Running,
    /// Receiver is stopping
    Stopping,
}

impl AirPlayReceiver {
    /// Create a new receiver with configuration
    #[must_use]
    pub fn new(config: ReceiverConfig) -> Self {
        let (event_tx, _) = broadcast::channel(64);

        Self {
            config,
            session_manager: None,
            state: Arc::new(RwLock::new(ReceiverState::Stopped)),
            event_tx,
            shutdown_tx: None,
            server_task: None,
        }
    }

    /// Create with default configuration
    pub fn with_name(name: impl Into<String>) -> Self {
        Self::new(ReceiverConfig::with_name(name))
    }

    /// Subscribe to events
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ReceiverEvent> {
        self.event_tx.subscribe()
    }

    /// Get current state
    pub async fn state(&self) -> ReceiverState {
        *self.state.read().await
    }

    /// Current state retained for late consumers; `AudioData` is pre-volume.
    pub async fn current_playback_controls(&self) -> Option<super::PlaybackControls> {
        if let Some(manager) = &self.session_manager {
            manager.current_playback_controls().await
        } else {
            None
        }
    }

    /// Start the receiver
    ///
    /// # Errors
    ///
    /// Returns error if receiver cannot start (e.g. port already in use).
    pub async fn start(&mut self) -> Result<(), ReceiverError> {
        {
            let mut state = self.state.write().await;
            if *state != ReceiverState::Stopped {
                return Err(ReceiverError::AlreadyRunning);
            }
            *state = ReceiverState::Starting;
        }

        // Create shutdown channel
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);
        self.shutdown_tx = Some(shutdown_tx);

        // Bind before advertising the actual listening address and port.
        let listener = TcpListener::bind(SocketAddr::new(self.config.bind_addr, self.config.port))
            .await
            .map_err(|e| ReceiverError::Network(e.to_string()))?;
        let actual_port = listener.local_addr()?.port();
        let device_mac = resolved_device_mac(&self.config).await?;
        self.config.device_mac = Some(device_mac);

        let advertiser = start_raop_advertisement(&self.config, actual_port, device_mac).await?;

        // Create session manager
        let session_manager = Arc::new(SessionManager::new(SessionManagerConfig {
            idle_timeout: self.config.session_timeout,
            preemption_policy: if self.config.allow_preemption {
                super::session_manager::PreemptionPolicy::AllowPreempt
            } else {
                super::session_manager::PreemptionPolicy::Reject
            },
            ..Default::default()
        }));
        self.session_manager = Some(session_manager.clone());

        // Emit started event
        let _ = self.event_tx.send(ReceiverEvent::Started {
            name: self.config.name.clone(),
            port: actual_port,
        });

        *self.state.write().await = ReceiverState::Running;

        // Clone for async task
        let event_tx = self.event_tx.clone();
        let state = self.state.clone();
        let config = self.config.clone();

        let owner = Arc::new(PlaybackOwner::default());
        // Main server loop
        self.server_task = Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        match result {
                            Ok((stream, addr)) => {
                                let session_manager = session_manager.clone();
                                let event_tx = event_tx.clone();
                                let config = config.clone();
                                let owner = owner.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = handle_connection(
                                        stream,
                                        addr,
                                        session_manager,
                                        event_tx,
                                        config,
                                        owner,
                                    ).await {
                                        tracing::error!("Connection error: {}", e);
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::error!("Accept error: {}", e);
                            }
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        break;
                    }
                }
            }

            // Cleanup: stop playback and invalidate idle connection readers.
            owner.new_connection();
            owner.stop_all().await;
            if let Some(advertiser) = advertiser {
                advertiser.shutdown().await;
            }
            *state.write().await = ReceiverState::Stopped;
            let _ = event_tx.send(ReceiverEvent::Stopped);
        }));

        Ok(())
    }

    /// Stop the receiver
    ///
    /// # Errors
    ///
    /// Returns error if receiver cannot stop (should not happen).
    pub async fn stop(&mut self) -> Result<(), ReceiverError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(()).await;
            *self.state.write().await = ReceiverState::Stopping;
            if let Some(task) = self.server_task.take() {
                tokio::time::timeout(std::time::Duration::from_secs(2), task)
                    .await
                    .map_err(|_| ReceiverError::Session("server stop timed out".to_string()))?
                    .map_err(|error| ReceiverError::Session(error.to_string()))?;
            }
        }
        Ok(())
    }
}

fn add_apple_response(
    request: &RtspRequest,
    response: &mut crate::protocol::rtsp::RtspResponse,
    stream: &TcpStream,
    config: &ReceiverConfig,
) -> Result<(), ReceiverError> {
    use crate::protocol::rtsp::StatusCode;
    use crate::protocol::rtsp::server_codec::ResponseBuilder;

    if request.method != crate::protocol::rtsp::Method::Options || !response.is_success() {
        return Ok(());
    }
    let Some(challenge) = request.headers.get("Apple-Challenge") else {
        return Ok(());
    };
    match apple_response_for_header(
        challenge,
        stream.local_addr()?.ip(),
        config.rsa_private_key.as_ref(),
        config.device_mac.as_ref(),
    ) {
        Ok(Some(value)) => {
            response.headers.insert("Apple-Response".to_string(), value);
        }
        Ok(None) => {}
        Err(_) => {
            *response = ResponseBuilder::error(StatusCode::BAD_REQUEST)
                .cseq(request.headers.cseq().unwrap_or(0))
                .build();
        }
    }
    Ok(())
}

fn apple_response_for_header(
    challenge: &str,
    local_ip: std::net::IpAddr,
    private_key: Option<&crate::protocol::crypto::RaopRsaPrivateKey>,
    mac: Option<&[u8; 6]>,
) -> Result<Option<String>, crate::protocol::crypto::CryptoError> {
    let (Some(private_key), Some(mac)) = (private_key, mac) else {
        return Ok(None);
    };
    let challenge = crate::protocol::raop::decode_challenge(challenge)?;
    if challenge.len() != crate::protocol::raop::CHALLENGE_SIZE {
        return Err(crate::protocol::crypto::CryptoError::DecryptionFailed(
            "Apple-Challenge must contain exactly 16 bytes".to_string(),
        ));
    }
    crate::protocol::raop::generate_response_unprefixed(private_key, &challenge, &local_ip, mac)
        .map(Some)
}

async fn start_raop_advertisement(
    config: &super::ReceiverConfig,
    actual_port: u16,
    device_mac: [u8; 6],
) -> Result<Option<AsyncRaopAdvertiser>, ReceiverError> {
    if !config.advertise {
        return Ok(None);
    }
    let mut capabilities = config.capabilities.clone();
    capabilities.password_required = config.password.is_some();
    if config.rsa_private_key.is_none() {
        capabilities.encryption_types.retain(|kind| *kind == 0);
    }
    // Advertise AAC only if a real RAOP implementation accepts it.
    capabilities.codecs.retain(|kind| matches!(kind, 0 | 1));
    if config.raop_profile == super::RaopReceiverProfile::AirPortExpressGen1Draft {
        capabilities.model = "AirPort4,107".to_string();
    }
    let advertiser_config = AdvertiserConfig {
        name: config.name.clone(),
        port: actual_port,
        mac_override: Some(device_mac),
        capabilities,
    };
    AsyncRaopAdvertiser::start_with_profile(advertiser_config, config.raop_profile.into())
        .await
        .map(Some)
        .map_err(|error| ReceiverError::Advertisement(error.to_string()))
}

async fn resolved_device_mac(config: &ReceiverConfig) -> Result<[u8; 6], ReceiverError> {
    if let Some(device_mac) = config.device_mac {
        return Ok(device_mac);
    }
    tokio::task::spawn_blocking(crate::discovery::advertiser::get_device_mac)
        .await
        .map_err(|error| ReceiverError::Advertisement(error.to_string()))?
        .map_err(|error| ReceiverError::Advertisement(error.to_string()))
}

fn configured_volume_db(config: &ReceiverConfig) -> f32 {
    let linear = if config.initial_volume.is_finite() {
        config.initial_volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if linear == 0.0 {
        -144.0
    } else {
        20.0 * linear.log10()
    }
}

async fn apply_session_state(
    session_manager: &SessionManager,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    owner: &Arc<PlaybackOwner>,
    connection: u64,
    new_state: super::session::SessionState,
    is_raop_record: bool,
    successful: bool,
) -> Result<(), ReceiverError> {
    if is_raop_record && successful {
        session_manager
            .with_session(|session| session.notify_raop_record())
            .await
            .map_err(|e| ReceiverError::Session(e.to_string()))?;
    }
    if new_state == super::session::SessionState::Streaming
        || new_state == super::session::SessionState::Paused
    {
        let paused = new_state == super::session::SessionState::Paused;
        owner.pause(connection, paused).await;
        let event = if paused {
            ReceiverEvent::PlaybackPaused
        } else {
            ReceiverEvent::PlaybackStarted
        };
        let _ = event_tx.send(event);
    }
    if new_state == super::session::SessionState::Teardown {
        let _ = event_tx.send(ReceiverEvent::PlaybackStopped);
    }
    let _ = session_manager.update_state(new_state).await;
    Ok(())
}

/// Handle a single client connection
async fn handle_connection(
    mut stream: TcpStream,
    addr: SocketAddr,
    session_manager: Arc<SessionManager>,
    event_tx: broadcast::Sender<ReceiverEvent>,
    config: ReceiverConfig,
    owner: Arc<PlaybackOwner>,
) -> Result<(), ReceiverError> {
    let local_addr = stream.local_addr()?;
    // Admit the connection before preemption: a rejected socket must not stop
    // the existing session when the policy is Reject.
    let _session_id = session_manager
        .start_session_with_volume(addr, configured_volume_db(&config))
        .await
        .map_err(|e| ReceiverError::Session(e.to_string()))?;
    let connection = owner.new_connection();
    owner.retire_previous(connection).await;
    let _ = event_tx.send(ReceiverEvent::ClientConnected {
        address: addr,
        user_agent: None,
    });

    // Use config to setup pipeline later (placeholder to avoid unused warning)
    tracing::debug!("Session started with config: {:?}", config.name);

    let context = RtspConnectionContext {
        session_manager: &session_manager,
        event_tx: &event_tx,
        owner: &owner,
        addr,
        local_addr,
        connection,
        config: &config,
    };
    serve_rtsp_requests(&mut stream, context).await?;

    // Cleanup
    owner.stop(connection).await;
    if owner.is_current(connection) {
        session_manager.end_session("Connection closed").await;
    }
    let _ = event_tx.send(ReceiverEvent::ClientDisconnected {
        address: addr,
        reason: "Connection closed".to_string(),
    });

    Ok(())
}

struct RtspConnectionContext<'a> {
    session_manager: &'a Arc<SessionManager>,
    event_tx: &'a broadcast::Sender<ReceiverEvent>,
    owner: &'a Arc<PlaybackOwner>,
    addr: SocketAddr,
    local_addr: SocketAddr,
    connection: u64,
    config: &'a ReceiverConfig,
}

const PASSWORD_REALM: &str = "raop";

fn is_authorized(request: &RtspRequest, password: &str, nonce: &str) -> bool {
    request.headers.get("Authorization").is_some_and(|value| {
        crate::protocol::raop::digest::verify(
            value,
            password,
            PASSWORD_REALM,
            nonce,
            request.method.as_str(),
            &request.uri,
        )
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "One linear pass per request keeps the reply ordering visible"
)]
async fn serve_rtsp_requests(
    stream: &mut TcpStream,
    context: RtspConnectionContext<'_>,
) -> Result<(), ReceiverError> {
    let session_manager = context.session_manager;
    let event_tx = context.event_tx;
    let owner = context.owner;
    let addr = context.addr;
    let local_addr = context.local_addr;
    let connection = context.connection;
    let config = context.config;
    let mut codec = RtspServerCodec::new();
    let mut buf = vec![0u8; 4096];

    let draft = config.raop_profile
        == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft;
    let mut pending = Vec::new();

    // One nonce for the life of the connection.
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    'connection: loop {
        let Some(n) = read_rtsp_bytes(stream, &mut buf, owner, connection, session_manager).await
        else {
            break;
        };

        if draft {
            pending.extend_from_slice(&buf[..n]);
        } else {
            codec.feed(&buf[..n]);
        }

        loop {
            let Some((request, unknown_method)) =
                next_request(stream, draft, &mut codec, &mut pending).await
            else {
                break 'connection;
            };
            let Some(request) = request else {
                break;
            };
            if !owner.is_current(connection) {
                break;
            }
            // An unknown method carries a placeholder, logged by the decoder.
            if !unknown_method {
                tracing::debug!(
                    method = ?request.method,
                    cseq = request.headers.cseq(),
                    "RTSP request received"
                );
            }
            // The device answers a challenge on every method, or hangs up.
            let apple = if draft {
                match draft_apple_response(&request, stream, config)? {
                    Ok(value) => value,
                    Err(()) => break 'connection,
                }
            } else {
                None
            };
            if let Some(password) = &config.password
                && !is_authorized(&request, password.expose(), &nonce)
            {
                let mut refusal = crate::protocol::rtsp::server_codec::ResponseBuilder::error(
                    crate::protocol::rtsp::StatusCode(401),
                )
                .header(
                    "WWW-Authenticate",
                    // A gen 1 Express puts no comma between the two.
                    &format!(
                        "Digest realm=\"{PASSWORD_REALM}\"{} nonce=\"{nonce}\"",
                        if draft { "" } else { "," }
                    ),
                )
                .build();
                if let Some(cseq) = request.headers.cseq() {
                    refusal.headers.insert("CSeq", cseq.to_string());
                }
                let bytes = if draft {
                    gen1_wire::encode(&request, &refusal, apple.as_deref())
                } else {
                    encode_response(&refusal)
                };
                if stream.write_all(&bytes).await.is_err() {
                    break 'connection;
                }
                continue;
            }
            if unknown_method {
                if refuse_unknown_method(stream, &request, apple.as_deref()).await {
                    continue;
                }
                break 'connection;
            }
            // Process request
            let mut result = session_manager
                .with_session(|session| {
                    crate::receiver::rtsp_handler::handle_request_with_profile(
                        &request,
                        session,
                        config.rsa_private_key.as_ref(),
                        config.raop_profile,
                    )
                })
                .await
                .map_err(|e| ReceiverError::Session(e.to_string()))?;

            persist_session_metadata(session_manager, &request, result.stream_params.as_ref())
                .await?;
            if !draft {
                add_apple_response(&request, &mut result.response, stream, config)?;
            }

            // Handle parameter updates
            process_parameter_updates(&result.parameter_updates, session_manager, event_tx).await;

            // Handle port allocation for SETUP
            if let Some(ports_req) = result.allocated_ports {
                handle_setup_ports(
                    &ports_req,
                    &request,
                    &mut result,
                    session_manager,
                    addr,
                    local_addr,
                    config.raop_profile,
                )
                .await?;
            }

            if request.method == crate::protocol::rtsp::Method::Flush
                && result.response.is_success()
            {
                owner.flush(connection).await;
            }

            process_playback_transition(
                session_manager,
                event_tx,
                owner,
                connection,
                &mut result,
                config.raop_profile,
                &request,
            )
            .await?;
            // A gen 1 answers RECORD only once its clock exchange has worked.
            if draft
                && request.method == crate::protocol::rtsp::Method::Record
                && result.response.is_success()
                && let Some(synced) = owner.record(connection).await
                && !wait_for_clock(
                    stream,
                    synced,
                    &mut pending,
                    owner,
                    connection,
                    session_manager,
                )
                .await
            {
                break 'connection;
            }
            let response_bytes = if draft {
                gen1_wire::encode(&request, &result.response, apple.as_deref())
            } else {
                encode_response(&result.response)
            };
            tracing::debug!(
                method = ?request.method,
                status = result.response.status.as_u16(),
                "RTSP response ready"
            );
            if stream.write_all(&response_bytes).await.is_err() {
                break;
            }
            if result.response.is_success() {
                session_manager.touch_session().await;
            }

            if result.stop_streaming {
                owner.stop(connection).await;
                break;
            }
        }
    }
    Ok(())
}

/// Hold a reply until the clock runs, however long that takes. False once the
/// connection closes or the session expires first.
async fn wait_for_clock(
    stream: &mut TcpStream,
    mut synced: tokio::sync::watch::Receiver<bool>,
    pending: &mut Vec<u8>,
    owner: &PlaybackOwner,
    connection: u64,
    session_manager: &SessionManager,
) -> bool {
    let mut buffer = [0u8; 512];
    loop {
        tokio::select! {
            ready = synced.wait_for(|ready| *ready) => return ready.is_ok(),
            read = read_rtsp_bytes(stream, &mut buffer, owner, connection, session_manager) => {
                match read {
                    Some(length) if pending.len() < 64 * 1024 => {
                        pending.extend_from_slice(&buffer[..length]);
                    }
                    _ => return false,
                }
            }
        }
    }
}

/// The next buffered request and whether its method is unknown. `Some((None, _))`
/// means more bytes are needed; `None` means the connection must close.
async fn next_request(
    stream: &mut TcpStream,
    draft: bool,
    codec: &mut RtspServerCodec,
    pending: &mut Vec<u8>,
) -> Option<(Option<RtspRequest>, bool)> {
    if draft {
        return match gen1_wire::decode(pending) {
            gen1_wire::Decoded::Request(request) => Some((Some(request), false)),
            gen1_wire::Decoded::UnknownMethod(request) => Some((Some(request), true)),
            gen1_wire::Decoded::Incomplete => Some((None, false)),
            gen1_wire::Decoded::Close => None,
        };
    }
    match codec.decode() {
        Ok(request) => Some((request, false)),
        Err(error) => {
            let _ = stream.write_all(rtsp_decode_error_response(&error)).await;
            None
        }
    }
}

fn draft_apple_response(
    request: &RtspRequest,
    stream: &TcpStream,
    config: &ReceiverConfig,
) -> Result<Result<Option<String>, ()>, ReceiverError> {
    Ok(gen1_wire::apple_response(
        request,
        stream.local_addr()?.ip(),
        config.rsa_private_key.as_ref(),
        config.device_mac.as_ref(),
    ))
}

/// Answer 501 as the device does. False if the reply could not be written.
async fn refuse_unknown_method(
    stream: &mut TcpStream,
    request: &RtspRequest,
    apple: Option<&str>,
) -> bool {
    let refusal = crate::protocol::rtsp::server_codec::ResponseBuilder::error(
        crate::protocol::rtsp::StatusCode::NOT_IMPLEMENTED,
    )
    .build();
    stream
        .write_all(&gen1_wire::encode(request, &refusal, apple))
        .await
        .is_ok()
}

async fn process_playback_transition(
    session_manager: &SessionManager,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    owner: &Arc<PlaybackOwner>,
    connection: u64,
    result: &mut crate::receiver::rtsp_handler::HandleResult,
    profile: crate::receiver::config::RaopReceiverProfile,
    request: &RtspRequest,
) -> Result<(), ReceiverError> {
    // Early clock startup is tied to a successfully allocated SETUP transport,
    // not a method assertion. Its service continues to own the socket at RECORD.
    if profile == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft
        && result.allocated_ports.is_some()
        && result.response.is_success()
    {
        let playback = if session_manager
            .with_session(|session| session.is_gen1_tcp_audio())
            .await
            .map_err(|e| ReceiverError::Session(e.to_string()))?
        {
            let setup = result.raop_tcp.take().ok_or_else(|| {
                ReceiverError::Network("negotiated TCP audio listener is missing".to_string())
            })?;
            start_raop_tcp_playback(session_manager, event_tx, setup).await?
        } else {
            start_raop_playback(session_manager, event_tx, profile).await?
        };
        owner.insert(connection, playback).await;
    }
    if let Some(new_state) = result.new_state {
        if let Some(session_id) = result.response.headers.get("Session") {
            session_manager
                .with_session(|session| session.set_rtsp_session_id(session_id.to_string()))
                .await
                .map_err(|e| ReceiverError::Session(e.to_string()))?;
        }
        let _ = session_manager.update_state(new_state).await;
        apply_session_state(
            session_manager,
            event_tx,
            owner,
            connection,
            new_state,
            request.method == crate::protocol::rtsp::Method::Record,
            result.response.is_success(),
        )
        .await?;
        if result.start_streaming
            && profile == crate::receiver::config::RaopReceiverProfile::Generic
        {
            let playback = start_raop_playback(session_manager, event_tx, profile).await?;
            owner.insert(connection, playback).await;
        }
    }
    Ok(())
}

async fn read_rtsp_bytes(
    stream: &mut TcpStream,
    buf: &mut [u8],
    owner: &PlaybackOwner,
    connection: u64,
    session_manager: &SessionManager,
) -> Option<usize> {
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(250), stream.read(buf)).await {
            Err(_) if owner.is_current(connection) => {
                if session_manager.check_timeout().await {
                    tracing::debug!("RAOP session idle or maximum duration expired");
                    return None;
                }
            }
            Err(_) | Ok(Ok(0)) => return None,
            Ok(Ok(n)) => return Some(n),
            Ok(Err(error)) => {
                tracing::error!(%error, "RTSP read error");
                return None;
            }
        }
    }
}

fn rtsp_decode_error_response(
    error: &crate::protocol::rtsp::server_codec::ParseError,
) -> &'static [u8] {
    if matches!(
        error,
        crate::protocol::rtsp::server_codec::ParseError::BodyTooLarge { .. }
    ) {
        b"RTSP/1.0 413 Request Entity Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    } else {
        b"RTSP/1.0 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    }
}

async fn process_parameter_updates(
    updates: &[ParameterUpdate],
    session_manager: &SessionManager,
    event_tx: &broadcast::Sender<ReceiverEvent>,
) {
    for update in updates {
        match update {
            ParameterUpdate::Volume(vol_update) => {
                // Update session volume
                let vol_db = vol_update.db;
                session_manager.set_volume(vol_db).await;

                let _ = event_tx.send(ReceiverEvent::VolumeChanged {
                    db: vol_db,
                    linear: vol_update.linear,
                    muted: vol_update.muted,
                });
            }
            ParameterUpdate::Metadata(metadata) => {
                let _ = session_manager
                    .with_session(|session| session.set_metadata(metadata.clone()))
                    .await;
                let _ = event_tx.send(ReceiverEvent::MetadataUpdated(metadata.clone()));
            }
            ParameterUpdate::Progress(progress) => {
                let _ = session_manager
                    .with_session(|session| session.set_progress(*progress))
                    .await;
                let _ = event_tx.send(ReceiverEvent::ProgressUpdated(*progress));
            }
            ParameterUpdate::Artwork(artwork) => {
                let _ = session_manager
                    .with_session(|session| session.set_artwork(artwork.clone()))
                    .await;
                let _ = event_tx.send(ReceiverEvent::ArtworkUpdated(artwork.clone()));
            }
            ParameterUpdate::Unknown(_) => {}
        }
    }
}

async fn persist_session_metadata(
    session_manager: &SessionManager,
    request: &crate::protocol::rtsp::RtspRequest,
    params: Option<&crate::receiver::session::StreamParameters>,
) -> Result<(), ReceiverError> {
    // ANNOUNCE contains the negotiated codec and the session's decrypted AES material.
    if let Some(params) = params {
        session_manager
            .with_session(|session| session.set_stream_params(params.clone()))
            .await
            .map_err(|e| ReceiverError::Session(e.to_string()))?;
    }
    // Preserve the playback epoch for transport ordering and resume.
    if matches!(
        request.method,
        crate::protocol::rtsp::Method::Record | crate::protocol::rtsp::Method::Flush
    ) {
        if let Some((seq, timestamp)) = request.headers.get("RTP-Info").and_then(parse_rtp_info) {
            session_manager
                .with_session(|session| session.set_rtp_info(seq, timestamp))
                .await
                .map_err(|e| ReceiverError::Session(e.to_string()))?;
        }
    }
    Ok(())
}

async fn start_raop_playback(
    session_manager: &SessionManager,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    profile: crate::receiver::config::RaopReceiverProfile,
) -> Result<RaopPlayback, ReceiverError> {
    let params = session_manager
        .with_session(|session| session.stream_params().cloned())
        .await
        .map_err(|e| ReceiverError::Session(e.to_string()))?
        .ok_or_else(|| ReceiverError::Session("RECORD before ANNOUNCE".to_string()))?;
    let sockets = session_manager
        .get_sockets()
        .ok_or_else(|| ReceiverError::Network("UDP sockets missing".to_string()))?;
    let sockets = sockets.lock().await;
    let allocated = sockets
        .as_ref()
        .ok_or_else(|| ReceiverError::Network("UDP sockets are not allocated".to_string()))?;
    let clock_peer =
        if profile == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft {
            session_manager
                .with_session(|session| {
                    session.sockets().and_then(|sockets| {
                        Some(std::net::SocketAddr::new(
                            sockets.client_addr?.ip(),
                            sockets.client_timing_port?,
                        ))
                    })
                })
                .await
                .map_err(|e| ReceiverError::Session(e.to_string()))?
        } else {
            None
        };
    // Where the sender listens for resend requests, as it said in SETUP. Its
    // first sync may come a second or more later.
    let control_peer = session_manager
        .with_session(|session| {
            session.sockets().and_then(|sockets| {
                Some(std::net::SocketAddr::new(
                    sockets.client_addr?.ip(),
                    sockets.client_control_port?,
                ))
            })
        })
        .await
        .map_err(|e| ReceiverError::Session(e.to_string()))?;
    Ok(RaopPlayback::start(
        allocated.audio.clone(),
        allocated.control.clone(),
        allocated.timing.clone(),
        params,
        event_tx.clone(),
        clock_peer,
        control_peer,
    ))
}

async fn start_raop_tcp_playback(
    session_manager: &SessionManager,
    event_tx: &broadcast::Sender<ReceiverEvent>,
    setup: crate::receiver::raop_tcp::RaopTcpSetup,
) -> Result<RaopPlayback, ReceiverError> {
    let params = session_manager
        .with_session(|session| session.stream_params().cloned())
        .await
        .map_err(|e| ReceiverError::Session(e.to_string()))?
        .ok_or_else(|| ReceiverError::Session("SETUP before ANNOUNCE".to_string()))?;
    RaopPlayback::start_tcp(setup, params, event_tx.clone())
        .map_err(|error| ReceiverError::Network(error.to_string()))
}

fn parse_rtp_info(value: &str) -> Option<(u16, u32)> {
    let mut sequence = None;
    let mut timestamp = None;
    for part in value.split(';') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        match name {
            "seq" => sequence = value.parse().ok(),
            "rtptime" => timestamp = value.parse().ok(),
            _ => {}
        }
    }
    Some((sequence?, timestamp?))
}

async fn handle_setup_ports(
    ports_req: &crate::receiver::rtsp_handler::AllocatedPorts,
    request: &RtspRequest,
    result: &mut crate::receiver::rtsp_handler::HandleResult,
    session_manager: &SessionManager,
    addr: SocketAddr,
    local_addr: SocketAddr,
    profile: crate::receiver::config::RaopReceiverProfile,
) -> Result<(), ReceiverError> {
    if profile == crate::receiver::config::RaopReceiverProfile::AirPortExpressGen1Draft
        && request
            .headers
            .get("Transport")
            .is_some_and(crate::receiver::raop_tcp::is_explicit_transport)
    {
        let record = session_manager
            .with_session(|session| session.raop_record_receiver())
            .await
            .map_err(|error| ReceiverError::Session(error.to_string()))?;
        let setup = crate::receiver::raop_tcp::bind(local_addr, addr, record).await?;
        let server_port = setup.server_port()?;
        let control_port = setup.control_port()?;
        let timing_port = setup.timing_port()?;
        session_manager
            .with_session(|session| {
                session.set_gen1_tcp_audio(true);
                session.set_sockets(crate::receiver::session::SessionSockets {
                    audio_port: server_port,
                    control_port,
                    timing_port,
                    client_control_port: ports_req.client_control_port,
                    client_timing_port: ports_req.client_timing_port,
                    client_addr: Some(addr),
                });
            })
            .await
            .map_err(|error| ReceiverError::Session(error.to_string()))?;
        // server_port is the separate TCP audio listener. control/timing are
        // UDP receiver ports, not channels multiplexed onto the RTSP socket.
        result.response.headers.insert(
            "Transport".to_string(),
            format!(
                "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record;server_port={server_port};\
                 control_port={control_port};timing_port={timing_port}"
            ),
        );
        result.raop_tcp = Some(setup);
        return Ok(());
    }

    let response = &mut result.response;
    let (audio_port, control_port, timing_port) = session_manager
        .allocate_sockets()
        .await
        .map_err(|e| ReceiverError::Network(e.to_string()))?;

    // Store sockets and client info in session
    let _ = session_manager
        .with_session(|session| {
            session.set_sockets(crate::receiver::session::SessionSockets {
                audio_port,
                control_port,
                timing_port,
                client_control_port: ports_req.client_control_port,
                client_timing_port: ports_req.client_timing_port,
                client_addr: Some(addr),
            });
        })
        .await;

    // Update Transport header in response
    if let Some(transport_str) = request.headers.get("Transport") {
        if let Ok(transport) = TransportHeader::parse(transport_str) {
            let new_header = transport.to_response_header(audio_port, control_port, timing_port);
            response.headers.insert("Transport".to_string(), new_header);
        }
    }
    Ok(())
}

/// Receiver errors
#[derive(Debug, thiserror::Error)]
pub enum ReceiverError {
    /// Receiver already running
    #[error("Receiver already running")]
    AlreadyRunning,

    /// Advertisement error
    #[error("Advertisement error: {0}")]
    Advertisement(String),

    /// Network error
    #[error("Network error: {0}")]
    Network(String),

    /// Session error
    #[error("Session error: {0}")]
    Session(String),

    /// Audio error
    #[error("Audio error: {0}")]
    Audio(String),

    /// IO error
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod response_tests {
    use std::net::IpAddr;

    use base64::Engine as _;

    use super::apple_response_for_header;
    use crate::protocol::crypto::RaopRsaPrivateKey;
    use crate::protocol::raop::CHALLENGE_SIZE;

    #[test]
    fn challenge_response_is_verifiable_with_configured_identity() {
        let private = RaopRsaPrivateKey::generate().expect("receiver key");
        let nonce = [0xabu8; CHALLENGE_SIZE];
        let challenge = crate::protocol::raop::encode_challenge(&nonce);
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let mac = [0x02, 0, 0, 0, 0, 1];
        let response = apple_response_for_header(&challenge, ip, Some(&private), Some(&mac))
            .expect("sign challenge")
            .expect("response for configured RSA receiver");
        let signature = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(response)
            .expect("response encoding");
        let message = crate::protocol::raop::build_response_message(&nonce, &ip, &mac);
        private
            .public_key()
            .verify(rsa::Pkcs1v15Sign::new_unprefixed(), &message, &signature)
            .expect("genuine signature must verify");

        let padded = format!("{challenge}==");
        assert!(
            apple_response_for_header(&padded, ip, Some(&private), Some(&mac)).is_ok(),
            "padded challenge should be accepted"
        );
        let short = crate::protocol::raop::encode_challenge(&[0u8; CHALLENGE_SIZE - 1]);
        assert!(apple_response_for_header(&short, ip, Some(&private), Some(&mac)).is_err());
        assert!(apple_response_for_header("!", ip, Some(&private), Some(&mac)).is_err());
        assert!(
            apple_response_for_header("no-private-key", ip, None, Some(&mac))
                .expect("unconfigured RSA receiver")
                .is_none(),
            "an unencrypted receiver must not invent a signed response"
        );
    }
}
