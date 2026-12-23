//! Synchronized multi-room `AirPlay` 2 playback across multiple speakers.
//!
//! [`MultiRoomPlayer`] coordinates multiple [`ConnectionManager`] sessions so
//! that every speaker shares:
//!
//! 1. One `groupUUID` in `SETUP Step 1`.
//! 2. One master clock — either a single shared [`PtpMasterHandler`] on ports 319/320 (PTP mode) or
//!    the host's wall clock (NTP mode).
//! 3. One lockstep RTP timeline — audio is read and encoded once, then encrypted per-speaker at the
//!    exact same `(sequence, timestamp)` and anchored with identical `TimeAnnounce` master
//!    timestamps.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, RwLock, mpsc, watch};

use crate::audio::aac_encoder::AacEncoder;
use crate::audio::{
    AudioCodec, AudioFormat, AudioRingBuffer, ChannelConfig, SampleFormat, SampleRate,
};
use crate::connection::{ConnectionEvent, ConnectionManager};
use crate::control::volume::{Volume, VolumeController};
use crate::error::AirPlayError;
use crate::group::GroupId;
use crate::protocol::ptp::handler::{
    PTP_EVENT_PORT, PTP_GENERAL_PORT, PtpMasterHandler, SharedPtpClock,
};
use crate::protocol::ptp::{PtpHandlerConfig, PtpRole, PtpTimestamp, create_shared_clock};
use crate::protocol::rtp::packet_buffer::{BufferedPacket, PacketBuffer};
use crate::protocol::rtp::{NtpTimestamp, RtpCodec};
use crate::streaming::{AudioSource, PcmStreamer, ResamplingSource};
use crate::types::{AirPlayConfig, AirPlayDevice, TimingProtocol};

/// `JoinHandle` wrapper that aborts its task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Commands for an active multi-room streaming loop.
enum MultiRoomCommand {
    Pause,
    Resume,
    Stop,
    AddMember(Arc<MultiRoomMember>),
    RemoveMember(String),
}

/// Shared PTP master state owned by a [`MultiRoomPlayer`].
struct SharedPtpMaster {
    clock_id: u64,
    is_ipv6: bool,
    clock: SharedPtpClock,
    slave_tx: mpsc::UnboundedSender<(SocketAddr, SocketAddr)>,
    synced_peers: Arc<RwLock<HashSet<IpAddr>>>,
    shutdown_tx: watch::Sender<bool>,
    _task: AbortOnDrop,
}

impl Drop for SharedPtpMaster {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// A single connected speaker in a multi-room group.
struct MultiRoomMember {
    device: AirPlayDevice,
    connection: Arc<ConnectionManager>,
    volume: VolumeController,
    rtp_codec: Mutex<RtpCodec>,
    packet_buffer: Mutex<PacketBuffer>,
    _keep_alive: AbortOnDrop,
}

/// Synchronized multi-room `AirPlay` 2 player.
pub struct MultiRoomPlayer {
    config: AirPlayConfig,
    group_id: GroupId,
    group_uuid: String,
    members: Arc<std::sync::RwLock<Vec<Arc<MultiRoomMember>>>>,
    ptp_master: Option<SharedPtpMaster>,
    /// Whether 48 kHz high-resolution audio was negotiated for the connected group.
    negotiated_hires: bool,
    /// Active command sender for pause/resume/stop/membership while `stream_audio` runs.
    active_cmd_tx: Arc<std::sync::RwLock<Option<mpsc::UnboundedSender<MultiRoomCommand>>>>,
    /// Tracks whether playback is currently playing (not paused).
    is_playing: Arc<std::sync::atomic::AtomicBool>,
    /// Prevents overlapping `stream_audio` calls while allowing `&self` controls.
    stream_lock: Mutex<()>,
}

/// Clonable control handle for pausing, resuming, stopping, or adjusting volume
/// while [`MultiRoomPlayer::stream_audio`] is actively running.
#[derive(Clone)]
pub struct MultiRoomControl {
    members: Arc<std::sync::RwLock<Vec<Arc<MultiRoomMember>>>>,
    active_cmd_tx: Arc<std::sync::RwLock<Option<mpsc::UnboundedSender<MultiRoomCommand>>>>,
    is_playing: Arc<std::sync::atomic::AtomicBool>,
}

impl MultiRoomControl {
    /// Return whether multi-room playback is currently active (not paused/stopped).
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.is_playing.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set the volume on all speakers in the group (0.0 - 1.0) in parallel.
    ///
    /// # Errors
    ///
    /// Returns the first error if any speaker rejects the volume command.
    pub async fn set_group_volume(&self, level: f32) -> Result<(), AirPlayError> {
        let vol = Volume::new(level);
        let members = self.members.read().map(|g| g.clone()).unwrap_or_default();
        let futs = members.iter().map(|m| m.volume.set(vol));
        for res in futures::future::join_all(futs).await {
            res?;
        }
        Ok(())
    }

    /// Set the volume on a specific speaker by device ID or name (0.0 - 1.0).
    ///
    /// # Errors
    ///
    /// Returns an error if the speaker is not in the group or the command fails.
    pub async fn set_member_volume(
        &self,
        device_id_or_name: &str,
        level: f32,
    ) -> Result<(), AirPlayError> {
        let member = self
            .members
            .read()
            .ok()
            .and_then(|members| {
                members
                    .iter()
                    .find(|m| {
                        m.device.id == device_id_or_name
                            || m.device.name.eq_ignore_ascii_case(device_id_or_name)
                    })
                    .cloned()
            })
            .ok_or_else(|| AirPlayError::DeviceNotFound {
                device_id: device_id_or_name.to_string(),
            })?;
        member.volume.set(Volume::new(level)).await
    }

    /// Pause synchronized multi-room playback across all speakers.
    ///
    /// # Errors
    ///
    /// Returns an error if no stream is active.
    pub async fn pause(&self) -> Result<(), AirPlayError> {
        let cmd_tx = self.active_cmd_tx.read().ok().and_then(|g| g.clone());
        if let Some(tx) = cmd_tx {
            tx.send(MultiRoomCommand::Pause)
                .map_err(|_| AirPlayError::InvalidState {
                    message: "Multi-room streamer not running".to_string(),
                    current_state: "idle".to_string(),
                })?;
            tokio::task::yield_now().await;
            Ok(())
        } else {
            Err(AirPlayError::InvalidState {
                message: "No active multi-room stream".to_string(),
                current_state: "idle".to_string(),
            })
        }
    }

    /// Resume synchronized multi-room playback across all speakers.
    ///
    /// # Errors
    ///
    /// Returns an error if no stream is active.
    pub async fn play(&self) -> Result<(), AirPlayError> {
        let cmd_tx = self.active_cmd_tx.read().ok().and_then(|g| g.clone());
        if let Some(tx) = cmd_tx {
            tx.send(MultiRoomCommand::Resume)
                .map_err(|_| AirPlayError::InvalidState {
                    message: "Multi-room streamer not running".to_string(),
                    current_state: "idle".to_string(),
                })?;
            tokio::task::yield_now().await;
            Ok(())
        } else {
            Err(AirPlayError::InvalidState {
                message: "No active multi-room stream".to_string(),
                current_state: "idle".to_string(),
            })
        }
    }

    /// Stop active multi-room streaming.
    pub async fn stop(&self) {
        let cmd_tx = self.active_cmd_tx.read().ok().and_then(|g| g.clone());
        if let Some(tx) = cmd_tx {
            let _ = tx.send(MultiRoomCommand::Stop);
            tokio::task::yield_now().await;
        }
    }
}

/// RAII guard that clears `active_cmd_tx` and `is_playing` if `stream_audio` exits or is cancelled.
struct CmdGuard {
    slot: Arc<std::sync::RwLock<Option<mpsc::UnboundedSender<MultiRoomCommand>>>>,
    is_playing: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for CmdGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.write() {
            *guard = None;
        }
        self.is_playing
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

impl MultiRoomPlayer {
    /// Create a new multi-room player with the given configuration.
    #[must_use]
    pub fn new(config: AirPlayConfig) -> Self {
        let group_id = GroupId::new();
        let raw = group_id.as_str();
        // Format 32-hex GroupId as standard 8-4-4-4-12 UUID string for AirPlay 2 groupUUID.
        let group_uuid = if raw.len() == 32 {
            format!(
                "{}-{}-{}-{}-{}",
                &raw[0..8],
                &raw[8..12],
                &raw[12..16],
                &raw[16..20],
                &raw[20..32]
            )
        } else {
            raw.to_string()
        };

        Self {
            config,
            group_id,
            group_uuid,
            members: Arc::new(std::sync::RwLock::new(Vec::new())),
            ptp_master: None,
            negotiated_hires: false,
            active_cmd_tx: Arc::new(std::sync::RwLock::new(None)),
            is_playing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stream_lock: Mutex::new(()),
        }
    }

    /// Return a clonable [`MultiRoomControl`] handle that can pause, resume,
    /// stop, or adjust volume concurrently while [`Self::stream_audio`] runs.
    #[must_use]
    pub fn control(&self) -> MultiRoomControl {
        MultiRoomControl {
            members: self.members.clone(),
            active_cmd_tx: self.active_cmd_tx.clone(),
            is_playing: self.is_playing.clone(),
        }
    }

    /// Return the group's [`GroupId`].
    #[must_use]
    pub fn group_id(&self) -> &GroupId {
        &self.group_id
    }

    /// Return the formatted `groupUUID` shared across all speakers.
    #[must_use]
    pub fn group_uuid(&self) -> &str {
        &self.group_uuid
    }

    /// Return the number of connected speakers.
    #[must_use]
    pub fn member_count(&self) -> usize {
        self.members.read().map_or(0, |g| g.len())
    }

    /// Return the connected devices.
    #[must_use]
    pub fn devices(&self) -> Vec<AirPlayDevice> {
        self.members
            .read()
            .map(|g| g.iter().map(|m| m.device.clone()).collect())
            .unwrap_or_default()
    }

    /// Determine whether every speaker in `devices` can share a 48 kHz session.
    pub(crate) fn negotiate_group_hires(config: &AirPlayConfig, devices: &[AirPlayDevice]) -> bool {
        config.prefer_hires_audio
            && !devices.is_empty()
            && devices.iter().all(|d| d.capabilities.supports_hires_audio)
    }

    /// Connect to all `devices` in parallel, sharing one `groupUUID` and one
    /// master clock (a single [`PtpMasterHandler`] in PTP mode, or the host
    /// wall clock in NTP mode).
    ///
    /// # Errors
    ///
    /// Returns an error if `devices` is empty or any speaker fails to connect.
    #[allow(
        clippy::too_many_lines,
        reason = "Coordinates parallel connection, shared PTP sync wait, and keep-alive setup"
    )]
    pub async fn connect_all(&mut self, devices: &[AirPlayDevice]) -> Result<(), AirPlayError> {
        if devices.is_empty() {
            return Err(AirPlayError::InvalidParameter {
                name: "devices".to_string(),
                message: "At least one device is required for multi-room playback".to_string(),
            });
        }

        // Disconnect any previous session cleanly.
        if self.member_count() > 0 {
            let _ = self.disconnect_all().await;
        }

        // Negotiate the common sample rate BEFORE connecting so every member's
        // SETUP session agrees on 44.1 kHz vs 48 kHz. Multi-room streaming
        // uses realtime UDP (type=96) + synchronized TimeAnnounce, so override
        // Buffered mode to Realtime here.
        let group_hires = Self::negotiate_group_hires(&self.config, devices);
        let mut member_config = self.config.clone();
        member_config.prefer_hires_audio = group_hires;
        member_config.auto_negotiate_format = false;
        if member_config.stream_mode != crate::types::AudioStreamMode::Realtime {
            tracing::warn!(
                "MultiRoomPlayer uses realtime UDP (type=96); overriding AudioStreamMode::{:?} to \
                 Realtime",
                member_config.stream_mode
            );
            member_config.stream_mode = crate::types::AudioStreamMode::Realtime;
        }
        if member_config.bit_depth != 16 {
            tracing::warn!(
                "MultiRoomPlayer currently encodes 16-bit audio; overriding bit_depth={} to 16",
                member_config.bit_depth
            );
            member_config.bit_depth = 16;
        }

        let use_ptp = self.config.timing_protocol != TimingProtocol::Ntp
            && devices.iter().any(AirPlayDevice::supports_airplay2);

        let is_ipv6 = devices.first().is_some_and(|d| d.address().is_ipv6());

        // Start one shared PTP master handler for all speakers in PTP mode.
        let shared_ptp_args = if use_ptp {
            if !devices.iter().all(|d| d.address().is_ipv6() == is_ipv6) {
                return Err(AirPlayError::InvalidParameter {
                    name: "devices".to_string(),
                    message: "Mixed IPv4 and IPv6 speakers are not supported in shared PTP mode; \
                              use TimingProtocol::Ntp or matching address families"
                        .to_string(),
                });
            }
            let master = Self::start_shared_ptp_master(is_ipv6)?;
            let args = (
                master.clock_id,
                master.clock.clone(),
                master.slave_tx.clone(),
            );
            self.ptp_master = Some(master);
            Some(args)
        } else {
            None
        };

        // Connect to all speakers concurrently so SRP pairing (~3s) runs in parallel.
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, device) in devices.iter().cloned().enumerate() {
            let mut cm = ConnectionManager::new(member_config.clone())
                .with_group_uuid(self.group_uuid.clone());
            if let Some((cid, ref clock, ref tx)) = shared_ptp_args {
                cm = cm.with_shared_ptp(cid, clock.clone(), tx.clone());
            }
            let cm = Arc::new(cm);
            join_set.spawn(async move {
                cm.connect(&device).await?;
                Ok::<(usize, AirPlayDevice, Arc<ConnectionManager>), AirPlayError>((
                    idx, device, cm,
                ))
            });
        }

        let mut connected: Vec<(usize, AirPlayDevice, Arc<ConnectionManager>)> =
            Vec::with_capacity(devices.len());
        let mut first_err: Option<AirPlayError> = None;

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(item)) => connected.push(item),
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(AirPlayError::InternalError {
                            message: format!("Multi-room connect task failed: {e}"),
                        });
                    }
                }
            }
        }

        if let Some(err) = first_err {
            // Clean up any partial connections and the shared PTP master.
            for (_, _, cm) in connected {
                let _ = cm.disconnect().await;
            }
            self.ptp_master = None;
            return Err(err);
        }

        // Preserve caller's device ordering.
        connected.sort_by_key(|(idx, _, _)| *idx);

        // Wait for all speakers to complete at least one Delay_Req/Delay_Resp with our master.
        if let Some(ref master) = self.ptp_master {
            let peer_ips: Vec<IpAddr> = connected.iter().map(|(_, d, _)| d.address()).collect();
            let start = tokio::time::Instant::now();
            let max_wait = Duration::from_secs(2);
            loop {
                let synced = master.synced_peers.read().await;
                if peer_ips.iter().all(|ip| synced.contains(ip)) {
                    tracing::info!(
                        "All {} multi-room speakers PTP-synchronized in {:.0}ms",
                        peer_ips.len(),
                        start.elapsed().as_secs_f64() * 1000.0
                    );
                    break;
                }
                drop(synced);
                if start.elapsed() > max_wait {
                    let synced = master.synced_peers.read().await;
                    tracing::warn!(
                        "Multi-room PTP sync timeout after 2s ({}/{} speakers synced) — proceeding",
                        peer_ips.iter().filter(|ip| synced.contains(ip)).count(),
                        peer_ips.len()
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // Build member handles with per-speaker encryption keys and keep-alive tasks.
        let mut members = Vec::with_capacity(connected.len());
        for (_, device, cm) in connected {
            members.push(Self::build_member(device, cm).await);
        }

        self.negotiated_hires = group_hires;
        if let Ok(mut guard) = self.members.write() {
            *guard = members;
        }
        Ok(())
    }

    /// Build a [`MultiRoomMember`] with its ChaCha20-Poly1305 key, keep-alive
    /// task, volume controller, and retransmission ring buffer.
    async fn build_member(
        device: AirPlayDevice,
        cm: Arc<ConnectionManager>,
    ) -> Arc<MultiRoomMember> {
        let mut codec = RtpCodec::new(rand::random());
        if let Some(key) = cm.encryption_key().await {
            codec.set_chacha_encryption(key);
        }
        let ka_cm = cm.clone();
        let keep_alive = AbortOnDrop(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.tick().await;
            loop {
                interval.tick().await;
                let ka_ok = match ka_cm.send_feedback().await {
                    Ok(_) => true,
                    Err(AirPlayError::RtspError {
                        status_code: Some(404 | 405 | 501),
                        ..
                    }) => ka_cm.send_get_command("/info").await.is_ok(),
                    Err(_) => false,
                };
                if !ka_ok {
                    break;
                }
            }
        }));
        let volume = VolumeController::new(cm.clone());
        Arc::new(MultiRoomMember {
            device,
            connection: cm,
            volume,
            rtp_codec: Mutex::new(codec),
            packet_buffer: Mutex::new(PacketBuffer::new(PacketBuffer::DEFAULT_SIZE)),
            _keep_alive: keep_alive,
        })
    }

    /// Dynamically connect and add a speaker to an already-connected multi-room
    /// group, even while [`Self::stream_audio`] is actively playing.
    ///
    /// Pairing, `SETUP`, PTP sync wait, and `RECORD` all run outside the active
    /// audio loop so existing speakers experience zero dropouts. Once ready,
    /// the new speaker is aligned to the group's live RTP `(sequence, timestamp)`
    /// and anchored with an immediate `TimeAnnounce`.
    ///
    /// # Errors
    ///
    /// Returns an error if the player is not connected yet, the device is
    /// already in the group, its capabilities or address family are incompatible
    /// with the active group, or connecting fails.
    #[allow(
        clippy::too_many_lines,
        reason = "Validates compatibility, connects speaker, waits for PTP sync, and attaches to \
                  live stream"
    )]
    pub async fn add_member(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        // Validate against current group state before doing network I/O.
        {
            let guard = self
                .members
                .read()
                .map_err(|_| AirPlayError::InternalError {
                    message: "Multi-room member lock poisoned".to_string(),
                })?;
            if guard.is_empty() {
                return Err(AirPlayError::InvalidState {
                    message: "Call connect_all() before dynamically adding members".to_string(),
                    current_state: "disconnected".to_string(),
                });
            }
            if guard
                .iter()
                .any(|m| m.device.id == device.id || m.device.address() == device.address())
            {
                return Err(AirPlayError::InvalidParameter {
                    name: "device".to_string(),
                    message: format!("Device {} is already in the multi-room group", device.name),
                });
            }
        }

        if self.negotiated_hires && !device.capabilities.supports_hires_audio {
            return Err(AirPlayError::InvalidParameter {
                name: "device".to_string(),
                message: format!(
                    "Device {} does not support 48 kHz audio required by this group",
                    device.name
                ),
            });
        }

        if let Some(ref master) = self.ptp_master {
            if device.address().is_ipv6() != master.is_ipv6 {
                return Err(AirPlayError::InvalidParameter {
                    name: "device".to_string(),
                    message: "Mixed IPv4 and IPv6 speakers are not supported in shared PTP mode"
                        .to_string(),
                });
            }
        }

        let mut member_config = self.config.clone();
        member_config.prefer_hires_audio = self.negotiated_hires;
        member_config.stream_mode = crate::types::AudioStreamMode::Realtime;
        member_config.bit_depth = 16;
        member_config.auto_negotiate_format = false;

        let mut cm = ConnectionManager::new(member_config).with_group_uuid(self.group_uuid.clone());
        if let Some(ref master) = self.ptp_master {
            cm = cm.with_shared_ptp(
                master.clock_id,
                master.clock.clone(),
                master.slave_tx.clone(),
            );
        }
        let cm = Arc::new(cm);
        cm.connect(device).await?;

        // Wait up to 2s for PTP Delay_Req/Delay_Resp sync with our shared master.
        if let Some(ref master) = self.ptp_master {
            let peer_ip = device.address();
            let start = tokio::time::Instant::now();
            let max_wait = Duration::from_secs(2);
            loop {
                if master.synced_peers.read().await.contains(&peer_ip) {
                    tracing::info!(
                        "Dynamically added speaker {} PTP-synchronized in {:.0}ms",
                        device.name,
                        start.elapsed().as_secs_f64() * 1000.0
                    );
                    break;
                }
                if start.elapsed() > max_wait {
                    tracing::warn!(
                        "PTP sync timeout for dynamically added speaker {} after 2s — proceeding",
                        device.name
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let member = Self::build_member(device.clone(), cm).await;

        // Send RECORD outside the audio loop and before exposing `member` in
        // `self.members` so RTSP I/O never stalls existing speakers and a
        // concurrent `remove_member` cannot race ahead of `AddMember`.
        member.connection.reset_time_announce_count();
        let _ = tokio::time::timeout(Duration::from_millis(500), member.connection.record()).await;

        // Atomically insert into `self.members` and enqueue `AddMember` under
        // the same lock so membership updates and stream commands stay strictly
        // ordered with `remove_member` and `stream_audio` initialization.
        let insert_err = {
            let mut guard = self
                .members
                .write()
                .map_err(|_| AirPlayError::InternalError {
                    message: "Multi-room member lock poisoned".to_string(),
                })?;
            if guard.is_empty() {
                Some(AirPlayError::InvalidState {
                    message: "Multi-room group disconnected while adding member".to_string(),
                    current_state: "disconnected".to_string(),
                })
            } else if guard
                .iter()
                .any(|m| m.device.id == device.id || m.device.address() == device.address())
            {
                Some(AirPlayError::InvalidParameter {
                    name: "device".to_string(),
                    message: format!("Device {} is already in the multi-room group", device.name),
                })
            } else {
                guard.push(member.clone());
                if let Some(tx) = self.active_cmd_tx.read().ok().and_then(|g| g.clone()) {
                    let _ = tx.send(MultiRoomCommand::AddMember(member.clone()));
                }
                None
            }
        };
        if let Some(err) = insert_err {
            let _ = member.connection.disconnect().await;
            return Err(err);
        }

        Ok(())
    }

    /// Dynamically remove and disconnect a speaker from the group by device ID
    /// or name, even while [`Self::stream_audio`] is actively playing.
    ///
    /// Remaining speakers continue playing seamlessly with zero interruption.
    /// If the last speaker is removed during playback, the active stream exits
    /// cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`AirPlayError::DeviceNotFound`] if the speaker is not in the
    /// group, or propagates any disconnect error.
    pub async fn remove_member(&self, device_id_or_name: &str) -> Result<(), AirPlayError> {
        let removed = {
            let mut guard = self
                .members
                .write()
                .map_err(|_| AirPlayError::InternalError {
                    message: "Multi-room member lock poisoned".to_string(),
                })?;
            let pos = guard
                .iter()
                .position(|m| {
                    m.device.id == device_id_or_name
                        || m.device.name.eq_ignore_ascii_case(device_id_or_name)
                })
                .ok_or_else(|| AirPlayError::DeviceNotFound {
                    device_id: device_id_or_name.to_string(),
                })?;
            let removed = guard.remove(pos);
            if let Some(tx) = self.active_cmd_tx.read().ok().and_then(|g| g.clone()) {
                let _ = tx.send(MultiRoomCommand::RemoveMember(removed.device.id.clone()));
            }
            removed
        };

        Self::flush_members(std::slice::from_ref(&removed)).await;
        removed.connection.disconnect().await
    }

    /// Start one shared [`PtpMasterHandler`] on ports 319/320.
    fn start_shared_ptp_master(is_ipv6: bool) -> Result<SharedPtpMaster, AirPlayError> {
        let clock_id: u64 = rand::random();
        let clock = create_shared_clock(clock_id, PtpRole::Master);

        let event_socket =
            ConnectionManager::bind_ptp_port(PTP_EVENT_PORT, is_ipv6).map_err(|e| {
                AirPlayError::IoError {
                    message: format!("Failed to bind shared PTP event port {PTP_EVENT_PORT}: {e}"),
                    source: Some(Box::new(e)),
                }
            })?;
        let general_socket = ConnectionManager::bind_ptp_port(PTP_GENERAL_PORT, is_ipv6)
            .ok()
            .map(Arc::new);

        let (slave_tx, slave_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let config = PtpHandlerConfig {
            clock_id,
            role: PtpRole::Master,
            use_airplay_format: false,
            sync_interval: Duration::from_millis(250),
            delay_req_interval: Duration::from_secs(1),
            ..Default::default()
        };

        let mut handler = PtpMasterHandler::new(
            Arc::new(event_socket),
            general_socket,
            clock.clone(),
            config,
        )
        .with_slave_receiver(slave_rx);
        let synced_peers = handler.synced_peers();

        let task = AbortOnDrop(tokio::spawn(async move {
            if let Err(e) = handler.run(shutdown_rx).await {
                tracing::error!("Shared multi-room PTP master error: {}", e);
            }
        }));

        tracing::info!(
            "Started shared multi-room PTP master (clock_id=0x{:016X})",
            clock_id
        );

        Ok(SharedPtpMaster {
            clock_id,
            is_ipv6,
            clock,
            slave_tx,
            synced_peers,
            shutdown_tx,
            _task: task,
        })
    }

    /// Set the volume on all speakers in the group (0.0 - 1.0) in parallel.
    ///
    /// # Errors
    ///
    /// Returns the first error if any speaker rejects the volume command.
    pub async fn set_group_volume(&self, level: f32) -> Result<(), AirPlayError> {
        self.control().set_group_volume(level).await
    }

    /// Set the volume on a specific speaker by device ID or name (0.0 - 1.0).
    ///
    /// # Errors
    ///
    /// Returns an error if the speaker is not in the group or the command fails.
    pub async fn set_member_volume(
        &self,
        device_id_or_name: &str,
        level: f32,
    ) -> Result<(), AirPlayError> {
        self.control()
            .set_member_volume(device_id_or_name, level)
            .await
    }

    /// Pause synchronized multi-room playback across all speakers.
    ///
    /// # Errors
    ///
    /// Returns an error if no stream is active.
    pub async fn pause(&self) -> Result<(), AirPlayError> {
        self.control().pause().await
    }

    /// Resume synchronized multi-room playback across all speakers.
    ///
    /// # Errors
    ///
    /// Returns an error if no stream is active.
    pub async fn play(&self) -> Result<(), AirPlayError> {
        self.control().play().await
    }

    /// Stop active multi-room streaming.
    pub async fn stop(&self) {
        self.control().stop().await;
    }

    /// Stream synchronized audio from `source` to all connected speakers.
    ///
    /// Takes `&self` so playback controls (`pause`, `play`, `stop`, volume) can
    /// be invoked concurrently either directly or via [`Self::control`].
    ///
    /// Reads and encodes each frame once, encrypts per-speaker at the exact
    /// same `(sequence, rtp_timestamp)`, and broadcasts `TimeAnnounce` packets
    /// carrying identical master clock timestamps so all speakers render in
    /// lockstep.
    ///
    /// # Errors
    ///
    /// Returns an error if no speakers are connected, another stream is already
    /// active, or streaming fails.
    #[allow(
        clippy::too_many_lines,
        reason = "Lockstep multi-room streaming loop coordinates encoding, per-member encryption, \
                  synchronized TimeAnnounce, pause/resume, and retransmissions"
    )]
    pub async fn stream_audio<S: AudioSource + 'static>(
        &self,
        source: S,
    ) -> Result<(), AirPlayError> {
        let _stream_guard =
            self.stream_lock
                .try_lock()
                .map_err(|_| AirPlayError::InvalidState {
                    message: "Multi-room stream is already active".to_string(),
                    current_state: "streaming".to_string(),
                })?;

        // Atomically snapshot `self.members` AND publish `active_cmd_tx` under
        // the same lock so no concurrent `add_member`/`remove_member` during
        // stream initialization can be missed.
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<MultiRoomCommand>();
        let mut members = {
            let guard = self
                .members
                .write()
                .map_err(|_| AirPlayError::InternalError {
                    message: "Multi-room member lock poisoned".to_string(),
                })?;
            if guard.is_empty() {
                return Err(AirPlayError::Disconnected {
                    device_name: "multi-room group".to_string(),
                });
            }
            if let Ok(mut cmd_guard) = self.active_cmd_tx.write() {
                *cmd_guard = Some(cmd_tx);
            }
            guard.clone()
        };
        let _cmd_guard = CmdGuard {
            slot: self.active_cmd_tx.clone(),
            is_playing: self.is_playing.clone(),
        };

        let target_format = AudioFormat {
            sample_rate: if self.negotiated_hires {
                SampleRate::Hz48000
            } else {
                SampleRate::Hz44100
            },
            channels: ChannelConfig::Stereo,
            sample_format: SampleFormat::I16,
        };

        let mut source: Box<dyn AudioSource> = if source.format() == target_format {
            Box::new(source)
        } else {
            Box::new(ResamplingSource::new(source, target_format).map_err(|e| {
                AirPlayError::IoError {
                    message: format!("Failed to create resampler: {e}"),
                    source: Some(Box::new(e)),
                }
            })?)
        };

        let codec_type = self.config.audio_codec;
        let mut lossless_encoder = if codec_type == AudioCodec::Alac {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "FRAMES_PER_PACKET fits in u32"
            )]
            let fmt = crate::audio::alac_encoder::FormatDescription::alac(
                f64::from(target_format.sample_rate.as_u32()),
                PcmStreamer::FRAMES_PER_PACKET as u32,
                u32::from(target_format.channels.channels()),
            );
            Some(crate::audio::alac_encoder::AlacEncoder::new(&fmt))
        } else {
            None
        };
        let mut aac_encoder = if matches!(codec_type, AudioCodec::Aac | AudioCodec::AacEld) {
            let aot = if codec_type == AudioCodec::AacEld {
                fdk_aac::enc::AudioObjectType::Mpeg4EnhancedLowDelay
            } else {
                fdk_aac::enc::AudioObjectType::Mpeg4LowComplexity
            };
            Some(
                AacEncoder::new(
                    target_format.sample_rate.as_u32(),
                    u32::from(target_format.channels.channels()),
                    self.config.aac_bitrate,
                    aot,
                )
                .map_err(|e| AirPlayError::InternalError {
                    message: format!("Failed to initialize AAC encoder: {e}"),
                })?,
            )
        } else {
            None
        };

        let frames_per_packet = match codec_type {
            AudioCodec::Aac => 1024,
            AudioCodec::AacEld => aac_encoder
                .as_ref()
                .and_then(AacEncoder::get_frame_length)
                .unwrap_or(512) as usize,
            _ => PcmStreamer::FRAMES_PER_PACKET,
        };

        // Resume directly from each member's live RtpCodec so encryption nonces
        // are NEVER rolled back even if a previous stream exited early or was
        // cancelled mid-tick. Align every member's (seq, ts) to member 0's live
        // position while preserving each member's own live nonce_counter.
        let (start_seq, start_ts, resuming_warm) = {
            let first = members[0].rtp_codec.lock().await;
            let seq = first.sequence();
            let ts = first.timestamp();
            let mut any_sent = first.nonce_counter() > 0 || seq != 0 || ts != 0;
            drop(first);

            for member in &members {
                let mut codec = member.rtp_codec.lock().await;
                let live_nonce = codec.nonce_counter();
                if live_nonce > 0 {
                    any_sent = true;
                }
                #[allow(clippy::cast_possible_truncation, reason = "Frame count fits in u32")]
                codec.set_frames_per_packet(frames_per_packet as u32);
                codec.set_position(seq, ts, live_nonce);
            }
            (seq, ts, any_sent)
        };

        if resuming_warm {
            // Flush all speakers in parallel to (start_seq, start_ts).
            let flushes = members
                .iter()
                .map(|m| m.connection.send_flush(start_seq, start_ts));
            let _ = futures::future::join_all(flushes).await;
        }

        // Send RECORD to all speakers in parallel (idempotent on already-recording sessions).
        let records = members.iter().map(|m| {
            let conn = m.connection.clone();
            async move {
                conn.reset_time_announce_count();
                let _ = tokio::time::timeout(Duration::from_millis(500), conn.record()).await;
            }
        });
        futures::future::join_all(records).await;

        // Subscribe to per-member RetransmitRequest (0xD5) events and forward to a unified channel
        // keyed by device ID so dynamic add/remove never invalidates indices.
        let (rexmit_tx, mut rexmit_rx) = mpsc::unbounded_channel::<(String, u16, u16)>();
        let mut rexmit_tasks: HashMap<String, AbortOnDrop> = HashMap::with_capacity(members.len());
        for member in &members {
            rexmit_tasks.insert(
                member.device.id.clone(),
                Self::spawn_rexmit_task(member, &rexmit_tx),
            );
        }

        self.is_playing
            .store(true, std::sync::atomic::Ordering::Relaxed);

        // Buffer initial PCM data, capping every read to frame-aligned free space
        // so bytes are never discarded or misaligned on small ring buffers.
        let bytes_per_frame = target_format.bytes_per_frame();
        let bytes_per_packet = frames_per_packet * bytes_per_frame;
        let ring_capacity = (self.config.audio_buffer_frames * bytes_per_frame)
            .max(bytes_per_packet)
            + bytes_per_frame;
        let buffer = AudioRingBuffer::new(ring_capacity);
        let mut temp = vec![0u8; 4096];
        while !buffer.is_ready() {
            let n = Self::read_into_ring(&mut *source, &buffer, &mut temp, bytes_per_frame)
                .map_err(|e| AirPlayError::IoError {
                    message: "Failed to read audio source".to_string(),
                    source: Some(Box::new(e)),
                })?;
            if n == 0 {
                break;
            }
        }

        let packet_duration = target_format.frames_to_duration(frames_per_packet);
        let mut audio_interval = tokio::time::interval(packet_duration);
        audio_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        audio_interval.tick().await;

        let mut announce_interval = tokio::time::interval(Duration::from_secs(1));
        announce_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut packet_data = vec![0u8; bytes_per_packet];
        let mut refill_buffer = vec![0u8; bytes_per_packet * 4];
        let mut encoding_buffer = vec![0u8; 4096];
        let mut samples_buffer = Vec::with_capacity(bytes_per_packet / 2);
        let mut rtp_buf = Vec::with_capacity(bytes_per_packet + 64);
        let mut current_rtp_ts = start_ts;
        let sample_rate = target_format.sample_rate.as_u32();

        let stream_result: Result<bool, AirPlayError> = loop {
            tokio::select! {
                Some((device_id, seq_start, count)) = rexmit_rx.recv() => {
                    if let Some(member) = members.iter().find(|m| m.device.id == device_id) {
                        Self::handle_member_retransmit(member, seq_start, count).await;
                    }
                }

                _ = announce_interval.tick() => {
                    self.broadcast_time_announce(&members, current_rtp_ts, sample_rate).await;
                }

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(MultiRoomCommand::Pause) => {
                            self.is_playing
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                            Self::flush_members(&members).await;

                            let should_stop = loop {
                                match cmd_rx.recv().await {
                                    Some(MultiRoomCommand::Resume) => break false,
                                    Some(MultiRoomCommand::Stop) | None => break true,
                                    Some(MultiRoomCommand::Pause) => {}
                                    Some(MultiRoomCommand::AddMember(new_member)) => {
                                        if Self::attach_live_member(
                                            &mut members,
                                            &mut rexmit_tasks,
                                            &rexmit_tx,
                                            new_member.clone(),
                                            frames_per_packet,
                                        )
                                        .await
                                        {
                                            // Keep newly joined speaker silent while paused.
                                            Self::flush_members(std::slice::from_ref(&new_member)).await;
                                        }
                                    }
                                    Some(MultiRoomCommand::RemoveMember(device_id)) => {
                                        members.retain(|m| m.device.id != device_id);
                                        rexmit_tasks.remove(&device_id);
                                        if members.is_empty() {
                                            break true;
                                        }
                                    }
                                }
                            };
                            if should_stop {
                                self.is_playing
                                    .store(false, std::sync::atomic::Ordering::Relaxed);
                                break Ok(false);
                            }
                            self.is_playing
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            for member in &members {
                                member.connection.reset_time_announce_count();
                            }
                            audio_interval.reset();
                            announce_interval.reset();
                            self.broadcast_time_announce(&members, current_rtp_ts, sample_rate).await;
                        }
                        Some(MultiRoomCommand::Stop) => {
                            self.is_playing
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                            Self::flush_members(&members).await;
                            break Ok(false);
                        }
                        Some(MultiRoomCommand::AddMember(new_member)) => {
                            if Self::attach_live_member(
                                &mut members,
                                &mut rexmit_tasks,
                                &rexmit_tx,
                                new_member.clone(),
                                frames_per_packet,
                            )
                            .await
                            {
                                // Anchor the newly joined speaker to the exact live timeline.
                                self.broadcast_time_announce(
                                    std::slice::from_ref(&new_member),
                                    current_rtp_ts,
                                    sample_rate,
                                )
                                .await;
                            }
                        }
                        Some(MultiRoomCommand::RemoveMember(device_id)) => {
                            members.retain(|m| m.device.id != device_id);
                            rexmit_tasks.remove(&device_id);
                            if members.is_empty() {
                                self.is_playing
                                    .store(false, std::sync::atomic::Ordering::Relaxed);
                                break Ok(false);
                            }
                        }
                        Some(MultiRoomCommand::Resume) | None => {}
                    }
                }

                _ = audio_interval.tick() => {
                    let mut bytes_read = buffer.read(&mut packet_data);
                    while bytes_read < bytes_per_packet {
                        let n = Self::read_into_ring(
                            &mut *source,
                            &buffer,
                            &mut refill_buffer,
                            bytes_per_frame,
                        )
                        .map_err(|e| AirPlayError::IoError {
                            message: "Read failed".to_string(),
                            source: Some(Box::new(e)),
                        })?;
                        if n == 0 {
                            break;
                        }
                        bytes_read += buffer.read(&mut packet_data[bytes_read..]);
                    }
                    if bytes_read == 0 {
                        break Ok(true);
                    }
                    if bytes_read < bytes_per_packet {
                        packet_data[bytes_read..].fill(0);
                    }

                    // Encode ONCE for all speakers.
                    let encoded_payload: Cow<'_, [u8]> = match codec_type {
                        AudioCodec::Alac => {
                            if let Some(ref mut enc) = lossless_encoder {
                                let in_fmt = crate::audio::alac_encoder::FormatDescription::pcm::<i16>(
                                    f64::from(sample_rate),
                                    u32::from(target_format.channels.channels()),
                                );
                                if encoding_buffer.len() < 4096 {
                                    encoding_buffer.resize(4096, 0);
                                }
                                let sz = enc.encode(&in_fmt, &packet_data, &mut encoding_buffer);
                                Cow::Borrowed(&encoding_buffer[..sz.min(encoding_buffer.len())])
                            } else {
                                Cow::Borrowed(&packet_data)
                            }
                        }
                        AudioCodec::Aac | AudioCodec::AacEld => {
                            if let Some(ref mut enc) = aac_encoder {
                                samples_buffer.clear();
                                samples_buffer.extend(
                                    packet_data
                                        .chunks_exact(2)
                                        .map(|c| i16::from_le_bytes([c[0], c[1]])),
                                );
                                match enc.encode(&samples_buffer) {
                                    Ok(encoded) if codec_type == AudioCodec::Aac => {
                                        Cow::Owned(encoded)
                                    }
                                    Ok(encoded) => {
                                        let mut payload = Vec::with_capacity(4 + encoded.len());
                                        payload.extend_from_slice(&[0x00, 0x10]);
                                        #[allow(
                                            clippy::cast_possible_truncation,
                                            reason = "AAC frame size fits in u16"
                                        )]
                                        let size = encoded.len() as u16;
                                        let header = (size << 3) & 0xFFF8;
                                        payload.extend_from_slice(&header.to_be_bytes());
                                        payload.extend_from_slice(&encoded);
                                        Cow::Owned(payload)
                                    }
                                    Err(_) => Cow::Borrowed(&packet_data),
                                }
                            } else {
                                Cow::Borrowed(&packet_data)
                            }
                        }
                        AudioCodec::Pcm => {
                            encoding_buffer.clear();
                            encoding_buffer.reserve(packet_data.len());
                            for pair in packet_data.chunks_exact(2) {
                                encoding_buffer.push(pair[1]);
                                encoding_buffer.push(pair[0]);
                            }
                            Cow::Borrowed(&encoding_buffer[..])
                        }
                        AudioCodec::Opus => Cow::Borrowed(&packet_data),
                    };

                    // Encrypt and transmit in lockstep to every member.
                    for member in &members {
                        rtp_buf.clear();
                        {
                            let mut codec = member.rtp_codec.lock().await;
                            codec
                                .encode_arbitrary_payload(&encoded_payload, &mut rtp_buf)
                                .map_err(|e| AirPlayError::RtpError {
                                    message: e.to_string(),
                                })?;
                            current_rtp_ts = codec.timestamp();
                        }
                        if let Err(e) = member.connection.send_rtp_audio(&rtp_buf).await {
                            tracing::warn!(
                                "Multi-room send_rtp_audio to {} failed: {}",
                                member.device.name,
                                e
                            );
                        }
                        if rtp_buf.len() >= 12 {
                            let seq = u16::from_be_bytes([rtp_buf[2], rtp_buf[3]]);
                            let ts = u32::from_be_bytes([
                                rtp_buf[4], rtp_buf[5], rtp_buf[6], rtp_buf[7],
                            ]);
                            member.packet_buffer.lock().await.push(BufferedPacket {
                                sequence: seq,
                                timestamp: ts,
                                data: bytes::Bytes::copy_from_slice(&rtp_buf),
                            });
                        }
                    }

                    if buffer.is_underrunning() {
                        let _ = Self::read_into_ring(
                            &mut *source,
                            &buffer,
                            &mut refill_buffer,
                            bytes_per_frame,
                        );
                    }
                }
            }
        };

        // Drain buffered tail audio on normal EOF while still servicing
        // retransmission requests and explicit Stop commands.
        if matches!(stream_result, Ok(true)) {
            let drain_ms = u64::from(self.config.latency_ms);
            if drain_ms > 0 {
                let drain_sleep = tokio::time::sleep(Duration::from_millis(drain_ms));
                tokio::pin!(drain_sleep);
                loop {
                    tokio::select! {
                        () = &mut drain_sleep => break,
                        Some((device_id, seq_start, count)) = rexmit_rx.recv() => {
                            if let Some(member) = members.iter().find(|m| m.device.id == device_id) {
                                Self::handle_member_retransmit(member, seq_start, count).await;
                            }
                        }
                        Some(cmd) = cmd_rx.recv() => {
                            match cmd {
                                MultiRoomCommand::Stop => {
                                    Self::flush_members(&members).await;
                                    break;
                                }
                                MultiRoomCommand::RemoveMember(device_id) => {
                                    members.retain(|m| m.device.id != device_id);
                                    rexmit_tasks.remove(&device_id);
                                    if members.is_empty() {
                                        break;
                                    }
                                }
                                MultiRoomCommand::AddMember(new_member) => {
                                    let _ = Self::attach_live_member(
                                        &mut members,
                                        &mut rexmit_tasks,
                                        &rexmit_tx,
                                        new_member,
                                        frames_per_packet,
                                    )
                                    .await;
                                }
                                MultiRoomCommand::Pause | MultiRoomCommand::Resume => {}
                            }
                        }
                    }
                }
            }
        }

        drop(rexmit_tasks);
        drop(rexmit_tx);

        self.is_playing
            .store(false, std::sync::atomic::Ordering::Relaxed);

        stream_result.map(|_| ())
    }

    /// Spawn a background task forwarding `RetransmitRequest` events for `member`.
    fn spawn_rexmit_task(
        member: &Arc<MultiRoomMember>,
        rexmit_tx: &mpsc::UnboundedSender<(String, u16, u16)>,
    ) -> AbortOnDrop {
        let mut rx = member.connection.subscribe();
        let tx = rexmit_tx.clone();
        let device_id = member.device.id.clone();
        AbortOnDrop(tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let ConnectionEvent::RetransmitRequest { seq_start, count } = ev {
                    let _ = tx.send((device_id.clone(), seq_start, count));
                }
            }
        }))
    }

    /// Align a dynamically added member's `RtpCodec` to the group's live
    /// `(sequence, timestamp)` while preserving its live `nonce_counter`, and
    /// register its retransmission forwarder.
    async fn attach_live_member(
        members: &mut Vec<Arc<MultiRoomMember>>,
        rexmit_tasks: &mut HashMap<String, AbortOnDrop>,
        rexmit_tx: &mpsc::UnboundedSender<(String, u16, u16)>,
        new_member: Arc<MultiRoomMember>,
        frames_per_packet: usize,
    ) -> bool {
        if members.iter().any(|m| m.device.id == new_member.device.id) {
            return false;
        }
        let (cur_seq, cur_ts) = if let Some(first) = members.first() {
            let codec = first.rtp_codec.lock().await;
            (codec.sequence(), codec.timestamp())
        } else {
            (0, 0)
        };
        {
            let mut codec = new_member.rtp_codec.lock().await;
            let live_nonce = codec.nonce_counter();
            #[allow(clippy::cast_possible_truncation, reason = "Frame count fits in u32")]
            codec.set_frames_per_packet(frames_per_packet as u32);
            codec.set_position(cur_seq, cur_ts, live_nonce);
        }
        rexmit_tasks.insert(
            new_member.device.id.clone(),
            Self::spawn_rexmit_task(&new_member, rexmit_tx),
        );
        members.push(new_member);
        true
    }

    /// Read at most one frame-aligned chunk that fits in `buffer.free()` so no
    /// source bytes are ever dropped or misaligned.
    fn read_into_ring(
        source: &mut dyn AudioSource,
        buffer: &AudioRingBuffer,
        scratch: &mut [u8],
        bytes_per_frame: usize,
    ) -> std::io::Result<usize> {
        let max_read = (buffer.free().min(scratch.len()) / bytes_per_frame) * bytes_per_frame;
        if max_read == 0 {
            return Ok(0);
        }
        let n = source.read(&mut scratch[..max_read])?;
        if n > 0 {
            let written = buffer.write(&scratch[..n]);
            debug_assert_eq!(written, n);
        }
        Ok(n)
    }

    /// Flush all speakers in parallel at the group's current RTP position.
    async fn flush_members(members: &[Arc<MultiRoomMember>]) {
        let Some(first) = members.first() else {
            return;
        };
        let (cur_seq, cur_ts) = {
            let codec = first.rtp_codec.lock().await;
            (codec.sequence(), codec.timestamp())
        };
        let flushes = members
            .iter()
            .map(|m| m.connection.send_flush(cur_seq, cur_ts));
        let _ = futures::future::join_all(flushes).await;
    }

    /// Snapshot the master clock ONCE and send identical `TimeAnnounce` packets
    /// to every speaker in the group.
    async fn broadcast_time_announce(
        &self,
        members: &[Arc<MultiRoomMember>],
        rtp_ts: u32,
        sample_rate: u32,
    ) {
        let ptp_nanos = if self.ptp_master.is_some() {
            Some(u64::try_from(PtpTimestamp::now().to_nanos()).unwrap_or(0))
        } else {
            None
        };
        let ntp_now = if ptp_nanos.is_none() {
            Some(NtpTimestamp::now())
        } else {
            None
        };

        let futs = members.iter().map(|m| {
            m.connection
                .send_time_announce_at(rtp_ts, sample_rate, ptp_nanos, ntp_now)
        });
        for res in futures::future::join_all(futs).await {
            if let Err(e) = res {
                tracing::warn!("Multi-room TimeAnnounce failed: {}", e);
            }
        }
    }

    /// Handle an incoming `RetransmitRequest` (`0xD5`) for one specific member.
    async fn handle_member_retransmit(member: &MultiRoomMember, seq_start: u16, count: u16) {
        let packets: Vec<(bytes::Bytes, Vec<u8>)> = {
            let buffer = member.packet_buffer.lock().await;
            buffer
                .get_range(seq_start, count)
                .map(|p| {
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "Packet size fits well within u16 words"
                    )]
                    let len_words = (p.data.len() / 4) as u16;
                    let mut resp = Vec::with_capacity(4 + p.data.len());
                    resp.push(0x80);
                    resp.push(0xD6);
                    resp.extend_from_slice(&len_words.to_be_bytes());
                    resp.extend_from_slice(&p.data);
                    (p.data.clone(), resp)
                })
                .collect()
        };

        for (raw_rtp, rtcp_resp) in packets {
            let _ = member.connection.send_rtp_audio(&raw_rtp).await;
            let _ = member.connection.send_rtcp_control(&rtcp_resp).await;
        }
    }

    /// Disconnect from all speakers in parallel and shut down the shared PTP master.
    ///
    /// # Errors
    ///
    /// Returns the first disconnect error, if any.
    pub async fn disconnect_all(&mut self) -> Result<(), AirPlayError> {
        self.stop().await;
        let members = self
            .members
            .write()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let futs = members.iter().map(|m| m.connection.disconnect());
        let results = futures::future::join_all(futs).await;
        self.ptp_master = None;
        self.negotiated_hires = false;
        for res in results {
            res?;
        }
        Ok(())
    }
}
