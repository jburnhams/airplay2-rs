//! Connection manager for `AirPlay` devices
#![allow(dead_code, reason = "Reserved for future use")]

use std::fmt::Write;
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::{Mutex, RwLock, broadcast};

use super::state::{ConnectionEvent, ConnectionState, ConnectionStats, DisconnectReason};
use crate::audio::AudioCodec;
use crate::error::AirPlayError;
use crate::net::{AsyncReadExt, AsyncWriteExt, Runtime, TcpStream};
use crate::protocol::pairing::storage::StorageError;
use crate::protocol::pairing::{
    AuthSetup, PairSetup, PairVerify, PairingKeys, PairingStepResult, PairingStorage, SessionKeys,
};
use crate::protocol::ptp::{PtpHandlerConfig, PtpRole, SharedPtpClock, create_shared_clock};
use crate::protocol::rtsp::{Method, RtspCodec, RtspRequest, RtspResponse, RtspSession};
use crate::types::{AirPlayConfig, AirPlayDevice, TimingProtocol};

/// `JoinHandle` wrapper that automatically aborts its task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Connection manager handles device connections
pub struct ConnectionManager {
    /// Configuration
    config: AirPlayConfig,
    /// Current state
    state: RwLock<ConnectionState>,
    /// Connected device info
    device: RwLock<Option<AirPlayDevice>>,
    /// TCP connection
    stream: Mutex<Option<TcpStream>>,
    /// UDP sockets (audio, control, timing)
    sockets: Mutex<Option<UdpSockets>>,
    /// RTSP session
    rtsp_session: Mutex<Option<RtspSession>>,
    /// RTSP codec
    rtsp_codec: Mutex<RtspCodec>,
    /// Session keys (after pairing)
    session_keys: Mutex<Option<SessionKeys>>,
    /// Secure session (HAP encryption)
    secure_session: Mutex<Option<crate::net::secure::HapSecureSession>>,
    /// Buffer for decrypted data
    decrypted_buffer: Mutex<Vec<u8>>,
    /// Connection statistics
    stats: RwLock<ConnectionStats>,
    /// Event sender
    event_tx: broadcast::Sender<ConnectionEvent>,
    /// Pairing storage
    pairing_storage: Mutex<Option<Box<dyn PairingStorage>>>,
    /// Shared PTP clock state (available after PTP timing is started)
    ptp_clock: Mutex<Option<SharedPtpClock>>,
    /// Shutdown signal sender for PTP handler task
    ptp_shutdown_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    /// Whether PTP timing is active for the current session
    ptp_active: RwLock<bool>,
    /// Device's PTP clock ID (from SETUP Step 1 timingPeerInfo.ClockID)
    device_clock_id: Mutex<Option<u64>>,
    ntp_offset: std::sync::atomic::AtomicI64,
    /// Whether a RECORD request was sent but its response hasn't been consumed yet.
    /// This happens when RECORD times out during `connect()`. The deferred response
    /// must be consumed before sending the next RTSP command.
    pending_record_response: Mutex<bool>,
    /// Counter for Time Announce packets to avoid log spam
    time_announce_count: std::sync::atomic::AtomicU64,
    /// Whether RTSP RECORD has already been accepted in the current session.
    /// Sending a second RECORD without TEARDOWN can crash `AirPort` Express `AirTunes`.
    is_recording: std::sync::atomic::AtomicBool,
    /// Persistent RTP stream position `(sequence, timestamp, nonce_counter)` across
    /// back-to-back tracks on the same warm session.
    rtp_position: Mutex<(u16, u32, u64)>,
    /// Internal drop packets list for testing Retransmissions
    #[doc(hidden)]
    pub drop_packets_for_test: Mutex<Vec<u16>>,
    /// Event channel drain task (keeps `HomePod` event TCP connection alive)
    event_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// `AirPlay` 2 NTP timing responder task (`0x80 0xD2 -> 0x80 0xD3`)
    ntp_timing_task: Mutex<Option<AbortOnDrop>>,
    /// TCP stream for buffered audio (`AirPlay` 2 type=103)
    audio_tcp_stream: Mutex<Option<TcpStream>>,
    /// Optional shared `groupUUID` for multi-room sessions
    group_uuid: Option<String>,
    /// Optional shared PTP master `(clock_id, clock, slave_registration_tx)` for multi-room
    shared_ptp: Option<(
        u64,
        SharedPtpClock,
        tokio::sync::mpsc::UnboundedSender<(std::net::SocketAddr, std::net::SocketAddr)>,
    )>,
    /// Parsed `AirPlay` 2 receiver audio capabilities from `GET /info` + mDNS
    receiver_capabilities: RwLock<Option<crate::types::ReceiverAudioCapabilities>>,
    /// Concrete negotiated stream parameters from `SETUP Step 2`
    negotiated_params: RwLock<Option<crate::types::NegotiatedStreamParams>>,
}

/// UDP sockets for streaming
pub(crate) struct UdpSockets {
    pub(crate) audio: UdpSocket,
    pub(crate) control: std::sync::Arc<tokio::net::UdpSocket>,
    pub(crate) timing: std::sync::Arc<UdpSocket>,
    #[allow(dead_code, reason = "Fields kept for debugging visibility")]
    pub(crate) server_audio_port: u16,
    #[allow(dead_code, reason = "Fields kept for debugging visibility")]
    pub(crate) server_control_port: u16,
    #[allow(dead_code, reason = "Fields kept for debugging visibility")]
    pub(crate) server_timing_port: u16,
}

impl ConnectionManager {
    /// Create a new connection manager
    #[must_use]
    pub fn new(config: AirPlayConfig) -> Self {
        let (event_tx, _) = broadcast::channel(100);

        Self {
            config,
            state: RwLock::new(ConnectionState::Disconnected),
            device: RwLock::new(None),
            stream: Mutex::new(None),
            sockets: Mutex::new(None),
            rtsp_session: Mutex::new(None),
            rtsp_codec: Mutex::new(RtspCodec::new()),
            session_keys: Mutex::new(None),
            secure_session: Mutex::new(None),
            decrypted_buffer: Mutex::new(Vec::new()),
            stats: RwLock::new(ConnectionStats::default()),
            event_tx,
            pairing_storage: Mutex::new(None),
            ptp_clock: Mutex::new(None),
            ptp_shutdown_tx: Mutex::new(None),
            ptp_active: RwLock::new(false),
            device_clock_id: Mutex::new(None),
            ntp_offset: std::sync::atomic::AtomicI64::new(0),
            pending_record_response: Mutex::new(false),
            time_announce_count: std::sync::atomic::AtomicU64::new(0),
            is_recording: std::sync::atomic::AtomicBool::new(false),
            rtp_position: Mutex::new((0, 0, 0)),
            drop_packets_for_test: Mutex::new(Vec::new()),
            event_task: Mutex::new(None),
            ntp_timing_task: Mutex::new(None),
            audio_tcp_stream: Mutex::new(None),
            group_uuid: None,
            shared_ptp: None,
            receiver_capabilities: RwLock::new(None),
            negotiated_params: RwLock::new(None),
        }
    }

    /// Return the parsed `AirPlay` 2 receiver audio capabilities (from `GET /info` + mDNS).
    pub async fn receiver_capabilities(&self) -> Option<crate::types::ReceiverAudioCapabilities> {
        self.receiver_capabilities.read().await.clone()
    }

    /// Return the concrete negotiated stream parameters from `SETUP Step 2`.
    pub async fn negotiated_params(&self) -> Option<crate::types::NegotiatedStreamParams> {
        *self.negotiated_params.read().await
    }

    /// Set a shared `groupUUID` for multi-room playback
    #[must_use]
    pub fn with_group_uuid(mut self, group_uuid: impl Into<String>) -> Self {
        self.group_uuid = Some(group_uuid.into());
        self
    }

    /// Attach a shared PTP master clock and slave registration channel for multi-room playback.
    /// When set, this connection registers its peer with the shared master instead of binding
    /// its own PTP ports 319/320.
    #[must_use]
    pub fn with_shared_ptp(
        mut self,
        clock_id: u64,
        clock: SharedPtpClock,
        slave_tx: tokio::sync::mpsc::UnboundedSender<(std::net::SocketAddr, std::net::SocketAddr)>,
    ) -> Self {
        self.shared_ptp = Some((clock_id, clock, slave_tx));
        self
    }

    /// Set pairing storage for persistent pairing
    #[must_use]
    pub fn with_pairing_storage(mut self, storage: Box<dyn PairingStorage>) -> Self {
        self.pairing_storage = Mutex::new(Some(storage));
        self
    }

    /// Test helper to set UDP sockets
    #[cfg(test)]
    pub(crate) async fn set_sockets_for_test(&self, sockets: UdpSockets) {
        *self.sockets.lock().await = Some(sockets);
    }

    /// Get current connection state
    pub async fn state(&self) -> ConnectionState {
        *self.state.read().await
    }

    /// Get connected device
    pub async fn device(&self) -> Option<AirPlayDevice> {
        self.device.read().await.clone()
    }

    /// Get connection statistics
    pub async fn stats(&self) -> ConnectionStats {
        self.stats.read().await.clone()
    }

    /// Get the session encryption key for audio (raw shared secret)
    pub async fn encryption_key(&self) -> Option<[u8; 32]> {
        self.session_keys
            .lock()
            .await
            .as_ref()
            .map(|k| k.raw_shared_secret)
    }

    /// Connect to a device
    ///
    /// # Errors
    ///
    /// Returns error if connection or pairing fails
    pub async fn connect(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        // Check if already connected
        let current_state = *self.state.read().await;
        if current_state.is_active() {
            return Err(AirPlayError::InvalidState {
                message: "Already connected or connecting".to_string(),
                current_state: format!("{current_state:?}"),
            });
        }

        self.set_state(ConnectionState::Connecting).await;
        *self.device.write().await = Some(device.clone());

        // Attempt connection with timeout
        let result = Runtime::timeout(
            self.config.connection_timeout,
            self.connect_internal(device),
        )
        .await;

        match result {
            Ok(Ok(())) => {
                self.set_state(ConnectionState::Connected).await;
                self.send_event(ConnectionEvent::Connected {
                    device: device.clone(),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                self.ntp_timing_task.lock().await.take();
                self.set_state(ConnectionState::Failed).await;
                self.send_event(ConnectionEvent::Error {
                    message: e.to_string(),
                    recoverable: e.is_recoverable(),
                });
                Err(e)
            }
            Err(_) => {
                self.ntp_timing_task.lock().await.take();
                self.set_state(ConnectionState::Failed).await;
                Err(AirPlayError::ConnectionTimeout {
                    duration: self.config.connection_timeout,
                })
            }
        }
    }

    /// Internal connection logic
    async fn connect_internal(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        // 1. Establish TCP connection
        let addr = device.socket_addr(device.port);
        tracing::debug!("Connecting to {}", addr);

        let stream =
            TcpStream::connect(addr)
                .await
                .map_err(|e| AirPlayError::ConnectionFailed {
                    device_name: device.name.clone(),
                    message: e.to_string(),
                    source: Some(Box::new(e)),
                })?;

        *self.stream.lock().await = Some(stream);
        *self.secure_session.lock().await = None;
        *self.session_keys.lock().await = None;
        *self.device_clock_id.lock().await = None;
        self.time_announce_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.is_recording
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self.rtp_position.lock().await = (0, 0, 0);
        self.ntp_timing_task.lock().await.take();

        // 2. Initialize RTSP session
        let rtsp_session = RtspSession::new(&device.address().to_string(), device.port);
        *self.rtsp_session.lock().await = Some(rtsp_session);

        // 3. Perform OPTIONS exchange
        self.set_state(ConnectionState::SettingUp).await;
        self.send_options().await?;

        // 3.5. Try GET /info to check connectivity/auth state
        tracing::debug!("Sending GET /info...");
        let mut manufacturer = String::new();
        match self.send_get_command("/info").await {
            Ok(body) => {
                if let Ok(plist) = crate::protocol::plist::decode(&body) {
                    tracing::debug!("GET /info success. Parsed plist: {:#?}", plist);
                    let parsed_caps = crate::types::ReceiverAudioCapabilities::from_info_plist(
                        &plist,
                        &device.capabilities,
                    );
                    *self.receiver_capabilities.write().await = Some(parsed_caps);
                    if let Some(m) = plist
                        .as_dict()
                        .and_then(|d| d.get("manufacturer"))
                        .and_then(|v| v.as_str())
                    {
                        manufacturer = m.to_string();
                    }
                } else {
                    tracing::debug!("GET /info success (binary): {} bytes", body.len());
                }
            }
            Err(e) => tracing::warn!("GET /info failed: {}", e),
        }

        // 4. Authenticate if required
        self.set_state(ConnectionState::Authenticating).await;

        // 4.1 Perform Auth-Setup (MFi handshake) only when needed.
        // Apple devices (AirPort Express, HomePod) do not require /auth-setup before
        // /pair-setup or /pair-verify, and skipping it saves ~480ms per connection.
        // Non-Apple devices (e.g. Sonos) may return 403 on /pair-setup without it.
        if manufacturer == "OpenAirplay" || manufacturer == "Apple Inc." {
            tracing::debug!("Skipping Auth-Setup for {} device", manufacturer);
        } else {
            match self.auth_setup().await {
                Ok(()) => tracing::info!("Auth-Setup succeeded"),
                Err(e) => {
                    tracing::warn!(
                        "Auth-Setup failed (might be optional for some devices): {}",
                        e
                    );
                }
            }
        }

        if let Err(auth_err) = self.authenticate(device).await {
            if manufacturer == "Apple Inc." {
                tracing::debug!(
                    "Authentication failed without Auth-Setup ({}); retrying with Auth-Setup",
                    auth_err
                );
                let _ = self.auth_setup().await;
                self.authenticate(device).await?;
            } else {
                return Err(auth_err);
            }
        }

        // 5. Setup RTSP session
        self.set_state(ConnectionState::SettingUp).await;

        self.setup_session().await?;

        Ok(())
    }

    /// Remove pairing for a device
    ///
    /// # Errors
    ///
    /// Returns error if removal fails
    pub async fn remove_pairing(&self, device_id: &str) -> Result<(), AirPlayError> {
        if let Some(ref mut storage) = *self.pairing_storage.lock().await {
            storage.remove(device_id).await.map_err(|e| match e {
                StorageError::Io(err) => AirPlayError::IoError {
                    message: format!("Failed to remove pairing: {err}"),
                    source: Some(Box::new(err)),
                },
                StorageError::Serialization(msg) => AirPlayError::InternalError {
                    message: format!("Storage serialization error: {msg}"),
                },
                StorageError::NotAvailable => AirPlayError::InternalError {
                    message: "Storage not available".to_string(),
                },
                StorageError::Encryption(msg) => AirPlayError::InternalError {
                    message: format!("Storage encryption error: {msg}"),
                },
            })?;
        }
        Ok(())
    }

    /// Send RTSP OPTIONS and process response
    async fn send_options(&self) -> Result<(), AirPlayError> {
        let request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            session.options_request()
        };

        let response = self.send_rtsp_request(&request).await?;

        {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "RTSP session closed during OPTIONS request".to_string(),
                    current_state: "Disconnected".to_string(),
                })?;

            session
                .process_response(Method::Options, &response)
                .map_err(|e| AirPlayError::RtspError {
                    message: e,
                    status_code: Some(response.status.as_u16()),
                })?;
        }

        Ok(())
    }

    /// Perform Auth-Setup handshake
    async fn auth_setup(&self) -> Result<(), AirPlayError> {
        let auth = AuthSetup::new();
        let body = auth.start();

        tracing::debug!("Sending POST /auth-setup...");
        let response = self
            .send_post_command(
                "/auth-setup",
                Some(body),
                Some("application/octet-stream".to_string()),
            )
            .await
            .map_err(|e| {
                // Some devices might not support/require auth-setup, or return 404 if not needed
                // But usually AirPlay 2 devices do.
                tracing::warn!("Auth-Setup failed: {}", e);
                e
            })?;

        tracing::debug!("Received Auth-Setup response: {} bytes", response.len());

        auth.process_response(&response)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: format!("Auth-Setup response invalid: {e}"),
                recoverable: false,
            })?;

        tracing::info!("Auth-Setup completed successfully.");
        Ok(())
    }

    /// Authenticate with the device
    async fn authenticate(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        // 1. Check if we have stored keys (prioritize existing pairing)
        if self.try_stored_keys(device).await.is_ok() {
            return Ok(());
        }

        // 2. Try configured PIN if available (prioritize user config over brute force)
        if let Some(ref pin) = self.config.pin {
            return self.try_configured_pin(device, pin).await;
        }

        // 3. Try Transient Pairing (most common for HomePods / AirPort Express)
        if self.try_transient_pairing().await.is_ok() {
            return Ok(());
        }

        // 4. Try various credentials for SRP Pairing
        self.try_brute_force_pairing(device).await
    }

    async fn try_transient_pairing(&self) -> Result<(), ()> {
        tracing::info!("Attempting Transient Pairing...");
        match self.transient_pair().await {
            Ok(session_keys) => {
                tracing::info!("Transient Pairing successful");
                *self.secure_session.lock().await =
                    Some(crate::net::secure::HapSecureSession::new(
                        &session_keys.encrypt_key,
                        &session_keys.decrypt_key,
                    ));
                *self.session_keys.lock().await = Some(session_keys);
                Ok(())
            }
            Err(e) => {
                if let AirPlayError::AuthenticationFailed { message, .. } = &e {
                    tracing::debug!("Transient Pairing failed: {}", message);
                } else {
                    tracing::warn!("Transient Pairing failed: {}", e);
                }
                Err(())
            }
        }
    }

    async fn try_stored_keys(&self, device: &AirPlayDevice) -> Result<(), ()> {
        if let Some(ref storage) = *self.pairing_storage.lock().await {
            if let Some(keys) = storage.load(&device.id).await {
                match self.pair_verify(device, &keys).await {
                    Ok(session_keys) => {
                        tracing::info!("Pair-Verify successful (using stored keys)");
                        *self.secure_session.lock().await =
                            Some(crate::net::secure::HapSecureSession::new(
                                &session_keys.encrypt_key,
                                &session_keys.decrypt_key,
                            ));
                        *self.session_keys.lock().await = Some(session_keys);
                        return Ok(());
                    }
                    Err(e) => {
                        tracing::warn!("Pair-Verify failed, trying PIN: {}", e);
                    }
                }
            }
        }
        Err(())
    }

    async fn try_configured_pin(
        &self,
        device: &AirPlayDevice,
        pin: &str,
    ) -> Result<(), AirPlayError> {
        tracing::info!("Attempting SRP Pairing with configured PIN: '{}'...", pin);
        let usernames = ["Pair-Setup", "AirPlay", "admin"];

        for user in usernames {
            if let Ok((session_keys, pairing_keys)) = self.pair_setup(user, pin).await {
                self.handle_pairing_success(device, session_keys, pairing_keys)
                    .await;
                return Ok(());
            }
        }
        Err(AirPlayError::AuthenticationFailed {
            message: "Authentication failed with configured PIN".to_string(),
            recoverable: false,
        })
    }

    async fn try_brute_force_pairing(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        let credentials = [
            ("Pair-Setup", "3939"),
            ("Pair-Setup", "0000"),
            ("Pair-Setup", "1111"),
            ("Pair-Setup", "1234"),
            ("3939", "3939"),
            ("admin", "3939"),
            ("AirPlay", "3939"),
            ("Pair-Setup", ""),
        ];

        for (user, pin) in credentials {
            tracing::info!("Attempting SRP Pairing: User='{}', PIN='{}'...", user, pin);
            match self.pair_setup(user, pin).await {
                Ok((session_keys, pairing_keys)) => {
                    self.handle_pairing_success(device, session_keys, pairing_keys)
                        .await;
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!("SRP Pairing failed: {}", e);
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }

        Err(AirPlayError::AuthenticationFailed {
            message: "All pairing methods failed".to_string(),
            recoverable: false,
        })
    }

    async fn handle_pairing_success(
        &self,
        device: &AirPlayDevice,
        session_keys: SessionKeys,
        pairing_keys: Option<PairingKeys>,
    ) {
        tracing::info!("SRP Pairing successful");
        *self.secure_session.lock().await = Some(crate::net::secure::HapSecureSession::new(
            &session_keys.encrypt_key,
            &session_keys.decrypt_key,
        ));
        *self.session_keys.lock().await = Some(session_keys);

        if let (Some(ref mut storage), Some(keys)) =
            (self.pairing_storage.lock().await.as_mut(), pairing_keys)
        {
            let _ = storage.save(&device.id, &keys).await;
        }
    }

    /// Perform Pair-Setup with PIN (SRP)
    async fn pair_setup(
        &self,
        username: &str,
        pin: &str,
    ) -> Result<(SessionKeys, Option<PairingKeys>), AirPlayError> {
        let mut pairing = PairSetup::new();
        pairing.set_username(username);
        pairing.set_pin(pin);

        // If PIN is "3939", assume transient mode (for AirPort Express 2)
        // Note: For persistent pairing test, we disable this override.
        // In a real app, this logic needs to be smarter (maybe try both?)
        // if pin == "3939" {
        // pairing.set_transient(true);
        // }

        // M1: Start pairing
        let m1 = pairing
            .start()
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        tracing::debug!("Starting Pair-Setup (SRP)...");
        let m2 = self.send_pairing_data(&m1, "/pair-setup").await?;

        // M2 -> M3
        let result = pairing
            .process_m2(&m2)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        let PairingStepResult::SendData(m3) = result else {
            return Err(AirPlayError::AuthenticationFailed {
                message: "Unexpected pairing state after M2".to_string(),
                recoverable: false,
            });
        };

        tracing::debug!("Sending M3...");
        let m4 = self.send_pairing_data(&m3, "/pair-setup").await?;

        // M4 -> M5 (or Complete if transient)
        let result = pairing
            .process_m4(&m4)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        if let PairingStepResult::Complete(keys) = result {
            tracing::info!("Pairing completed early (Transient Mode)");
            return Ok((keys, None));
        }

        let PairingStepResult::SendData(m5) = result else {
            return Err(AirPlayError::AuthenticationFailed {
                message: "Unexpected pairing state after M4".to_string(),
                recoverable: false,
            });
        };

        tracing::debug!("Sending M5...");
        let m6 = self.send_pairing_data(&m5, "/pair-setup").await?;

        // M6 -> Complete
        let result = pairing
            .process_m6(&m6)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        match result {
            PairingStepResult::Complete(keys) => {
                // Construct pairing keys if we have device public key
                let pairing_keys = if let Some(device_pk) = pairing.device_public_key() {
                    let mut device_public_key = [0u8; 32];
                    if device_pk.len() == 32 {
                        device_public_key.copy_from_slice(device_pk);
                        Some(PairingKeys {
                            identifier: b"airplay2-rs".to_vec(),
                            secret_key: pairing.our_secret_key(),
                            public_key: pairing.our_public_key(),
                            device_public_key,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                Ok((keys, pairing_keys))
            }
            _ => Err(AirPlayError::AuthenticationFailed {
                message: "Pairing did not complete".to_string(),
                recoverable: false,
            }),
        }
    }

    /// Perform transient pairing using SRP (Pair-Setup with transient flag)
    async fn transient_pair(&self) -> Result<SessionKeys, AirPlayError> {
        let mut pairing = PairSetup::new();
        pairing.set_transient(true);
        pairing.set_pin("3939");
        pairing.set_username("Pair-Setup");

        // M1: Start pairing
        let m1 = pairing
            .start()
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        tracing::debug!("Starting Transient Pairing (SRP+Transient)...");
        let m2 = self.send_pairing_data(&m1, "/pair-setup").await?;
        tracing::debug!("Received M2 ({} bytes)", m2.len());

        // M2 -> M3
        let result = pairing
            .process_m2(&m2)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        let PairingStepResult::SendData(m3) = result else {
            return Err(AirPlayError::AuthenticationFailed {
                message: "Unexpected pairing state after M2".to_string(),
                recoverable: false,
            });
        };

        tracing::debug!("Sending M3...");
        let m4 = self.send_pairing_data(&m3, "/pair-setup").await?;
        tracing::debug!("Received M4 ({} bytes)", m4.len());

        // M4 -> Complete (since transient=true)
        let result = pairing
            .process_m4(&m4)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        match result {
            PairingStepResult::Complete(keys) => {
                tracing::info!("Transient Pairing completed (SRP M4)");
                Ok(keys)
            }
            PairingStepResult::SendData(_) => Err(AirPlayError::AuthenticationFailed {
                message: "Unexpected continuation after M4 in transient mode".to_string(),
                recoverable: false,
            }),
            _ => Err(AirPlayError::AuthenticationFailed {
                message: "Pairing did not complete".to_string(),
                recoverable: false,
            }),
        }
    }

    /// Perform Pair-Verify with stored keys
    async fn pair_verify(
        &self,
        _device: &AirPlayDevice,
        keys: &PairingKeys,
    ) -> Result<SessionKeys, AirPlayError> {
        let mut pairing = PairVerify::new(keys.clone(), &keys.device_public_key).map_err(|e| {
            AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            }
        })?;

        // M1: Start verification
        let m1 = pairing
            .start()
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        let m2 = self.send_pairing_data(&m1, "/pair-verify").await?;

        // M2 -> M3
        let result = pairing
            .process_m2(&m2)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        let PairingStepResult::SendData(m3) = result else {
            return Err(AirPlayError::AuthenticationFailed {
                message: "Unexpected pairing state".to_string(),
                recoverable: false,
            });
        };

        let m4 = self.send_pairing_data(&m3, "/pair-verify").await?;

        // M4 -> Complete
        let result = pairing
            .process_m4(&m4)
            .map_err(|e| AirPlayError::AuthenticationFailed {
                message: e.to_string(),
                recoverable: false,
            })?;

        match result {
            PairingStepResult::Complete(keys) => Ok(keys),
            _ => Err(AirPlayError::AuthenticationFailed {
                message: "Verification did not complete".to_string(),
                recoverable: false,
            }),
        }
    }

    /// Setup RTSP session (`AirPlay` 2 sequence)
    #[allow(
        clippy::too_many_lines,
        reason = "Logic is complex and sequential, hard to split without losing context"
    )]
    async fn setup_session(&self) -> Result<(), AirPlayError> {
        use crate::protocol::plist::DictBuilder;

        // 1. GET /info (Encrypted) - Some devices refresh state and expose full audioFormats here
        tracing::debug!("Performing GET /info (Encrypted)...");
        let info_body = self.send_get_command("/info").await?;
        if let Ok(plist) = crate::protocol::plist::decode(&info_body) {
            let dev_caps = self
                .device
                .read()
                .await
                .as_ref()
                .map(|d| d.capabilities.clone())
                .unwrap_or_default();
            let parsed_caps =
                crate::types::ReceiverAudioCapabilities::from_info_plist(&plist, &dev_caps);
            tracing::info!(
                "Receiver audio capabilities: explicit_formats={}, realtime=0x{:08x}, \
                 buffered=0x{:08x}, supports_24bit={}, supports_buffered={}, supports_ptp={}",
                parsed_caps.has_explicit_audio_formats,
                parsed_caps.realtime_formats,
                parsed_caps.buffered_formats,
                parsed_caps.supports_24bit(),
                parsed_caps.supports_buffered_audio,
                parsed_caps.supports_ptp,
            );
            *self.receiver_capabilities.write().await = Some(parsed_caps);
        }

        // 2. Session Setup (SETUP / with Plist) — only for NTP/AirPlay 1 devices
        let group_uuid = self
            .group_uuid
            .as_deref()
            .unwrap_or("D67B1696-8D3A-A6CF-9ACF-03C837DC68FD");

        // Determine timing protocol based on config and device capabilities
        let use_ptp = self.should_use_ptp().await;
        let timing_protocol_str = if use_ptp { "PTP" } else { "NTP" };
        tracing::info!("Using timing protocol: {}", timing_protocol_str);

        // Generate our PTP clock identity early so it can be included in SETUP
        // timingPeerInfo AND in SETPEERS (required for HomePod to respond to Delay_Req).
        //
        // With SupportsClockPortMatchingOverride=true, the HomePod routes Delay_Resp
        // using the ClockPorts dictionary rather than the source port of the Delay_Req.
        // If our clock ID is absent from ClockPorts, the HomePod silently drops Delay_Resp
        // → the clock never synchronises.  Registering our clock ID in ClockPorts tells
        // the HomePod exactly which port to use when sending Delay_Resp back to us.
        //
        // IMPORTANT: this value must match the clock_id used inside start_ptp_master
        // (passed as a parameter); do NOT re-generate it there.
        let ptp_clock_id: u64 = if let Some((cid, _, _)) = &self.shared_ptp {
            *cid
        } else if use_ptp {
            rand::random()
        } else {
            0
        };

        // Bind the timing socket BEFORE SETUP Step 1 so its ephemeral port is known.
        //
        // Real AirPlay 2 clients register their ephemeral timing port (NOT the standard
        // PTP event port 319) in ClockPorts.  Evidence: HomePod SETUP responses show
        // stale ClockPorts entries with ephemeral ports (e.g. 33063) from previous
        // Apple device sessions.  The HomePod routes Delay_Resp to the port in ClockPorts,
        // so we must register the same socket we will actually receive on.
        //
        // We bind early so that:
        //   1. We know time_port for ClockPorts in SETUP Step 1 (before we send it).
        //   2. The same socket is passed to start_ptp_master for Delay_Req send + Delay_Resp
        //      receive, ensuring the source port of Delay_Req matches the registered port.
        let is_ipv6 = self
            .device
            .read()
            .await
            .as_ref()
            .is_some_and(|d| d.address().is_ipv6());

        let early_time_sock: Option<std::sync::Arc<UdpSocket>> =
            match Self::bind_ephemeral_socket_for(is_ipv6).await {
                Ok(sock) => {
                    tracing::info!(
                        "Timing socket bound to ephemeral port {}",
                        sock.local_addr().map_or(0, |a| a.port())
                    );
                    Some(std::sync::Arc::new(sock))
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to bind timing socket early: {} (will bind later)",
                        e
                    );
                    None
                }
            };
        let early_time_port = early_time_sock
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map_or(0, |a| a.port());

        // For NTP mode, start the AirPlay NTP timing responder (0x80 0xD2 -> 0x80 0xD3)
        // BEFORE SETUP Step 1/2: AirPort Express sends NTP timing requests immediately
        // after SETUP Step 1 and blocks SETUP Step 2 until it receives a timing response.
        if !use_ptp {
            self.ntp_timing_task.lock().await.take();
            if let Some(ref sock) = early_time_sock {
                let ntp_sock = sock.clone();
                let handle = tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    loop {
                        match ntp_sock.recv_from(&mut buf).await {
                            Ok((n, src)) => {
                                tracing::trace!(
                                    "NTP timing sock received {} bytes from {}: {:02X?}",
                                    n,
                                    src,
                                    &buf[..n.min(32)]
                                );
                                if n >= 32 && (buf[1] & 0x7F) == 0x52 {
                                    let now = crate::protocol::rtp::NtpTimestamp::now();
                                    let mut resp = [0u8; 32];
                                    resp[0] = 0x80;
                                    resp[1] = 0xD3;
                                    resp[2] = 0x00;
                                    resp[3] = 0x07;
                                    resp[8..16].copy_from_slice(&buf[24..32]);
                                    resp[16..20].copy_from_slice(&now.seconds.to_be_bytes());
                                    resp[20..24].copy_from_slice(&now.fraction.to_be_bytes());
                                    resp[24..28].copy_from_slice(&now.seconds.to_be_bytes());
                                    resp[28..32].copy_from_slice(&now.fraction.to_be_bytes());
                                    let _ = ntp_sock.send_to(&resp, src).await;
                                }
                            }
                            Err(e) => {
                                tracing::debug!("NTP timing sock recv error: {}", e);
                                break;
                            }
                        }
                    }
                });
                *self.ntp_timing_task.lock().await = Some(AbortOnDrop(handle));
            }
        }

        // 3. Announce (ANNOUNCE / with SDP) — only needed for AAC-ELD (to provide ASC).
        // AirPlay 2 (both PTP and NTP) negotiates format via SETUP plist, not ANNOUNCE SDP.
        let is_aac_eld = matches!(self.config.audio_codec, AudioCodec::AacEld);
        if is_aac_eld {
            tracing::debug!("Performing ANNOUNCE...");
            let use_hires = self.should_use_hires().await;
            let sdp = match self.config.audio_codec {
                AudioCodec::Alac => {
                    let (sr, bit_depth) = if use_hires { (48000, 24) } else { (44100, 16) };
                    format!(
                        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=airplay2-rs\r\nc=IN IP4 \
                         0.0.0.0\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 \
                         AppleLossless\r\na=fmtp:96 352 0 {bit_depth} 40 10 14 2 255 0 0 {sr}\r\n",
                    )
                }
                AudioCodec::Pcm => {
                    let (sr, bit_depth) = if use_hires { (48000, 24) } else { (44100, 16) };
                    format!(
                        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=airplay2-rs\r\nc=IN IP4 \
                         0.0.0.0\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 \
                         L{bit_depth}/{sr}/2\r\na=fmtp:96 352 0 {bit_depth} 40 10 14 2 255 0 0 \
                         {sr}\r\n",
                    )
                }
                AudioCodec::Aac => "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=airplay2-rs\r\nc=IN IP4 \
                                    0.0.0.0\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 \
                                    mpeg4-generic/44100/2\r\na=fmtp:96 \
                                    mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;\
                                    constantDuration=1024\r\n"
                    .to_string(),
                AudioCodec::Opus => {
                    return Err(AirPlayError::InvalidParameter {
                        name: "audio_codec".to_string(),
                        message: "Opus codec not yet supported for SDP generation".to_string(),
                    });
                }
                AudioCodec::AacEld => {
                    // Instantiate encoder to get ASC
                    // Standard ELD: 44100Hz, Stereo
                    let encoder = crate::audio::AacEncoder::new(
                        44100,
                        2,
                        64000,
                        fdk_aac::enc::AudioObjectType::Mpeg4EnhancedLowDelay,
                    )
                    .map_err(|e| AirPlayError::InternalError {
                        message: format!("Failed to initialize AAC-ELD encoder for ASC: {e}"),
                    })?;

                    let asc = encoder
                        .get_asc()
                        .ok_or_else(|| AirPlayError::InternalError {
                            message: "Failed to get ASC from AAC-ELD encoder".to_string(),
                        })?;

                    let frame_len = encoder.get_frame_length().unwrap_or(512);

                    let config_hex = asc.iter().fold(String::new(), |mut output, b| {
                        let _ = write!(output, "{b:02x}");
                        output
                    });

                    format!(
                        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=airplay2-rs\r\nc=IN IP4 \
                         0.0.0.0\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 \
                         mpeg4-generic/44100/2\r\na=fmtp:96 \
                         mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;\
                         config={config_hex};constantDuration={frame_len}\r\n"
                    )
                }
            };

            let announce_req = {
                let mut session_guard = self.rtsp_session.lock().await;
                let session = session_guard
                    .as_mut()
                    .ok_or_else(|| AirPlayError::InvalidState {
                        message: "No RTSP session".to_string(),
                        current_state: "None".to_string(),
                    })?;
                session.announce_request(&sdp)
            };
            let announce_response = self.send_rtsp_request(&announce_req).await?;
            tracing::debug!(
                "ANNOUNCE response status: {}",
                announce_response.status.as_u16()
            );
        } else {
            tracing::debug!("Skipping ANNOUNCE for AirPlay 2 plist SETUP");
        }

        // 4. Session Setup (SETUP Step 1: Info/Timing/Event)
        tracing::debug!("Performing Session SETUP (Step 1)...");
        let ek = self.encryption_key().await.unwrap_or([0u8; 32]);

        let eiv = {
            use rand::Rng;
            let mut rng = rand::rng();
            let mut iv = [0u8; 16];
            rng.fill_bytes(&mut iv);
            iv
        };

        // Determine timing protocol based on device capabilities
        // Devices supporting Buffered Audio (AirPlay 2) typically require/support PTP
        // Legacy devices use NTP.
        // Note: We reuse the `use_ptp` decision made earlier to ensure consistency
        // (e.g. skipping ANNOUNCE implies using PTP SETUP flow).

        let setup_plist_step1 = if use_ptp {
            tracing::info!("Device supports Buffered Audio - Using PTP timing protocol");

            // Get local IP from the connected stream if possible
            let local_ip = {
                let stream_guard = self.stream.lock().await;
                if let Some(ref stream) = *stream_guard {
                    stream.local_addr().ok().map(|a| a.ip().to_string())
                } else {
                    None
                }
            }
            .unwrap_or_else(|| "0.0.0.0".to_string());

            // Include our PTP ClockID so the HomePod can match our Delay_Req
            // sourcePortIdentity to an authorised peer. Use Integer format to
            // match the format the HomePod uses for its own ClockID.
            //
            // The ClockPorts dictionary tells the HomePod which port to use when sending
            // Delay_Resp back to us.  The HomePod's SupportsClockPortMatchingOverride=true
            // means it uses this map instead of the source port of the Delay_Req packet.
            // Key   = our PTP clock ID as a 16-character uppercase hex string (IEEE 1588
            //         clock identity format, same as what we use in PTP messages).
            // Value = our ephemeral timing socket port (ptp_time_port), NOT port 319.
            //
            // Using the ephemeral port is critical: real Apple AirPlay 2 clients register
            // their ephemeral timing port here (confirmed by stale HomePod ClockPorts entries
            // showing ephemeral ports like 33063 from previous Apple device sessions).
            // The HomePod routes Delay_Resp to this exact port; if we register 319 instead,
            // the HomePod sends Delay_Resp to 319 but then our timing_socket (which is on the
            // ephemeral port) never receives it — the clock exchange stalls indefinitely.
            let clock_ports = DictBuilder::new()
                .insert(format!("{ptp_clock_id:016X}"), i64::from(early_time_port))
                .build();

            let timing_peer_info = DictBuilder::new()
                .insert("Addresses", vec![local_ip])
                .insert(
                    "ID",
                    self.rtsp_session
                        .lock()
                        .await
                        .as_ref()
                        .map(|s| s.client_session_id().to_string())
                        .unwrap_or_default(),
                )
                // Register our PTP clock identity so the HomePod can route Delay_Resp to us.
                // Pass as u64 directly — PlistValue::UnsignedInteger preserves all 64 bits
                // without wrapping, avoiding a negative ClockID when the MSB is set.
                .insert("ClockID", ptp_clock_id)
                .insert("SupportsClockPortMatchingOverride", true)
                .insert("ClockPorts", clock_ports)
                .build();

            tracing::info!(
                "PTP timingPeerInfo: clock_id=0x{:016X}, timing_port={} (registered in ClockPorts)",
                ptp_clock_id,
                early_time_port
            );

            DictBuilder::new()
                .insert("timingProtocol", "PTP")
                .insert("timingPeerInfo", timing_peer_info)
                .insert("groupUUID", group_uuid)
                .insert("macAddress", "AC:07:75:12:4A:1F")
                .insert("isAudioReceiver", false)
                .insert("ekey", ek.to_vec())
                .insert("eiv", eiv.to_vec())
                .insert("et", 4)
                .build()
        } else {
            tracing::info!("Using NTP timing protocol (timingPort={})", early_time_port);
            DictBuilder::new()
                .insert("timingProtocol", "NTP")
                .insert("timingPort", u64::from(early_time_port))
                .insert("groupUUID", group_uuid)
                .insert("macAddress", "AC:07:75:12:4A:1F")
                .insert("isAudioReceiver", false)
                .insert("ekey", ek.to_vec())
                .insert("eiv", eiv.to_vec())
                .insert("et", 4)
                .build()
        };

        let setup_req_step1 = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            // Unverified (from deleted LLM-written notes): SETUP #1 plist example doesn't show
            // Transport header
            session.setup_session_request(&setup_plist_step1, None)
        };
        let response_step1 = self.send_rtsp_request(&setup_req_step1).await?;
        tracing::info!(
            "SETUP Step 1 response status: {}, body length: {} bytes",
            response_step1.status.as_u16(),
            response_step1.body.len()
        );
        // Log all RTSP response headers for diagnostics (especially Session header)
        tracing::info!("SETUP Step 1 response headers:");
        for (k, v) in response_step1.headers.iter() {
            tracing::info!("  {}: {}", k, v);
        }
        if !response_step1.body.is_empty() {
            let hex_len = response_step1.body.len().min(256);
            tracing::info!(
                "SETUP Step 1 raw body (first {} bytes hex): {:02X?}",
                hex_len,
                &response_step1.body[..hex_len]
            );
        }

        // Parse Event/Timing ports, device ClockID and ClockPorts from Step 1
        let (server_event_port, server_timing_port, device_clock_port) =
            match crate::protocol::plist::decode(&response_step1.body) {
                Ok(plist) => {
                    tracing::info!("SETUP Step 1 plist: {:#?}", plist);
                    if let Some(dict) = plist.as_dict() {
                        let ep = dict
                            .get("eventPort")
                            .and_then(crate::protocol::plist::PlistValue::as_i64)
                            .map(|i| {
                                #[allow(
                                    clippy::cast_possible_truncation,
                                    clippy::cast_sign_loss,
                                    reason = "Ports are u16, plist uses i64. Truncation is \
                                              acceptable as ports fit in u16."
                                )]
                                {
                                    i as u16
                                }
                            });
                        let tp = dict
                            .get("timingPort")
                            .and_then(crate::protocol::plist::PlistValue::as_i64)
                            .map(|i| {
                                #[allow(
                                    clippy::cast_possible_truncation,
                                    clippy::cast_sign_loss,
                                    reason = "Ports are u16, plist uses i64. Truncation is \
                                              acceptable as ports fit in u16."
                                )]
                                {
                                    i as u16
                                }
                            });
                        tracing::info!(
                            "SETUP Step 1 ports: eventPort={:?}, timingPort={:?}",
                            ep,
                            tp
                        );
                        // Extract ClockPorts and ClockID from timingPeerInfo for PTP.
                        // HomePod advertises a non-standard port for PTP via ClockPorts.
                        // The HomePod encodes ClockID as an integer (8-byte signed).
                        let mut clock_port: Option<u16> = None;
                        if let Some(tpi) = dict.get("timingPeerInfo") {
                            tracing::info!("Device timingPeerInfo: {:#?}", tpi);
                            if let Some(tpi_dict) = tpi.as_dict() {
                                // Extract ClockID for SETRATEANCHORTIME networkTimeTimelineID
                                if let Some(cid) = tpi_dict.get("ClockID") {
                                    // as_u64() handles both Integer(i64) and UnsignedInteger(u64)
                                    // variants, so this works regardless of whether the HomePod
                                    // encodes its own ClockID as signed or unsigned.
                                    if let Some(clock_id) = cid.as_u64() {
                                        tracing::info!("Device ClockID: 0x{:016X}", clock_id);
                                        *self.device_clock_id.lock().await = Some(clock_id);
                                    }
                                }
                                if let Some(cp) = tpi_dict.get("ClockPorts") {
                                    if let Some(cp_dict) = cp.as_dict() {
                                        for (key, val) in cp_dict {
                                            if let Some(port_val) = val.as_i64() {
                                                #[allow(
                                                    clippy::cast_possible_truncation,
                                                    clippy::cast_sign_loss,
                                                    reason = "Ports are u16, plist uses i64. \
                                                              Truncation is acceptable as ports \
                                                              fit in u16."
                                                )]
                                                let port = port_val as u16;
                                                tracing::info!(
                                                    "Device ClockPorts: {} -> {} (unsigned)",
                                                    key,
                                                    port
                                                );
                                                clock_port = Some(port);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Store clock_port for PTP handler setup.
                        if let Some(cp) = clock_port {
                            tracing::info!("Will use ClockPorts port {} for PTP Delay_Req", cp);
                        }
                        (ep, tp, clock_port)
                    } else {
                        (None, None, None)
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to decode SETUP Step 1 plist: {}", e);
                    (None, None, None)
                }
            };

        if !use_ptp {
            if let (Some(sock), Some(tp)) = (&early_time_sock, server_timing_port) {
                if let Some(ref dev) = *self.device.read().await {
                    let target = dev.socket_addr(tp);
                    let now = crate::protocol::rtp::NtpTimestamp::now();
                    let mut req = [0u8; 32];
                    req[0] = 0x80;
                    req[1] = 0xD2;
                    req[2] = 0x00;
                    req[3] = 0x07;
                    req[24..28].copy_from_slice(&now.seconds.to_be_bytes());
                    req[28..32].copy_from_slice(&now.fraction.to_be_bytes());
                    let _ = sock.send_to(&req, target).await;
                    tracing::info!("Sent initial NTP timing request (0xD2) to {}", target);
                }
            }
        }

        // 5. Stream Setup (SETUP Step 2: Audio/Control)
        tracing::debug!("Performing Stream SETUP (Step 2)...");

        let audio_sock = Self::bind_ephemeral_socket_for(is_ipv6).await?;
        let ctrl_sock = Self::bind_ephemeral_socket_for(is_ipv6).await?;

        // Reuse the timing socket bound earlier (before SETUP Step 1) so that
        // the timingPort we advertise here matches the port registered in ClockPorts.
        // If ptp_time_sock is None (non-PTP session or early-bind failed), bind a new one.
        let time_sock: std::sync::Arc<UdpSocket> = match early_time_sock {
            Some(sock) => sock,
            None => std::sync::Arc::new(Self::bind_ephemeral_socket_for(is_ipv6).await?),
        };

        let audio_port = audio_sock.local_addr()?.port();
        let ctrl_port = ctrl_sock.local_addr()?.port();
        // time_port already known from ptp_time_port (same socket)
        let time_port = time_sock.local_addr()?.port();

        tracing::debug!(
            "Bound local ports: Audio={}, Control={}, Timing={}",
            audio_port,
            ctrl_port,
            time_port
        );

        // Buffered TCP audio (type 103) schedules playback via SETRATEANCHORTIME
        // against the PTP timeline, so it requires PTP; fall back to realtime UDP
        // Negotiate concrete stream mode, codec, sample rate, and bit depth
        // against the receiver's parsed GET /info + mDNS capabilities.
        let caps = if let Some(c) = self.receiver_capabilities.read().await.clone() {
            c
        } else {
            let dev_caps = self
                .device
                .read()
                .await
                .as_ref()
                .map(|d| d.capabilities.clone())
                .unwrap_or_default();
            crate::types::ReceiverAudioCapabilities::from_device_capabilities(&dev_caps)
        };
        let mut negotiated = caps.negotiate(&self.config);
        if negotiated.stream_mode == crate::types::AudioStreamMode::Buffered && !use_ptp {
            tracing::warn!(
                "AudioStreamMode::Buffered (type=103) requires PTP timing; falling back to \
                 realtime UDP (type=96)"
            );
            negotiated.stream_mode = crate::types::AudioStreamMode::Realtime;
        }
        *self.negotiated_params.write().await = Some(negotiated);

        let stream_type: u64 = if negotiated.stream_mode == crate::types::AudioStreamMode::Buffered
        {
            103
        } else {
            96
        };

        let use_hires = negotiated.sample_rate == crate::audio::SampleRate::Hz48000;
        let use_24bit = negotiated.bit_depth == 24
            && matches!(negotiated.codec, AudioCodec::Pcm | AudioCodec::Alac);

        let ct = negotiated.compression_type();
        let audio_format = negotiated.audio_format_mask;
        let sr = u64::from(negotiated.sample_rate.as_u32());
        let spf = if negotiated.codec == AudioCodec::AacEld {
            crate::audio::AacEncoder::new(
                negotiated.sample_rate.as_u32(),
                2,
                64000,
                fdk_aac::enc::AudioObjectType::Mpeg4EnhancedLowDelay,
            )
            .ok()
            .and_then(|e| e.get_frame_length())
            .unwrap_or(512)
        } else {
            negotiated.samples_per_frame()
        };

        tracing::info!(
            "Negotiated AirPlay 2 stream: type={} ({:?}), codec={:?}, sr={}Hz, bit_depth={}, \
             audioFormat=0x{:x} (auto={})",
            stream_type,
            negotiated.stream_mode,
            negotiated.codec,
            sr,
            negotiated.bit_depth,
            audio_format,
            self.config.auto_negotiate_format,
        );

        let stream_connection_id: u64 = rand::random();

        let latency_ms = u64::from(self.config.latency_ms.max(1));
        let latency_min = (sr * latency_ms / 1000).max(1);
        let latency_max = latency_min.max(sr * 2);

        let mut stream_builder = DictBuilder::new()
            .insert("type", stream_type)
            .insert("ct", ct)
            .insert("audioFormat", audio_format)
            .insert("audioMode", "default")
            .insert("controlPort", u64::from(ctrl_port))
            .insert("isMedia", true)
            .insert("spf", u64::from(spf))
            .insert("sr", sr)
            .insert("shk", ek.to_vec())
            .insert("supportsDynamicStreamID", false)
            .insert("streamConnectionID", stream_connection_id);

        if stream_type == 96 {
            stream_builder = stream_builder
                .insert("latencyMin", latency_min)
                .insert("latencyMax", latency_max);
        }

        // Add bits per sample and channels explicitly for hires or 24-bit
        if use_hires || use_24bit {
            let ss: u64 = if use_24bit { 24 } else { 16 };
            stream_builder = stream_builder.insert("ss", ss).insert("ch", 2_u64);
        }

        let stream_entry = stream_builder.build();

        let setup_plist_step2 = DictBuilder::new()
            .insert("streams", vec![stream_entry])
            .build();

        // For buffered audio (type=103), connect the event TCP channel and send
        // RECORD BEFORE stream SETUP Step 2 (matching Apple senders and airplay-cli).
        let mut early_event_connected = false;
        if stream_type == 103 {
            if let Some(ep) = server_event_port.filter(|&p| p > 0) {
                let dev_opt = self.device.read().await.clone();
                if let Some(dev) = dev_opt {
                    let event_target = dev.socket_addr(ep);
                    tracing::info!(
                        "Buffered audio (type=103): connecting event channel TCP to {} before \
                         RECORD",
                        event_target
                    );
                    if let Ok(Ok(mut event_stream)) = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        tokio::net::TcpStream::connect(event_target),
                    )
                    .await
                    {
                        tracing::info!("✓ Event channel connected to port {}", ep);
                        let handle = tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            loop {
                                match crate::net::AsyncReadExt::read(&mut event_stream, &mut buf)
                                    .await
                                {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        tracing::info!("Event channel: {} bytes received", n);
                                    }
                                }
                            }
                        });
                        *self.event_task.lock().await = Some(handle);
                        early_event_connected = true;
                    }
                }
            }
            tracing::info!("Buffered audio (type=103): sending RECORD before SETUP Step 2...");
            match tokio::time::timeout(std::time::Duration::from_millis(500), self.record()).await {
                Ok(Ok(())) => tracing::info!("✓ Buffered pre-SETUP RECORD accepted"),
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    // Receivers like HomePod may defer the RECORD reply until SETRATEANCHORTIME.
                    // Mark recording active so stream_audio does not send a duplicate RECORD;
                    // CSeq-aware matching in send_rtsp_request drains the deferred reply later.
                    self.is_recording
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    tracing::debug!(
                        "Pre-SETUP RECORD reply deferred by receiver — proceeding to SETUP Step 2"
                    );
                }
            }
        }

        let setup_req_step2 = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            // AirPlay 2 plist SETUP does not use an RTSP Transport header
            session.setup_session_request(&setup_plist_step2, None)
        };
        let response_step2 = self.send_rtsp_request(&setup_req_step2).await?;
        tracing::info!(
            "SETUP Step 2 response status: {}, body length: {} bytes",
            response_step2.status.as_u16(),
            response_step2.body.len()
        );
        if !response_step2.is_success() {
            return Err(AirPlayError::RtspError {
                message: format!(
                    "SETUP Step 2 rejected with status {}",
                    response_step2.status.as_u16()
                ),
                status_code: Some(response_step2.status.as_u16()),
            });
        }
        if !response_step2.body.is_empty() {
            let hex_len = response_step2.body.len().min(256);
            tracing::info!(
                "SETUP Step 2 raw body (first {} bytes hex): {:02X?}",
                hex_len,
                &response_step2.body[..hex_len]
            );
        }
        // Log response headers for Step 2 (especially Session header)
        tracing::info!("SETUP Step 2 response headers:");
        for (k, v) in response_step2.headers.iter() {
            tracing::info!("  {}: {}", k, v);
        }

        let mut server_ports = None;
        match crate::protocol::plist::decode(&response_step2.body) {
            Ok(plist) => {
                tracing::info!("SETUP Step 2 plist: {:#?}", plist);
                if let Some(dict) = plist.as_dict() {
                    // Try to find stream with dataPort/controlPort
                    // Or top level if they reply there
                    // Check top level first
                    let dp = dict
                        .get("dataPort")
                        .and_then(crate::protocol::plist::PlistValue::as_i64)
                        .map(|i| {
                            #[allow(
                                clippy::cast_possible_truncation,
                                clippy::cast_sign_loss,
                                reason = "Ports are u16, plist uses i64. Truncation is acceptable \
                                          as ports fit in u16."
                            )]
                            {
                                i as u16
                            }
                        });
                    let cp = dict
                        .get("controlPort")
                        .and_then(crate::protocol::plist::PlistValue::as_i64)
                        .map(|i| {
                            #[allow(
                                clippy::cast_possible_truncation,
                                clippy::cast_sign_loss,
                                reason = "Ports are u16, plist uses i64. Truncation is acceptable \
                                          as ports fit in u16."
                            )]
                            {
                                i as u16
                            }
                        });

                    // Also check inside 'streams' array if present
                    let stream_ports = if let Some(streams) = dict
                        .get("streams")
                        .and_then(crate::protocol::plist::PlistValue::as_array)
                    {
                        streams.first().and_then(|s| s.as_dict()).map(|d| {
                            (
                                d.get("dataPort")
                                    .and_then(crate::protocol::plist::PlistValue::as_i64)
                                    .map(|i| {
                                        #[allow(
                                            clippy::cast_possible_truncation,
                                            clippy::cast_sign_loss,
                                            reason = "Ports are u16, plist uses i64. Truncation \
                                                      is acceptable as ports fit in u16."
                                        )]
                                        {
                                            i as u16
                                        }
                                    }),
                                d.get("controlPort")
                                    .and_then(crate::protocol::plist::PlistValue::as_i64)
                                    .map(|i| {
                                        #[allow(
                                            clippy::cast_possible_truncation,
                                            clippy::cast_sign_loss,
                                            reason = "Ports are u16, plist uses i64. Truncation \
                                                      is acceptable as ports fit in u16."
                                        )]
                                        {
                                            i as u16
                                        }
                                    }),
                            )
                        })
                    } else {
                        None
                    };

                    let (data_port, control_port) = match (dp, cp) {
                        (Some(d), Some(c)) => (Some(d), Some(c)),
                        _ => stream_ports.unwrap_or((None, None)),
                    };

                    if let Some(dp) = data_port {
                        let cp = control_port.unwrap_or(0);
                        if stream_type == 103 || control_port.is_some() {
                            // We need event/timing ports too. Use ones from Step 1 or fallback to
                            // default/derived.
                            let ep = server_event_port.unwrap_or(0);
                            let tp = server_timing_port.unwrap_or(0);
                            server_ports = Some((dp, cp, ep, tp));
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("Failed to decode SETUP Step 2 plist: {}", e),
        }

        // Check for Transport header in Step 2 response
        if server_ports.is_none() {
            if let Some(transport_header) = response_step2.headers.get("Transport") {
                if let Ok((sp, cp, tp)) = Self::parse_transport_ports(transport_header) {
                    // parse_transport_ports returns (server_port, control_port, timing_port)
                    // server_port is data port.
                    // timing_port is usually timing port.
                    // Where is event port? Only in plist?
                    // Use step 1 event port.
                    let ep = server_event_port.unwrap_or(0);
                    server_ports = Some((sp, cp, ep, tp));
                }
            }
        }

        if let Some((server_audio_port, server_ctrl_port, server_event_port, server_time_port)) =
            server_ports
        {
            // Modified to accept 4 ports
            tracing::info!("Ports negotiated via SETUP sequence.");
            // Note: server_ports is now (audio, control, event, timing)

            tracing::info!(
                "Ports found in Session SETUP (Plist or Transport). Skipping Stream SETUP."
            );

            // Connect UDP sockets to server ports
            let device_clone = {
                let current_state = self.state().await;
                let device_guard = self.device.read().await;
                device_guard
                    .as_ref()
                    .cloned()
                    .ok_or_else(|| AirPlayError::InvalidState {
                        message: "Device information is missing.".to_string(),
                        current_state: format!("{current_state:?}"),
                    })?
            };
            let device_ip = device_clone.address();
            let audio_target = device_clone.socket_addr(server_audio_port);
            let ctrl_target = device_clone.socket_addr(server_ctrl_port);

            tracing::info!("Connecting Audio to {}", audio_target);
            tracing::info!(
                "Control target set to {} (socket kept unconnected for retransmit requests)",
                ctrl_target
            );

            audio_sock.connect(audio_target).await?;

            // For buffered audio (type=103), connect TCP to dataPort (reliable framing).
            if stream_type == 103 {
                tracing::info!(
                    "Buffered audio (type=103): connecting TCP to {}",
                    audio_target
                );
                let tcp_stream =
                    TcpStream::connect(audio_target)
                        .await
                        .map_err(|e| AirPlayError::IoError {
                            message: format!(
                                "Failed to connect buffered audio TCP (port {server_audio_port}): \
                                 {e}"
                            ),
                            source: Some(Box::new(e)),
                        })?;
                let _ = tcp_stream.set_nodelay(true);
                tracing::info!(
                    "✓ Buffered audio TCP connected to port {}",
                    server_audio_port
                );
                *self.audio_tcp_stream.lock().await = Some(tcp_stream);
                // Anchor the early RECORD immediately at rate=0 (paused) so receivers
                // that defer the RECORD reply until SETRATEANCHORTIME (e.g. HomePod's
                // ~10 s deadline) complete the handshake during connect() even if
                // stream_audio() is called much later.
                if let Err(e) = self.send_set_rate_anchor_time_at(0.0, 0).await {
                    tracing::debug!(
                        "Initial paused SETRATEANCHORTIME (rate=0) failed (continuing): {}",
                        e
                    );
                }
            }

            if use_ptp && server_time_port > 0 {
                let time_target = device_clone.socket_addr(server_time_port);
                tracing::info!("Connecting Timing to {}", time_target);
                time_sock.connect(time_target).await?;
            } else {
                tracing::info!(
                    "Keeping timing socket unconnected (server_time_port={}).",
                    server_time_port
                );
            }

            // 7b. Send SETPEERS and start PTP master handler if using PTP timing
            if use_ptp {
                // Send SETPEERS to register our IP as a timing peer.
                // Our ClockID is already communicated via SETUP Step 1 timingPeerInfo.
                if let Err(e) = self.send_set_peers(device_ip, ptp_clock_id, None).await {
                    tracing::warn!("SETPEERS failed (continuing anyway): {}", e);
                }

                self.start_ptp_master(
                    &time_sock,
                    &device_clone,
                    server_time_port,
                    ptp_clock_id,
                    device_clock_port,
                )
                .await;
            } else {
                // NTP timing responder was already started before SETUP Step 1.
            }

            let ctrl_arc = std::sync::Arc::new(ctrl_sock);

            // 7c. Connect TCP event channel — HomePod requires this before it will
            //     accept SETRATEANCHORTIME or RECORD.  The HomePod sends plist-encoded
            //     playback events on this channel; we just need to drain them to prevent
            //     the TCP send-buffer from stalling.
            if server_event_port > 0 && !early_event_connected {
                let event_target = device_clone.socket_addr(server_event_port);
                tracing::info!("Connecting event channel TCP to {}", event_target);
                let event_connect_result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    tokio::net::TcpStream::connect(event_target),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "event channel connect timed out after 5s",
                    ))
                });
                match event_connect_result {
                    Ok(mut event_stream) => {
                        tracing::info!("✓ Event channel connected to port {}", server_event_port);
                        // Drain task: reads and discards any events HomePod sends.
                        // Moving event_stream into the task keeps the TCP connection alive.
                        let handle = tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            loop {
                                match crate::net::AsyncReadExt::read(&mut event_stream, &mut buf)
                                    .await
                                {
                                    Ok(0) => {
                                        tracing::debug!("Event channel: HomePod closed connection");
                                        break;
                                    }
                                    Ok(n) => {
                                        tracing::trace!("Event channel: {} bytes received", n);
                                    }
                                    Err(e) => {
                                        tracing::warn!("Event channel read error: {}", e);
                                        break;
                                    }
                                }
                            }
                        });
                        *self.event_task.lock().await = Some(handle);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to connect event channel (port {}): {}",
                            server_event_port,
                            e
                        );
                    }
                }
            } else {
                tracing::warn!(
                    "eventPort is 0 — skipping event channel (SETRATEANCHORTIME may fail)"
                );
            }
            *self.sockets.lock().await = Some(UdpSockets {
                audio: audio_sock,
                control: ctrl_arc.clone(),
                timing: time_sock,
                server_audio_port,
                server_control_port: server_ctrl_port,
                server_timing_port: server_time_port,
            });

            // Create a channel for signaling task shutdown
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
            let mut ptp_shutdown_guard = self.ptp_shutdown_tx.lock().await;
            // We reuse ptp_shutdown_tx for this since it fires on disconnect
            if ptp_shutdown_guard.is_none() {
                *ptp_shutdown_guard = Some(shutdown_tx);
            } else if let Some(tx) = ptp_shutdown_guard.as_ref() {
                shutdown_rx = tx.subscribe();
            }

            // Spawn task to listen for RetransmitRequest packets on control socket
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    tokio::select! {
                        result = ctrl_arc.recv_from(&mut buf) => {
                            match result {
                                Ok((size, addr)) => {
                                    let data = &buf[..size];
                                    tracing::debug!(
                                        "Control socket recv {} bytes from {}: {:02X?}",
                                        size,
                                        addr,
                                        &data[..size.min(16)]
                                    );
                                    if data.len() >= 8 && (data[1] & 0x7F) == 0x55 {
                                        // RTCP payload type 213 (0xD5 / 0x55) is RetransmitRequest
                                        let seq_start = u16::from_be_bytes([data[4], data[5]]);
                                        let count = u16::from_be_bytes([data[6], data[7]]);
                                        tracing::info!(
                                            "Received RetransmitRequest from {} for seq {} count \
                                             {}",
                                            addr,
                                            seq_start,
                                            count
                                        );
                                        let _ = event_tx.send(ConnectionEvent::RetransmitRequest {
                                            seq_start,
                                            count,
                                        });
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Error reading from control socket: {}", e);
                                    break;
                                }
                            }
                        }
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                tracing::info!("Control socket listener shutting down");
                                break;
                            }
                        }
                    }
                }
            });
        }

        // 8. RECORD and SETRATEANCHORTIME are sent from stream_audio() just before audio streaming
        //    begins.  Sending them here would create an unbounded gap between RECORD and
        //    SETRATEANCHORTIME (the HomePod gives up waiting for SETRATEANCHORTIME after ~10 s and
        //    returns 500 for RECORD).  By deferring both to stream_audio() they are sent
        //    back-to-back within milliseconds of each other, well within the HomePod's timeout.
        // Note: For NTP/AirPlay 1 devices, RECORD is deferred until streaming starts.
        Ok(())
    }

    /// Send pairing data to device
    #[allow(
        clippy::too_many_lines,
        reason = "Refactored byte-by-byte read logic increases line count"
    )]
    async fn send_pairing_data(&self, data: &[u8], path: &str) -> Result<Vec<u8>, AirPlayError> {
        // Send as HTTP POST
        // Note: We need to include the standard RTSP/AirPlay headers here too,
        // as some devices reject bare HTTP POSTs without the correct User-Agent/identifiers.

        let (device_id, session_id, user_agent) = {
            let session_guard = self.rtsp_session.lock().await;
            if let Some(session) = session_guard.as_ref() {
                (
                    session.device_id().to_string(),
                    session.client_session_id().to_string(),
                    session.user_agent().to_string(),
                )
            } else {
                (String::new(), String::new(), "AirPlay/540.31".to_string())
            }
        };

        // Get device address for Host header (required for HTTP/1.1)
        let host = {
            let device_guard = self.device.read().await;
            if let Some(device) = device_guard.as_ref() {
                device.host_header()
            } else {
                "127.0.0.1:7000".to_string()
            }
        };

        // Construct request with all headers
        let mut request = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: \
             application/octet-stream\r\nContent-Length: {}\r\nUser-Agent: \
             {user_agent}\r\nActive-Remote: 4294967295\r\nX-Apple-Client-Name: airplay2-rs\r\n",
            data.len()
        );

        if !device_id.is_empty() {
            let _ = write!(request, "DACP-ID: {device_id}\r\n");
            let _ = write!(request, "X-Apple-Device-ID: {device_id}\r\n");
        }

        if !session_id.is_empty() {
            let _ = write!(request, "X-Apple-Session-ID: {session_id}\r\n");
        }

        // Add X-Apple-HKP header for pairing requests
        // 3 = Normal, 4 = Transient
        // We default to 4 (Transient) as we are mostly trying 3939 flow
        if path.starts_with("/pair-setup") || path.starts_with("/pair-verify") {
            request.push_str("X-Apple-HKP: 4\r\n");
        }

        request.push_str("\r\n");

        let mut stream_guard = self.stream.lock().await;

        let stream = stream_guard
            .as_mut()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: "unknown".to_string(),
            })?;

        // Send request
        stream.write_all(request.as_bytes()).await?;
        stream.write_all(data).await?;
        stream.flush().await?;

        // Read headers
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut body_start = 0;

        // Read chunks until double CRLF is found to optimize syscalls
        while body_start == 0 {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(AirPlayError::RtspError {
                    message: "Connection closed while reading headers".to_string(),
                    status_code: None,
                });
            }

            let start_search = buf.len().saturating_sub(3);
            buf.extend_from_slice(&chunk[..n]);

            if let Some(pos) = buf[start_search..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
            {
                body_start = start_search + pos + 4;
            } else if buf.len() > 4096 {
                return Err(AirPlayError::RtspError {
                    message: "Headers too large".to_string(),
                    status_code: None,
                });
            }
        }

        // Parse Content-Length
        let headers_str =
            std::str::from_utf8(&buf[..body_start]).map_err(|_| AirPlayError::RtspError {
                message: "Invalid UTF-8 in headers".to_string(),
                status_code: None,
            })?;

        tracing::debug!("<< Pairing Response Headers:\n{}", headers_str.trim());

        let mut content_length = 0;
        for line in headers_str.lines() {
            if let Some(rest) = line.strip_prefix("Content-Length:") {
                content_length = rest.trim().parse::<usize>().unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("content-length:") {
                content_length = rest.trim().parse::<usize>().unwrap_or(0);
            }
        }

        // Read body
        let mut body = Vec::with_capacity(content_length);

        // Append any body data that was read into `buf` past the headers
        let already_read_body = &buf[body_start..];
        let bytes_to_copy = std::cmp::min(already_read_body.len(), content_length);
        body.extend_from_slice(&already_read_body[..bytes_to_copy]);

        // Read the remaining body bytes from the stream
        if body.len() < content_length {
            let remaining = content_length - body.len();
            let mut remaining_buf = vec![0u8; remaining];
            stream.read_exact(&mut remaining_buf).await?;
            body.extend_from_slice(&remaining_buf);
        }

        // Log pairing response body
        tracing::debug!(
            "<< Received Pairing Data ({} bytes): {:02X?}",
            body.len(),
            body
        );

        Ok(body)
    }

    /// Send RTSP request and get response
    #[allow(clippy::too_many_lines, reason = "Complex RTSP request handling logic")]
    async fn send_rtsp_request(&self, request: &RtspRequest) -> Result<RtspResponse, AirPlayError> {
        let encoded = request.encode();

        let mut secure_guard = self.secure_session.lock().await;
        let mut stream_guard = self.stream.lock().await;
        let stream = stream_guard
            .as_mut()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: "unknown".to_string(),
            })?;

        if let Some(ref mut secure) = *secure_guard {
            // Always log plaintext headers before encryption for diagnostic purposes.
            // Find the header/body boundary (\r\n\r\n) and only decode the header portion,
            // so we don't fail on binary bodies (like binary plists).
            {
                let header_end = encoded
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .unwrap_or(encoded.len());
                if let Ok(s) = std::str::from_utf8(&encoded[..header_end]) {
                    tracing::info!(">> Sending RTSP (encrypted) headers:\n{}", s);
                }
            }
            tracing::debug!(
                ">> Sending Encrypted RTSP request ({} bytes)",
                encoded.len()
            );
            let encrypted = secure.encrypt(&encoded)?;
            stream.write_all(&encrypted).await?;
        } else {
            // Log outgoing request
            if let Ok(s) = std::str::from_utf8(&encoded) {
                tracing::debug!(">> Sending RTSP request:\n{}", s.trim());
            } else {
                tracing::debug!(">> Sending RTSP request (binary): {} bytes", encoded.len());
            }
            stream.write_all(&encoded).await?;
        }
        stream.flush().await?;

        // Update stats
        self.stats.write().await.record_sent(encoded.len());

        // CSeq-aware response matching: discard any response whose CSeq does not match
        // the one we just sent.  This handles RTSP response pipelining gracefully —
        // for example, when RECORD is sent without waiting for its reply and SETRATEANCHORTIME
        // is sent immediately after, the HomePod may deliver the RECORD response first
        // (or last).  We simply keep reading until we see the response for *our* CSeq.
        let expected_cseq = request.headers.cseq();

        // Read response
        let mut codec = self.rtsp_codec.lock().await;
        let mut buf = vec![0u8; 4096];
        let mut encrypted_buf = Vec::new();

        loop {
            if let Some(response) = codec.decode().map_err(|e| AirPlayError::RtspError {
                message: e.to_string(),
                status_code: None,
            })? {
                // Check CSeq: if we know our expected CSeq and the response CSeq differs,
                // this is a deferred response for an earlier request (e.g., RECORD) — discard.
                if let (Some(expected), Some(resp_cseq)) = (expected_cseq, response.cseq()) {
                    if resp_cseq != expected {
                        tracing::info!(
                            "Discarding deferred response (CSeq={resp_cseq}, \
                             expected={expected}): {} {}",
                            response.status.as_u16(),
                            response.reason
                        );
                        continue;
                    }
                }
                return Ok(response);
            }

            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err(AirPlayError::Disconnected {
                    device_name: "unknown".to_string(),
                });
            }

            if let Some(ref mut secure) = *secure_guard {
                use byteorder::{ByteOrder, LittleEndian};
                encrypted_buf.extend_from_slice(&buf[..n]);

                // Try to decrypt as many blocks as possible
                while encrypted_buf.len() >= 2 {
                    let block_len = LittleEndian::read_u16(&encrypted_buf[0..2]) as usize;
                    let total_len = 2 + block_len + 16;
                    if encrypted_buf.len() >= total_len {
                        let block = encrypted_buf.drain(..total_len).collect::<Vec<_>>();
                        let (decrypted, _) = secure.decrypt_block(&block)?;

                        if let Ok(s) = std::str::from_utf8(&decrypted) {
                            tracing::debug!("<< Received Decrypted RTSP data:\n{}", s.trim());
                        } else {
                            tracing::debug!(
                                "<< Received Decrypted RTSP data (binary): {} bytes",
                                decrypted.len()
                            );
                        }

                        codec
                            .feed(&decrypted)
                            .map_err(|e| AirPlayError::RtspError {
                                message: e.to_string(),
                                status_code: None,
                            })?;
                    } else {
                        break;
                    }
                }
            } else {
                // Log incoming data
                if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                    tracing::debug!("<< Received RTSP data:\n{}", s.trim());
                } else {
                    tracing::debug!("<< Received RTSP data (binary): {} bytes", n);
                }

                codec.feed(&buf[..n]).map_err(|e| AirPlayError::RtspError {
                    message: e.to_string(),
                    status_code: None,
                })?;
            }

            self.stats.write().await.record_received(n);
        }
    }

    /// Send RECORD request to start buffering/playback
    ///
    /// # Errors
    ///
    /// Returns error if RTSP request fails
    /// Send SETPEERS to tell the device about PTP timing peers.
    ///
    /// Uses the simple IP-address array format which is universally accepted by
    /// `AirPlay` 2 devices. Our PTP clock identity is communicated to the device
    /// through the `ClockID` field in the SETUP Step 1 `timingPeerInfo` dict
    /// (not here), so the device can match incoming `Delay_Req` messages to us.
    async fn send_set_peers(
        &self,
        device_ip: std::net::IpAddr,
        our_clock_id: u64,
        _device_clock_id: Option<&[u8]>,
    ) -> Result<(), AirPlayError> {
        use crate::protocol::plist::PlistValue;

        // Get our local IP from the connected stream
        let local_ip = {
            let stream_guard = self.stream.lock().await;
            if let Some(ref stream) = *stream_guard {
                stream.local_addr().ok().map(|a| a.ip().to_string())
            } else {
                None
            }
        }
        .unwrap_or_else(|| "0.0.0.0".to_string());

        // AirPlay 2 SETPEERS: simple IP-string array is the accepted format.
        // The HomePod rejects dict-based peer lists (causes disconnect).
        let peer_list = PlistValue::Array(vec![
            PlistValue::String(local_ip.clone()),
            PlistValue::String(device_ip.to_string()),
        ]);

        tracing::info!(
            "Sending SETPEERS: our_ip={} (clock_id=0x{:016X}), device_ip={}",
            local_ip,
            our_clock_id,
            device_ip,
        );

        let body =
            crate::protocol::plist::encode(&peer_list).map_err(|e| AirPlayError::RtspError {
                message: format!("Failed to encode SETPEERS plist: {e}"),
                status_code: None,
            })?;

        let request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            session.set_peers_request(body)
        };

        let response = self.send_rtsp_request(&request).await?;
        tracing::info!(
            "SETPEERS response: {} {} (body: {} bytes)",
            response.status.as_u16(),
            response.reason,
            response.body.len()
        );
        if !response.is_success() && !response.body.is_empty() {
            if let Ok(plist_val) = crate::protocol::plist::decode(&response.body) {
                tracing::warn!("SETPEERS error body (plist): {:#?}", plist_val);
            } else if let Ok(text) = std::str::from_utf8(&response.body) {
                tracing::warn!("SETPEERS error body (text): {}", text);
            }
        }
        Ok(())
    }

    /// Send RECORD command to start playback
    ///
    /// # Errors
    ///
    /// Returns error if RTSP request fails
    pub async fn record(&self) -> Result<(), AirPlayError> {
        self.time_announce_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if self.is_recording.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("Session already recording — skipping duplicate RECORD");
            return Ok(());
        }
        tracing::debug!("Sending RECORD request...");
        let record_request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            session.record_request()
        };
        let response = self.send_rtsp_request(&record_request).await?;
        let status = response.status.as_u16();
        tracing::info!(
            "RECORD response: {} {} (body: {} bytes)",
            status,
            response.reason,
            response.body.len()
        );
        if !response.is_success() && !response.body.is_empty() {
            if let Ok(plist_val) = crate::protocol::plist::decode(&response.body) {
                tracing::warn!("RECORD error body (plist): {:#?}", plist_val);
            } else if let Ok(text) = std::str::from_utf8(&response.body) {
                tracing::warn!("RECORD error body (text): {}", text);
            }
        }
        if !response.is_success() {
            return Err(AirPlayError::RtspError {
                message: format!("RECORD failed with status {status}: {}", response.reason),
                status_code: Some(status),
            });
        }
        self.is_recording
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Return `true` if this session negotiated `AirPlay` 2 buffered TCP audio (`type=103`).
    pub async fn is_buffered_audio(&self) -> bool {
        self.audio_tcp_stream.lock().await.is_some()
    }

    /// Send `FLUSHBUFFERED` for buffered (`type=103`) audio sessions.
    ///
    /// # Errors
    ///
    /// Returns error if plist encoding or the RTSP request fails.
    pub async fn send_flush_buffered(
        &self,
        flush_until_seq: u16,
        flush_until_ts: u32,
    ) -> Result<(), AirPlayError> {
        // Buffered wire sequence packs payload type 103 in bits 22..16 above the 16-bit counter.
        let wire_seq = (103i64 << 16) | i64::from(flush_until_seq);
        let body = crate::protocol::plist::DictBuilder::new()
            .insert("flushUntilSeq", wire_seq)
            .insert("flushUntilTS", i64::from(flush_until_ts))
            .build();
        let encoded =
            crate::protocol::plist::encode(&body).map_err(|e| AirPlayError::RtspError {
                message: format!("Failed to encode FLUSHBUFFERED plist: {e}"),
                status_code: None,
            })?;
        self.send_command(
            crate::protocol::rtsp::Method::FlushBuffered,
            Some(encoded),
            Some("application/x-apple-binary-plist".to_string()),
        )
        .await?;
        Ok(())
    }

    /// Send `SETRATEANCHORTIME` at `rtp_time = 0`.
    ///
    /// # Errors
    ///
    /// Returns error if plist encoding fails or RTSP request fails.
    pub async fn send_set_rate_anchor_time(&self, rate: f64) -> Result<(), AirPlayError> {
        self.send_set_rate_anchor_time_at(rate, 0).await
    }

    /// Send `SETRATEANCHORTIME` with PTP timing fields anchored at `rtp_time`.
    ///
    /// `rate`: `1.0` = play, `0.0` = pause. Includes `networkTimeSecs`,
    /// `networkTimeFrac`, and `networkTimeTimelineID` derived from the active
    /// PTP master clock (local clock when acting as PTP master, or remote
    /// grandmaster clock when acting as PTP slave).
    ///
    /// # Errors
    ///
    /// Returns error if plist encoding fails or RTSP request fails.
    pub async fn send_set_rate_anchor_time_at(
        &self,
        rate: f64,
        rtp_time: u32,
    ) -> Result<(), AirPlayError> {
        let now = crate::protocol::ptp::timestamp::PtpTimestamp::now();
        let lead_nanos = if rate > 0.0 {
            i128::from(self.config.latency_ms) * 1_000_000
        } else {
            0
        };

        #[allow(clippy::cast_possible_truncation, reason = "NTP fraction fits in u64")]
        let (timeline_id, network_secs, network_frac) = {
            let clock_opt = self.ptp_clock().await;
            if let Some(ref clock_arc) = clock_opt {
                let clock = clock_arc.read().await;
                let local_nanos = now.to_nanos();
                let (tid, target_nanos) = if clock.role() == crate::protocol::ptp::PtpRole::Master {
                    (clock.clock_id(), local_nanos + lead_nanos)
                } else {
                    let remote_id = self.device_clock_id().await.unwrap_or(0);
                    let base_nanos = clock
                        .master_now()
                        .map_or_else(|| local_nanos - clock.offset_nanos(), |ts| ts.to_nanos());
                    (remote_id, base_nanos + lead_nanos)
                };
                let target = if target_nanos < 0 {
                    crate::protocol::ptp::timestamp::PtpTimestamp::ZERO
                } else {
                    crate::protocol::ptp::timestamp::PtpTimestamp::from_nanos(target_nanos)
                };
                // 64-bit binary fraction: (nanoseconds / 1e9) * 2^64
                let frac = ((u128::from(target.nanoseconds) << 64) / 1_000_000_000) as u64;
                (tid, target.seconds, frac)
            } else {
                let device_id = self.device_clock_id().await.unwrap_or(0);
                let target_nanos = (now.to_nanos() + lead_nanos).max(0);
                let target =
                    crate::protocol::ptp::timestamp::PtpTimestamp::from_nanos(target_nanos);
                let frac = ((u128::from(target.nanoseconds) << 64) / 1_000_000_000) as u64;
                (device_id, target.seconds, frac)
            }
        };

        tracing::info!(
            "Sending SETRATEANCHORTIME (rate={}, rtpTime={}, networkTimeSecs={}, \
             networkTimeFrac=0x{:016X}, timelineID=0x{:016X})",
            rate,
            rtp_time,
            network_secs,
            network_frac,
            timeline_id,
        );

        let rate_int = i64::from(rate > 0.0);
        let mut body = crate::protocol::plist::DictBuilder::new()
            .insert("rate", rate_int)
            .insert("rtpTime", i64::from(rtp_time));

        if timeline_id != 0 {
            #[allow(
                clippy::cast_possible_wrap,
                reason = "Bit pattern preserved for plist encoding"
            )]
            {
                body = body
                    .insert("networkTimeFlags", 0i64)
                    .insert("networkTimeSecs", network_secs as i64)
                    .insert("networkTimeFrac", network_frac as i64)
                    .insert("networkTimeTimelineID", timeline_id as i64);
            }
        }

        let body = body.build();

        tracing::info!("SETRATEANCHORTIME plist: {:#?}", body);
        let encoded =
            crate::protocol::plist::encode(&body).map_err(|e| AirPlayError::RtspError {
                message: format!("Failed to encode SETRATEANCHORTIME plist: {e}"),
                status_code: None,
            })?;

        self.send_command(
            crate::protocol::rtsp::Method::SetRateAnchorTime,
            Some(encoded),
            Some("application/x-apple-binary-plist".to_string()),
        )
        .await?;

        tracing::info!("SETRATEANCHORTIME accepted by device (rate={})", rate);
        Ok(())
    }

    /// Reset the `TimeAnnounce` packet counter so the next packet carries the `0x90` sync marker.
    pub fn reset_time_announce_count(&self) {
        self.time_announce_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Get the saved RTP stream position `(sequence, timestamp, nonce_counter)` for this session.
    pub async fn rtp_position(&self) -> (u16, u32, u64) {
        *self.rtp_position.lock().await
    }

    /// Save the current RTP stream position `(sequence, timestamp, nonce_counter)` for this
    /// session.
    pub async fn set_rtp_position(&self, sequence: u16, timestamp: u32, nonce_counter: u64) {
        *self.rtp_position.lock().await = (sequence, timestamp, nonce_counter);
    }

    /// Send FLUSH command to tell the device where audio playback begins.
    ///
    /// Must be called after RECORD. The `seq` and `timestamp` are the initial
    /// RTP sequence number and timestamp of the first audio packet.
    ///
    /// # Errors
    ///
    /// Returns error if RTSP request fails
    pub async fn send_flush(&self, seq: u16, timestamp: u32) -> Result<(), AirPlayError> {
        tracing::debug!(
            "Sending FLUSH request (seq={}, rtptime={})...",
            seq,
            timestamp
        );
        let flush_request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            session.flush_request(seq, timestamp)
        };
        let response = self.send_rtsp_request(&flush_request).await?;
        let status = response.status.as_u16();
        tracing::info!("FLUSH response status: {}", status);
        if !response.is_success() {
            tracing::warn!(
                "FLUSH returned non-success status {}: {} (continuing)",
                status,
                response.reason
            );
        }
        Ok(())
    }

    /// Send RTP audio packet
    ///
    /// # Errors
    ///
    /// Returns error if sockets are not connected or send fails
    pub async fn send_rtp_audio(&self, packet: &[u8]) -> Result<(), AirPlayError> {
        if packet.len() >= 4 {
            let seq = u16::from_be_bytes([packet[2], packet[3]]);
            let mut drop_list = self.drop_packets_for_test.lock().await;
            if let Some(pos) = drop_list.iter().position(|&x| x == seq) {
                drop_list.remove(pos);
                tracing::info!("Test: Dropping RTP packet seq {}", seq);
                return Ok(());
            }
        }
        // Buffered audio (AirPlay 2 type=103) uses TCP with 2-byte big-endian framing.
        // The Python AudioBuffered.serve() expects: [2-byte total size (includes the 2 bytes)]
        // [packet].
        {
            let mut tcp_guard = self.audio_tcp_stream.lock().await;
            if let Some(ref mut tcp_stream) = *tcp_guard {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "RTP packets are always well under 65535 bytes"
                )]
                let total_len = (packet.len() + 2) as u16;
                let len_bytes = total_len.to_be_bytes();
                AsyncWriteExt::write_all(tcp_stream, &len_bytes)
                    .await
                    .map_err(|e| AirPlayError::RtspError {
                        message: format!("Failed to send buffered audio length: {e}"),
                        status_code: None,
                    })?;
                AsyncWriteExt::write_all(tcp_stream, packet)
                    .await
                    .map_err(|e| AirPlayError::RtspError {
                        message: format!("Failed to send buffered audio data: {e}"),
                        status_code: None,
                    })?;
                return Ok(());
            }
        }
        let sockets = self.sockets.lock().await;
        if let Some(ref socks) = *sockets {
            socks
                .audio
                .send(packet)
                .await
                .map_err(|e| AirPlayError::RtspError {
                    message: format!("Failed to send RTP audio: {e}"),
                    status_code: None,
                })?;
            Ok(())
        } else {
            Err(AirPlayError::InvalidState {
                message: "RTP sockets not connected".to_string(),
                current_state: "Disconnected".to_string(),
            })
        }
    }

    /// Get PTP network time for `SetRateAnchorTime`.
    ///
    /// Returns `(networkTimeSecs, networkTimeFrac, networkTimeTimelineID)` in the
    /// remote master's PTP clock domain. `networkTimeFrac` uses Apple's 64-bit
    /// fixed-point format where `2^64` represents one second.
    ///
    /// Returns `None` if PTP timing is not active or clock is not synchronized.
    ///
    /// # Panics
    ///
    /// Panics if the fractional portion of the nanosecond conversion overflows a `u64`.
    /// This should practically never happen since `nanoseconds` is bounded to $< 10^9$.
    pub async fn get_ptp_network_time(&self) -> Option<(u64, u64, u64)> {
        let clock_guard = self.ptp_clock.lock().await;
        let clock = clock_guard.as_ref()?;
        let clock = clock.read().await;

        if !clock.is_synchronized() {
            return None;
        }

        // Convert our local (Unix) time to the master's PTP time domain.
        let local_now = crate::protocol::ptp::timestamp::PtpTimestamp::now();
        let master_time = clock.remote_to_local(local_now);

        let secs = master_time.seconds;
        // Convert nanoseconds to Apple's 64-bit fixed-point fraction: frac = nanos * 2^64 / 10^9
        let frac = (u128::from(master_time.nanoseconds) << 64) / 1_000_000_000u128;
        let frac = u64::try_from(frac).expect("PTP time fraction should fit in u64");

        // Use the remote master's clock ID as timeline identifier.
        let clock_id = clock
            .remote_master_clock_id()
            .unwrap_or_else(|| clock.clock_id());

        Some((secs, frac, clock_id))
    }

    /// Send PTP Time Announce control packet
    ///
    /// # Errors
    ///
    /// Returns error if sockets are not connected or send fails
    /// Send an RTCP control packet (e.g., `RetransmitResponse`)
    pub async fn send_rtcp_control(&self, packet: &[u8]) -> Result<(), AirPlayError> {
        let (sock, server_port) = {
            let sockets = self.sockets.lock().await;
            if let Some(s) = sockets.as_ref() {
                (s.control.clone(), s.server_control_port)
            } else {
                return Err(AirPlayError::Disconnected {
                    device_name: "none".to_string(),
                });
            }
        };

        let device = self.device.read().await;
        if let Some(device) = device.as_ref() {
            let addr = device.socket_addr(server_port);
            sock.send_to(packet, addr)
                .await
                .map_err(|e| AirPlayError::IoError {
                    message: format!("Failed to send RTCP control packet: {e}"),
                    source: Some(Box::new(std::io::Error::other(e))),
                })?;
            Ok(())
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Send a `TimeAnnounce` packet to the device
    ///
    /// # Errors
    ///
    /// Returns error if the sockets are not connected.
    #[allow(
        clippy::too_many_lines,
        reason = "TimeAnnounce generation is inherently long"
    )]
    pub async fn send_time_announce(
        &self,
        rtp_timestamp: u32,
        sample_rate: u32,
    ) -> Result<(), AirPlayError> {
        self.send_time_announce_at(rtp_timestamp, sample_rate, None, None)
            .await
    }

    /// Send a `TimeAnnounce` packet using optional explicit master clock timestamps
    /// (used by multi-room playback so every speaker receives the exact same anchor).
    ///
    /// # Errors
    ///
    /// Returns error if the sockets are not connected.
    #[allow(
        clippy::too_many_lines,
        reason = "TimeAnnounce generation is inherently long"
    )]
    pub async fn send_time_announce_at(
        &self,
        rtp_timestamp: u32,
        sample_rate: u32,
        ptp_nanos_override: Option<u64>,
        ntp_override: Option<crate::protocol::rtp::NtpTimestamp>,
    ) -> Result<(), AirPlayError> {
        // `ptp_timestamp` in TimeAnnounce must be in the MASTER's clock domain
        // (HomePod's custom epoch), not the local Unix epoch.  `master_now()`
        // returns `unix_now − epoch_offset` which is the master's current time
        // as estimated from the calibrated PTP offset.  Before calibration
        // (epoch not yet measured) we skip the announcement to avoid sending
        // an invalid timestamp that would confuse the HomePod's scheduler.
        let (ptp_nanos, clock_id) = {
            let clock_guard = self.ptp_clock.lock().await;
            if let Some(clock) = clock_guard.as_ref() {
                let clock = clock.read().await;
                let nanos = if let Some(override_ns) = ptp_nanos_override {
                    override_ns
                } else {
                    let master_time = if let Some(t) = clock.master_now() {
                        t
                    } else if clock.role() == PtpRole::Master {
                        crate::protocol::ptp::PtpTimestamp::now()
                    } else {
                        return Ok(()); // slave not yet calibrated
                    };
                    u64::try_from(master_time.to_nanos()).unwrap_or(0)
                };
                // Use the remote master's clock ID if available, otherwise our own.
                let id = clock
                    .remote_master_clock_id()
                    .unwrap_or_else(|| clock.clock_id());
                (nanos, id)
            } else {
                // PTP not active, fallback to NTP
                let offset_micros = self.ntp_offset.load(std::sync::atomic::Ordering::Relaxed);
                let mut ntp_time =
                    ntp_override.unwrap_or_else(crate::protocol::rtp::NtpTimestamp::now);
                if offset_micros != 0 {
                    let mut micros = ntp_time.to_micros();
                    if offset_micros > 0 {
                        #[allow(clippy::cast_sign_loss, reason = "Checked > 0")]
                        let offset_u64 = offset_micros as u64;
                        micros += offset_u64;
                    } else {
                        micros = micros.saturating_sub(offset_micros.unsigned_abs());
                    }
                    ntp_time = crate::protocol::rtp::NtpTimestamp {
                        #[allow(clippy::cast_possible_truncation, reason = "NTP seconds")]
                        seconds: (micros / 1_000_000) as u32,
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "Fraction fits in 32 bits"
                        )]
                        fraction: (((micros % 1_000_000) << 32) / 1_000_000) as u32,
                    };
                }
                let ntp_timestamp_64 =
                    (u64::from(ntp_time.seconds) << 32) | u64::from(ntp_time.fraction);

                let count = self
                    .time_announce_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if count < 3 || count % 10 == 0 {
                    tracing::info!(
                        "TimeAnnounce: rtp_ts={}, ntp_time={}.{:09} (#{count})",
                        rtp_timestamp,
                        ntp_time.seconds,
                        ntp_time.fraction,
                    );
                }

                let latency_ms = self.config.latency_ms.max(1);
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "Latency in samples fits comfortably in u32"
                )]
                let latency_samples: u32 =
                    (u64::from(sample_rate) * u64::from(latency_ms) / 1000) as u32;
                let cur_rtp_ts = rtp_timestamp.wrapping_sub(latency_samples);

                // AirPlay 2 NTP sync packet is 20 bytes:
                // [0x90|0x80, 0xD4, 0x00, 0x07, cur_pos(4), ntp_sec(4), ntp_frac(4), pos(4)]
                let mut encoded = Vec::with_capacity(20);
                encoded.push(if count == 0 { 0x90 } else { 0x80 });
                encoded.push(0xD4);
                encoded.extend_from_slice(&7u16.to_be_bytes());
                encoded.extend_from_slice(&cur_rtp_ts.to_be_bytes());
                encoded.extend_from_slice(&ntp_timestamp_64.to_be_bytes());
                encoded.extend_from_slice(&rtp_timestamp.to_be_bytes());

                let sockets = self.sockets.lock().await;
                if let Some(ref socks) = *sockets {
                    let send_res = if let Some(ref dev) = *self.device.read().await {
                        socks
                            .control
                            .send_to(&encoded, dev.socket_addr(socks.server_control_port))
                            .await
                    } else {
                        socks.control.send(&encoded).await
                    };
                    send_res.map_err(|e| AirPlayError::RtspError {
                        message: format!("Failed to send NTP TimeAnnounce: {e}"),
                        status_code: None,
                    })?;
                }
                return Ok(());
            }
        };

        let ptp_secs = ptp_nanos / 1_000_000_000;
        let ptp_subsec_nanos = (ptp_nanos % 1_000_000_000) as u32;

        // Log first few and then every 10th to avoid spam
        let count = self
            .time_announce_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count < 3 || count % 10 == 0 {
            tracing::info!(
                "TimeAnnounce: rtp_ts={}, ptp_time={}.{:09}, clock=0x{:016X} (#{count})",
                rtp_timestamp,
                ptp_secs,
                ptp_subsec_nanos,
                clock_id,
            );
        }

        // Match OwnTone's sync_packet_ptp_make:
        //   bytes 4..8:  cur_pos (RTP timestamp playing right now = rtp_ts - latency)
        //   bytes 8..16: master PTP time in nanoseconds
        //   bytes 16..20: earliest playable RTP timestamp (rtp_ts - latencyMin)
        //   bytes 20..28: master clock ID
        let latency_ms = self.config.latency_ms.max(1);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Latency in samples fits comfortably in u32"
        )]
        let latency_samples: u32 = (u64::from(sample_rate) * u64::from(latency_ms) / 1000) as u32;
        let cur_rtp_ts = rtp_timestamp.wrapping_sub(latency_samples);
        let earliest_rtp_ts = rtp_timestamp.wrapping_sub(latency_samples.min(11025));

        let packet = crate::protocol::rtp::ControlPacket::TimeAnnouncePtp {
            rtp_timestamp: cur_rtp_ts,
            ptp_timestamp: ptp_nanos,
            rtp_timestamp_next: earliest_rtp_ts,
            clock_identity: clock_id,
        };

        let mut encoded = packet.encode();
        if count == 0 && !encoded.is_empty() {
            // Set stream-start marker (0x90) on the first TimeAnnounce packet
            encoded[0] = 0x90;
        }

        let sockets = self.sockets.lock().await;
        if let Some(ref socks) = *sockets {
            let send_res = if let Some(ref dev) = *self.device.read().await {
                socks
                    .control
                    .send_to(&encoded, dev.socket_addr(socks.server_control_port))
                    .await
            } else {
                socks.control.send(&encoded).await
            };
            send_res.map_err(|e| AirPlayError::RtspError {
                message: format!("Failed to send TimeAnnounce: {e}"),
                status_code: None,
            })?;
        }

        Ok(())
    }

    /// Send an arbitrary RTSP command
    ///
    /// # Errors
    ///
    /// Returns error if command creation or sending fails
    pub async fn send_command(
        &self,
        method: Method,
        body: Option<Vec<u8>>,
        content_type: Option<String>,
    ) -> Result<Vec<u8>, AirPlayError> {
        let request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;

            match method {
                Method::Play => {
                    let body = body.unwrap_or_default();
                    let content_type = content_type
                        .unwrap_or_else(|| "application/x-apple-binary-plist".to_string());
                    session.play_request(&content_type, body)
                }
                Method::SetParameter => {
                    let body = body.unwrap_or_default();
                    let content_type = content_type
                        .unwrap_or_else(|| "application/x-apple-binary-plist".to_string());
                    session.set_parameter_request(&content_type, body)
                }
                Method::GetParameter => {
                    session.get_parameter_request(content_type.as_deref(), body)
                }
                Method::Flush => session.flush_request(0, 0),
                Method::Teardown => session.teardown_request(),
                Method::Pause => session.pause_request(),
                Method::FlushBuffered => {
                    let body = body.unwrap_or_default();
                    let content_type = content_type
                        .unwrap_or_else(|| "application/x-apple-binary-plist".to_string());
                    session.flush_buffered_request(&content_type, body)
                }
                Method::SetRateAnchorTime => {
                    let body = body.unwrap_or_default();
                    let content_type = content_type
                        .unwrap_or_else(|| "application/x-apple-binary-plist".to_string());
                    session.set_rate_anchor_time_request(&content_type, body)
                }
                _ => {
                    return Err(AirPlayError::InvalidParameter {
                        name: "method".to_string(),
                        message: format!("Unsupported method for send_command: {method:?}"),
                    });
                }
            }
        };

        let response = self.send_rtsp_request(&request).await?;

        // Log error response bodies for debugging
        if !response.is_success() && response.body.is_empty() {
            tracing::warn!(
                "{} failed: {} {} (no body in error response)",
                method.as_str(),
                response.status.as_u16(),
                response.reason
            );
        }
        if !response.is_success() && !response.body.is_empty() {
            // Try to decode as binary plist first, fall back to raw display
            if let Ok(plist_val) = crate::protocol::plist::decode(&response.body) {
                tracing::warn!(
                    "{} error response body (plist): {:#?}",
                    method.as_str(),
                    plist_val
                );
            } else if let Ok(text) = std::str::from_utf8(&response.body) {
                tracing::warn!("{} error response body (text): {}", method.as_str(), text);
            } else {
                tracing::warn!(
                    "{} error response body ({} bytes): {:02X?}",
                    method.as_str(),
                    response.body.len(),
                    &response.body[..response.body.len().min(200)]
                );
            }
        }

        // Update session state
        {
            let mut session_guard = self.rtsp_session.lock().await;
            if let Some(session) = session_guard.as_mut() {
                session.process_response(method, &response).map_err(|e| {
                    AirPlayError::RtspError {
                        message: e,
                        status_code: Some(response.status.as_u16()),
                    }
                })?;
            }
        }

        Ok(response.body)
    }

    /// Send a POST request (for DACP or other controls)
    ///
    /// # Errors
    ///
    /// Returns error if command creation or sending fails
    pub async fn send_post_command(
        &self,
        path: &str,
        body: Option<Vec<u8>>,
        content_type: Option<String>,
    ) -> Result<Vec<u8>, AirPlayError> {
        let request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;

            let body = body.unwrap_or_default();
            let content_type =
                content_type.unwrap_or_else(|| "application/x-apple-binary-plist".to_string());
            session.post_request(path, &content_type, body)
        };

        let response = self.send_rtsp_request(&request).await?;

        // Update session state
        {
            let mut session_guard = self.rtsp_session.lock().await;
            if let Some(session) = session_guard.as_mut() {
                session
                    .process_response(Method::Post, &response)
                    .map_err(|e| AirPlayError::RtspError {
                        message: e,
                        status_code: Some(response.status.as_u16()),
                    })?;
            }
        }

        Ok(response.body)
    }

    /// Send a GET request
    ///
    /// # Errors
    ///
    /// Returns error if command creation or sending fails
    pub async fn send_get_command(&self, path: &str) -> Result<Vec<u8>, AirPlayError> {
        let request = {
            let mut session_guard = self.rtsp_session.lock().await;
            let session = session_guard
                .as_mut()
                .ok_or_else(|| AirPlayError::InvalidState {
                    message: "No RTSP session".to_string(),
                    current_state: "None".to_string(),
                })?;
            session.get_request(path)
        };

        let response = self.send_rtsp_request(&request).await?;

        // Log response
        if let Ok(s) = std::str::from_utf8(&response.body) {
            tracing::debug!("GET {} response:\n{}", path, s);
        }

        Ok(response.body)
    }

    /// Disconnect from device
    ///
    /// # Errors
    ///
    /// Returns error if disconnection fails
    pub async fn disconnect(&self) -> Result<(), AirPlayError> {
        self.disconnect_with_reason(DisconnectReason::UserRequested)
            .await
    }

    /// Disconnect with a specific reason
    ///
    /// # Errors
    ///
    /// Returns error if disconnection sequence fails (e.g. TEARDOWN failure), though the connection
    /// will be closed regardless.
    pub async fn disconnect_with_reason(
        &self,
        reason: DisconnectReason,
    ) -> Result<(), AirPlayError> {
        let device = self.device.read().await.clone();

        // Send TEARDOWN if connected
        if self.state().await == ConnectionState::Connected {
            let request = {
                let mut session = self.rtsp_session.lock().await;
                session.as_mut().map(RtspSession::teardown_request)
            };

            if let Some(request) = request {
                let _ = self.send_rtsp_request(&request).await;
            }
        }

        // Stop PTP handler if running
        self.stop_ptp().await;

        // Stop event channel drain task
        if let Some(task) = self.event_task.lock().await.take() {
            task.abort();
        }

        // Stop NTP timing responder task
        self.ntp_timing_task.lock().await.take();

        // Reset per-session recording, capability, and RTP position state
        self.is_recording
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self.rtp_position.lock().await = (0, 0, 0);
        *self.receiver_capabilities.write().await = None;
        *self.negotiated_params.write().await = None;

        // Close connection
        *self.stream.lock().await = None;
        *self.sockets.lock().await = None;
        *self.audio_tcp_stream.lock().await = None;
        *self.rtsp_session.lock().await = None;
        *self.session_keys.lock().await = None;

        self.set_state(ConnectionState::Disconnected).await;

        if let Some(device) = device {
            self.send_event(ConnectionEvent::Disconnected { device, reason });
        }

        Ok(())
    }

    /// Set connection state and emit event
    async fn set_state(&self, new_state: ConnectionState) {
        let old_state = {
            let mut state = self.state.write().await;
            let old = *state;
            *state = new_state;
            old
        };

        if old_state != new_state {
            self.send_event(ConnectionEvent::StateChanged {
                old: old_state,
                new: new_state,
            });
        }
    }

    /// Send an event
    fn send_event(&self, event: ConnectionEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Subscribe to connection events
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ConnectionEvent> {
        self.event_tx.subscribe()
    }

    /// Determine if high resolution audio should be used.
    async fn should_use_hires(&self) -> bool {
        if !self.config.prefer_hires_audio {
            return false;
        }
        let device_guard = self.device.read().await;
        device_guard
            .as_ref()
            .is_some_and(|d| d.capabilities.supports_hires_audio)
    }

    /// Determine if PTP should be used based on config and device capabilities.
    async fn should_use_ptp(&self) -> bool {
        match self.config.timing_protocol {
            TimingProtocol::Ptp => true,
            TimingProtocol::Ntp => false,
            TimingProtocol::Auto => {
                // Use PTP if the device supports it (AirPlay 2 devices)
                let device_guard = self.device.read().await;
                device_guard
                    .as_ref()
                    .is_some_and(|d| d.supports_ptp() || d.supports_airplay2())
            }
        }
    }

    /// Bind a UDP socket to a specific port with `SO_REUSEADDR` so we can share
    /// the port with other processes (e.g. a previous run or Windows Time service).
    ///
    /// Uses the `socket2` crate to set socket options before binding.
    ///
    /// Binds an IPv4 wildcard socket (`0.0.0.0:{port}`).  PTP for `AirPlay` 2 is
    /// exclusively over IPv4, so there is no benefit to a dual-stack IPv6 socket
    /// here, and on Windows a dual-stack socket cannot call `send_to` with a plain
    /// `SocketAddr::V4` address (it would need the IPv4-mapped form `::ffff:x.x.x.x`),
    /// which would require changes throughout every send site.  Using IPv4 directly
    /// is correct and portable.  No `unwrap()` calls are used — `SocketAddr` is
    /// constructed directly and all error paths propagate via `?`.
    pub(crate) fn bind_ptp_port(port: u16, is_ipv6: bool) -> std::io::Result<UdpSocket> {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

        use socket2::{Domain, Protocol, Socket, Type};

        let (domain, addr) = if is_ipv6 {
            (
                Domain::IPV6,
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
            )
        } else {
            (
                Domain::IPV4,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
            )
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        // Allow binding even if another process already holds the port.
        sock.set_reuse_address(true)?;
        // Non-blocking is required for tokio.
        sock.set_nonblocking(true)?;
        sock.bind(&addr.into())?;
        let std_sock: std::net::UdpSocket = sock.into();
        UdpSocket::from_std(std_sock)
    }

    /// Try to bind a UDP socket to an ephemeral port, trying multiple addresses.
    ///
    /// This helper attempts to bind to:
    /// 1. `0.0.0.0:0` (IPv4 any)
    /// 2. `127.0.0.1:0` (IPv4 localhost)
    /// 3. `[::]:0` (IPv6 any)
    ///
    /// This provides robustness against environments with restricted networking (like some CI
    /// runners).
    async fn bind_ephemeral_socket_for(is_ipv6: bool) -> std::io::Result<UdpSocket> {
        if is_ipv6 {
            return UdpSocket::bind("[::]:0").await;
        }
        Self::bind_ephemeral_socket().await
    }

    async fn bind_ephemeral_socket() -> std::io::Result<UdpSocket> {
        // Try IPv4 Any
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
            return Ok(sock);
        }

        // Try IPv4 Localhost (sometimes required if 0.0.0.0 is restricted)
        if let Ok(sock) = UdpSocket::bind("127.0.0.1:0").await {
            return Ok(sock);
        }

        // Try IPv6 Any
        UdpSocket::bind("[::]:0").await
    }

    /// Start the PTP node as a background task.
    ///
    /// Uses a unified `PtpNode` that supports both master and slave roles.
    /// The node starts as master (sending Sync to the device) but will
    /// switch to slave if the device announces with a better priority
    /// (e.g. `HomePod` acting as grandmaster).
    ///
    /// `AirPlay` 2 PTP uses standard IEEE 1588 ports:
    /// - Port 319 for event messages (Sync, `Delay_Req`)
    /// - Port 320 for general messages (`Follow_Up`, `Delay_Resp`)
    ///
    /// These are privileged ports requiring elevated/administrator access.
    /// If binding fails, PTP will not start — the device will not play audio.
    #[allow(
        clippy::too_many_lines,
        reason = "Handles both PTP master and slave setup with port fallbacks"
    )]
    async fn start_ptp_master(
        &self,
        _timing_socket: &UdpSocket,
        device: &AirPlayDevice,
        _server_timing_port: u16,
        clock_id: u64,
        device_clock_port: Option<u16>,
    ) {
        use crate::protocol::ptp::handler::{
            PTP_EVENT_PORT, PTP_GENERAL_PORT, PtpMasterHandler, PtpSlaveHandler,
        };

        // If a shared multi-room PTP master was provided, register this device
        // with it instead of binding duplicate PTP ports 319/320.
        if let Some((_, ref shared_clock, ref slave_tx)) = self.shared_ptp {
            let event_addr = device.socket_addr(PTP_EVENT_PORT);
            let general_addr = device.socket_addr(PTP_GENERAL_PORT);
            let _ = slave_tx.send((event_addr, general_addr));
            *self.ptp_clock.lock().await = Some(shared_clock.clone());
            tracing::info!(
                "Registered {} with shared multi-room PTP master (clock_id=0x{:016X})",
                device.name,
                clock_id
            );
            return;
        }

        let device_ip = device.address();
        let is_ipv6 = device_ip.is_ipv6();

        // If the device advertised a grandmaster ClockID in SETUP Step 1 (e.g. HomePod),
        // act as PTP slave to sync to its clock. Otherwise (e.g. AirPort Express), act as
        // PTP master and send Announce/Sync/Follow_Up to the device.
        let device_is_grandmaster = self.device_clock_id.lock().await.is_some();
        let role = if device_is_grandmaster {
            PtpRole::Slave
        } else {
            PtpRole::Master
        };
        let clock = create_shared_clock(clock_id, role);

        // Bind to standard PTP event port (319).
        // Use SO_REUSEADDR so we can bind even when another process (e.g. Windows Time
        // or a previous run) already holds the port.  This is safe here because we are
        // the only consumer of PTP in this application.
        let ptp_event_socket = match Self::bind_ptp_port(PTP_EVENT_PORT, is_ipv6) {
            Ok(sock) => {
                tracing::info!("PTP event socket bound to port {}", PTP_EVENT_PORT);
                sock
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to bind PTP event port {} ({}); falling back to ephemeral port. NOTE: \
                     Delay_Resp will NOT be received — PTP will not sync! Stop any process using \
                     port {} (e.g. Windows Time service).",
                    PTP_EVENT_PORT,
                    e,
                    PTP_EVENT_PORT
                );
                match Self::bind_ephemeral_socket_for(is_ipv6).await {
                    Ok(sock) => sock,
                    Err(e) => {
                        tracing::error!("Failed to bind fallback PTP event socket: {}", e);
                        return;
                    }
                }
            }
        };

        // Bind to standard PTP general port (320).
        let ptp_general_socket = match Self::bind_ptp_port(PTP_GENERAL_PORT, is_ipv6) {
            Ok(sock) => {
                tracing::info!("PTP general socket bound to port {}", PTP_GENERAL_PORT);
                Some(Arc::new(sock))
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to bind PTP general port {} ({}); falling back to ephemeral port.",
                    PTP_GENERAL_PORT,
                    e
                );
                match Self::bind_ephemeral_socket_for(is_ipv6).await {
                    Ok(sock) => Some(Arc::new(sock)),
                    Err(e) => {
                        tracing::error!("Failed to bind fallback PTP general socket: {}", e);
                        return;
                    }
                }
            }
        };

        let ptp_event_socket = Arc::new(ptp_event_socket);

        let config = PtpHandlerConfig {
            clock_id,
            role,
            // Apple AirPlay 2 PTP sends Sync at ~4-8 Hz so slaves lock within ~250ms.
            sync_interval: std::time::Duration::from_millis(250),
            delay_req_interval: std::time::Duration::from_millis(200),
            recv_buf_size: 512,
            use_airplay_format: false,
        };

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let peer_event_addr = device.socket_addr(PTP_EVENT_PORT);
        let peer_general_addr = device.socket_addr(PTP_GENERAL_PORT);
        let clock_port_addr = device_clock_port.map(|cp| device.socket_addr(cp));

        let handler_clock = clock.clone();

        if role == PtpRole::Master {
            tokio::spawn(async move {
                let mut handler = PtpMasterHandler::new(
                    ptp_event_socket,
                    ptp_general_socket,
                    handler_clock,
                    config,
                );
                handler.add_slave(peer_event_addr);
                handler.add_general_slave(peer_general_addr);
                tracing::info!(
                    "PTP master handler started (clock_id=0x{:016X}, slave={})",
                    clock_id,
                    peer_event_addr
                );
                if let Err(e) = handler.run(shutdown_rx).await {
                    tracing::error!("PTP master handler error: {}", e);
                }
                tracing::info!("PTP master handler stopped");
            });
        } else {
            tokio::spawn(async move {
                let mut handler = PtpSlaveHandler::new(
                    ptp_event_socket,
                    ptp_general_socket,
                    handler_clock,
                    config,
                    peer_event_addr,
                );

                // If device advertised ClockPorts, try sending Delay_Req there too.
                // The HomePod routes Delay_Resp to the ClockPorts-registered port.
                if let Some(addr) = clock_port_addr {
                    tracing::info!(
                        "PTP slave: Setting ClockPorts address {} for Delay_Req",
                        addr
                    );
                    handler.set_clock_port_addr(addr);
                }

                tracing::info!(
                    "PTP slave handler started (clock_id=0x{:016X}, master={})",
                    clock_id,
                    peer_event_addr
                );
                if let Err(e) = handler.run(shutdown_rx).await {
                    tracing::error!("PTP slave handler error: {}", e);
                }
                tracing::info!("PTP slave handler stopped");
            });
        }

        *self.ptp_clock.lock().await = Some(clock);
        *self.ptp_shutdown_tx.lock().await = Some(shutdown_tx);
        *self.ptp_active.write().await = true;

        tracing::info!(
            "PTP timing started as {:?} with peer {} (event port {}, general port {})",
            role,
            device_ip,
            PTP_EVENT_PORT,
            PTP_GENERAL_PORT
        );
    }

    /// Stop the PTP master handler if running.
    async fn stop_ptp(&self) {
        if let Some(tx) = self.ptp_shutdown_tx.lock().await.take() {
            let _ = tx.send(true);
            tracing::info!("PTP master handler shutdown signal sent");
        }
        *self.ptp_clock.lock().await = None;
        *self.device_clock_id.lock().await = None;
        *self.ptp_active.write().await = false;
    }

    /// Get the shared PTP clock, if PTP timing is active.
    pub async fn ptp_clock(&self) -> Option<SharedPtpClock> {
        self.ptp_clock.lock().await.clone()
    }

    /// Get the device's PTP clock ID (from SETUP Step 1 timingPeerInfo).
    pub async fn device_clock_id(&self) -> Option<u64> {
        *self.device_clock_id.lock().await
    }

    /// Check if PTP timing is active for the current connection.
    pub async fn is_ptp_active(&self) -> bool {
        *self.ptp_active.read().await
    }

    /// Check if PTP clock is synchronized (has received enough measurements).
    pub async fn is_ptp_synchronized(&self) -> bool {
        let clock_guard = self.ptp_clock.lock().await;
        if let Some(clock) = clock_guard.as_ref() {
            clock.read().await.is_synchronized()
        } else {
            false
        }
    }

    fn parse_transport_ports(transport_header: &str) -> Result<(u16, u16, u16), AirPlayError> {
        let mut server_audio_port = 0;
        let mut server_ctrl_port = 0;
        let mut server_time_port = 0;

        for part in transport_header.split(';') {
            if let Some((key, value)) = part.trim().split_once('=') {
                if let Ok(port) = value.parse::<u16>() {
                    match key {
                        "server_port" => server_audio_port = port,
                        "control_port" => server_ctrl_port = port,
                        "timing_port" => server_time_port = port,
                        _ => {}
                    }
                }
            }
        }

        if server_audio_port == 0 {
            return Err(AirPlayError::RtspError {
                message: "Could not determine server audio port".to_string(),
                status_code: None,
            });
        }

        Ok((server_audio_port, server_ctrl_port, server_time_port))
    }
}
