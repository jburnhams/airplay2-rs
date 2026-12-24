//! Main `AirPlay` client implementation

use std::sync::Arc;
use std::time::Duration;

use futures::Stream;
use tokio::sync::{Mutex, RwLock};

use crate::audio::AudioCodec;
use crate::connection::{ConnectionManager, ConnectionState, DisconnectReason};
use crate::control::playback::{PlaybackController, ShuffleMode};
use crate::control::queue::PlaybackQueue;
use crate::control::volume::{Volume, VolumeController};
use crate::discovery::{DiscoveryEvent, discover, scan};
use crate::error::AirPlayError;
use crate::protocol::daap::{DmapProgress, TrackMetadata};
use crate::state::{ClientEvent, ClientState, EventBus, StateContainer};
use crate::streaming::{AudioSource, PcmStreamer, UrlStreamer};
use crate::types::{
    AirPlayConfig, AirPlayDevice, PlaybackState, QueueItem, QueueItemId, RepeatMode, TrackInfo,
};

pub mod protocol;
mod raop_source;
pub mod session;

fn already_streaming() -> AirPlayError {
    AirPlayError::InvalidState {
        message: "a track is already streaming".to_string(),
        current_state: "streaming".to_string(),
    }
}

#[cfg(test)]
mod tests;

pub use protocol::{PreferredProtocol, SelectedProtocol, check_raop_encryption, select_protocol};
pub use raop_source::RaopSourceStats;
pub use session::{AirPlay2SessionImpl, AirPlaySession, RaopSessionImpl};

/// `AirPlay` client for streaming audio to devices
///
/// # Example
///
/// ```rust,no_run
/// use std::time::Duration;
///
/// use airplay2::{AirPlayClient, AirPlayConfig};
///
/// # async fn example() -> Result<(), airplay2::AirPlayError> {
/// // Create client with default config
/// let client = AirPlayClient::new(AirPlayConfig::default());
///
/// // Discover devices
/// let devices = client.scan(Duration::from_secs(5)).await?;
///
/// if let Some(device) = devices.first() {
///     // Connect to device
///     client.connect(device).await?;
///
///     // Stream audio
///     client.play_url("https://example.com/audio.mp3").await?;
///
///     // Disconnect
///     client.disconnect().await?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct AirPlayClient {
    /// Configuration
    #[allow(dead_code, reason = "Reserved for future use")]
    config: AirPlayConfig,
    /// Connection manager
    connection: Arc<ConnectionManager>,
    /// Playback controller
    playback: Arc<PlaybackController>,
    /// Volume controller
    volume: Arc<VolumeController>,
    /// Playback queue
    queue: Arc<RwLock<PlaybackQueue>>,
    /// PCM streamer (shared across clones; uses `std::sync::RwLock` so RAII
    /// drop guards can clear it synchronously if `stream_audio` is cancelled)
    streamer: Arc<std::sync::RwLock<Option<Arc<PcmStreamer>>>>,
    /// URL streamer
    url_streamer: Arc<Mutex<Option<UrlStreamer>>>,
    /// State container
    state: Arc<StateContainer>,
    /// Event bus
    events: Arc<EventBus>,
}

/// RAII guard that clears the shared `PcmStreamer` slot when `stream_audio`
/// completes or is cancelled.
struct StreamerGuard {
    slot: Arc<std::sync::RwLock<Option<Arc<PcmStreamer>>>>,
}

impl Drop for StreamerGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.write() {
            *guard = None;
        }
    }
}

impl AirPlayClient {
    /// Create a new `AirPlay` client
    #[must_use]
    pub fn new(config: AirPlayConfig) -> Self {
        let connection = Arc::new(ConnectionManager::new(config.clone()));
        let playback = Arc::new(PlaybackController::new(connection.clone()));
        let volume = Arc::new(VolumeController::new(connection.clone()));
        let queue = Arc::new(RwLock::new(PlaybackQueue::new()));
        let state = Arc::new(StateContainer::new());
        let events = Arc::new(EventBus::new());
        let url_streamer = Arc::new(Mutex::new(None));

        Self {
            config,
            connection,
            playback,
            volume,
            queue,
            streamer: Arc::new(std::sync::RwLock::new(None)),
            url_streamer,
            state,
            events,
        }
    }

    /// Set pairing storage for persistent pairing
    #[must_use]
    pub fn with_pairing_storage(
        mut self,
        storage: Box<dyn crate::protocol::pairing::PairingStorage>,
    ) -> Self {
        // Create new connection manager with storage
        let connection = crate::connection::ConnectionManager::new(self.config.clone())
            .with_pairing_storage(storage);
        let connection = Arc::new(connection);

        // Re-create components that depend on connection
        self.playback = Arc::new(PlaybackController::new(connection.clone()));
        self.volume = Arc::new(VolumeController::new(connection.clone()));
        self.connection = connection;

        self
    }

    /// Create with default configuration
    #[must_use]
    pub fn default_client() -> Self {
        Self::new(AirPlayConfig::default())
    }

    // === Discovery ===

    /// Scan for devices with timeout
    ///
    /// # Errors
    ///
    /// Returns error if mDNS discovery fails.
    pub async fn scan(&self, timeout: Duration) -> Result<Vec<AirPlayDevice>, AirPlayError> {
        scan(timeout).await
    }

    /// Discover devices continuously
    ///
    /// # Errors
    ///
    /// Returns error if mDNS discovery fails.
    pub fn discover(&self) -> Result<impl Stream<Item = DiscoveryEvent>, AirPlayError> {
        discover()
    }

    // === Connection ===

    /// Connect to a device
    ///
    /// # Errors
    ///
    /// Returns error if connection fails.
    pub async fn connect(&self, device: &AirPlayDevice) -> Result<(), AirPlayError> {
        self.connection.connect(device).await?;

        // Best-effort initial hardware volume sync via GET_PARAMETER volume.
        // Only ignore cleanly framed RTSP error status responses (e.g. 455/501); any
        // transport/decryption/framing failure or timeout may leave the connection closed or
        // desynchronized, so tear down the session and propagate the error.
        let vol_timeout = self.config.connection_timeout.min(Duration::from_secs(2));
        match tokio::time::timeout(vol_timeout, self.volume.sync_from_device()).await {
            Ok(Ok(vol)) => {
                self.state.update(|s| s.volume = vol.as_f32()).await;
            }
            Ok(Err(AirPlayError::RtspError {
                status_code: Some(_),
                ..
            })) => {
                // Device replied cleanly with an RTSP error status; stream state is intact.
            }
            Ok(Err(e)) => {
                let _ = self.connection.disconnect().await;
                return Err(e);
            }
            Err(_) => {
                let _ = self.connection.disconnect().await;
                return Err(AirPlayError::ConnectionTimeout {
                    duration: vol_timeout,
                });
            }
        }

        // Start background tasks
        self.start_monitor();
        self.start_keep_alive();

        // Update state
        self.state.set_device(Some(device.clone())).await;
        self.events.emit(ClientEvent::Connected {
            device: device.clone(),
        });

        Ok(())
    }

    /// Forget a paired device
    ///
    /// Removes persistent pairing keys for the specified device ID.
    ///
    /// # Errors
    ///
    /// Returns error if storage operation fails.
    pub async fn forget_device(&self, device_id: &str) -> Result<(), AirPlayError> {
        self.connection.remove_pairing(device_id).await
    }

    fn start_monitor(&self) {
        let connection = self.connection.clone();
        let events = self.events.clone();
        let state = self.state.clone();
        let mut rx = connection.subscribe();

        tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                use crate::connection::ConnectionEvent;
                match event {
                    ConnectionEvent::Disconnected { device, reason } => {
                        state.set_device(None).await;
                        events.emit(ClientEvent::Disconnected {
                            device,
                            reason: format!("{reason:?}"),
                        });
                        // Stop monitor loop on disconnect
                        break;
                    }
                    ConnectionEvent::Connected { device } => {
                        state.set_device(Some(device.clone())).await;
                        events.emit(ClientEvent::Connected { device });
                    }
                    ConnectionEvent::Error {
                        message,
                        recoverable,
                    } => {
                        // Forward errors?
                        tracing::warn!(
                            "Connection error: {} (recoverable: {})",
                            message,
                            recoverable
                        );
                    }
                    _ => {}
                }
            }
        });
    }

    fn start_keep_alive(&self) {
        let connection = self.connection.clone();

        tokio::spawn(async move {
            // Check more frequently (1s) to detect disconnection faster
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;

                // Check if connected
                let state = connection.state().await;
                if state != ConnectionState::Connected {
                    if state == ConnectionState::Disconnected {
                        tracing::debug!("Keep-alive stopping (disconnected)");
                        break;
                    }
                    continue;
                }

                tracing::debug!("Sending keep-alive (POST /feedback)");
                // AirPlay 2 uses POST /feedback as the primary keep-alive & stream
                // telemetry heartbeat; fall back to GET /info for legacy servers that
                // return 404/501 on /feedback.
                let ka_res = match connection.send_feedback().await {
                    Ok(telemetry) => {
                        if let Some(ref plist) = telemetry {
                            tracing::trace!("Feedback stats: {:?}", plist);
                        }
                        Ok(())
                    }
                    Err(AirPlayError::RtspError {
                        status_code: Some(404 | 405 | 501),
                        ..
                    }) => connection.send_get_command("/info").await.map(|_| ()),
                    Err(e) => Err(e),
                };
                match ka_res {
                    Ok(()) => {
                        tracing::debug!("Keep-alive success");
                    }
                    Err(e) => {
                        tracing::warn!("Keep-alive failed: {}", e);
                        // Trigger disconnect
                        let reason = DisconnectReason::NetworkError(e.to_string());

                        // We must force state update because send_get_command might not have done
                        // it if it failed at logic level. But if it failed
                        // with IO error, connection might be broken.
                        // Calling disconnect_with_reason will ensure state update and event
                        // emission.
                        let _ = connection.disconnect_with_reason(reason).await;
                        break;
                    }
                }
            }
        });
    }

    /// Disconnect from current device
    ///
    /// # Errors
    ///
    /// Returns error if network operation fails.
    pub async fn disconnect(&self) -> Result<(), AirPlayError> {
        let device = self.state.get().await.device;

        let active_streamer = self.streamer.write().ok().and_then(|mut g| g.take());
        if let Some(streamer) = active_streamer {
            let _ = streamer.stop().await;
        }
        self.connection.disconnect().await?;

        // Update state
        self.state.set_device(None).await;

        if let Some(device) = device {
            self.events.emit(ClientEvent::Disconnected {
                device,
                reason: "UserRequested".to_string(),
            });
        }

        Ok(())
    }

    /// Check if connected
    pub async fn is_connected(&self) -> bool {
        self.connection.state().await == ConnectionState::Connected
    }

    /// Helper to ensure client is connected
    ///
    /// # Errors
    ///
    /// Returns `AirPlayError::Disconnected` if not connected
    async fn ensure_connected(&self) -> Result<(), AirPlayError> {
        if !self.is_connected().await {
            let device_name = self
                .connection
                .device()
                .await
                .map_or_else(|| "none".to_string(), |d| d.name);
            return Err(AirPlayError::Disconnected { device_name });
        }
        Ok(())
    }

    /// Get connected device
    pub async fn connected_device(&self) -> Option<AirPlayDevice> {
        self.state.get().await.device
    }

    // === Playback ===

    /// Play (resume if paused)
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn play(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        let active_streamer = self.streamer.read().ok().and_then(|g| g.clone());
        if let Some(streamer) = active_streamer {
            let is_paused = streamer.state().await == crate::streaming::StreamerState::Paused
                || !self.state.get().await.playback.is_playing;
            if is_paused {
                self.connection.reset_time_announce_count();
                let (_, ts, _) = streamer.rtp_position().await;
                streamer.resume().await?;
                if self.connection.is_buffered_audio().await {
                    if let Err(e) = self.connection.send_set_rate_anchor_time_at(1.0, ts).await {
                        tracing::debug!("Buffered play (SETRATEANCHORTIME) failed: {}", e);
                    }
                } else if let Err(e) = self.playback.play().await {
                    tracing::debug!("Remote play (SETRATEANCHORTIME) failed (continuing): {}", e);
                }
                self.state.update(|s| s.playback.is_playing = true).await;
                self.playback.set_playing(true).await;
            }
            return Ok(());
        }
        self.playback.play().await?;
        self.state.update(|s| s.playback.is_playing = true).await;
        Ok(())
    }

    /// Pause playback
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn pause(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        let active_streamer = self.streamer.read().ok().and_then(|g| g.clone());
        if let Some(streamer) = active_streamer {
            streamer.pause().await?;
            let (seq, ts, _) = streamer.rtp_position().await;
            if self.connection.is_buffered_audio().await {
                if let Err(e) = self.connection.send_set_rate_anchor_time_at(0.0, ts).await {
                    tracing::debug!("Buffered pause (SETRATEANCHORTIME) failed: {}", e);
                }
                if let Err(e) = self.connection.send_flush_buffered(seq, ts).await {
                    tracing::debug!("Buffered pause FLUSHBUFFERED failed (continuing): {}", e);
                }
            } else {
                if let Err(e) = self.connection.send_flush(seq, ts).await {
                    tracing::debug!("Pause FLUSH failed (continuing): {}", e);
                }
                // Also notify the receiver via SETRATEANCHORTIME (rate=0) for
                // buffered/Python receivers that track remote rate state.
                if let Err(e) = self.playback.pause().await {
                    tracing::debug!(
                        "Remote pause (SETRATEANCHORTIME) failed (continuing): {}",
                        e
                    );
                }
            }
            self.state.update(|s| s.playback.is_playing = false).await;
            self.playback.set_playing(false).await;
            return Ok(());
        }
        self.playback.pause().await?;
        self.state.update(|s| s.playback.is_playing = false).await;
        Ok(())
    }

    /// Toggle play/pause
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn toggle_playback(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        if self.state.get().await.playback.is_playing {
            self.pause().await
        } else {
            self.play().await
        }
    }

    /// Stop playback
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn stop(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        let active_streamer = self.streamer.write().ok().and_then(|mut g| g.take());
        if let Some(streamer) = active_streamer {
            let _ = streamer.stop().await;
        }
        self.playback.stop().await?;
        self.state
            .update(|s| {
                s.playback.is_playing = false;
                s.playback.position_secs = 0.0;
            })
            .await;
        Ok(())
    }

    /// Skip to next track
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn next(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.playback.next().await?;

        // Update queue
        let track = {
            let mut queue = self.queue.write().await;
            queue.advance().map(|item| item.track.clone())
        };

        self.state.set_track(track).await;
        Ok(())
    }

    /// Go to previous track
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn previous(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.playback.previous().await?;

        let track = {
            let mut queue = self.queue.write().await;
            queue.previous().map(|item| item.track.clone())
        };

        self.state.set_track(track).await;
        Ok(())
    }

    /// Seek to position
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn seek(&self, position: Duration) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.playback.seek(position).await
    }

    /// Get current playback state
    pub async fn playback_state(&self) -> PlaybackState {
        self.state.get().await.playback
    }

    // === Volume ===

    /// Get current volume
    pub async fn volume(&self) -> f32 {
        self.volume.get().await.as_f32()
    }

    /// Set volume (0.0 - 1.0)
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn set_volume(&self, level: f32) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.volume.set(Volume::new(level)).await?;
        self.state.set_volume(level).await;
        self.events
            .emit(ClientEvent::VolumeChanged { volume: level });
        Ok(())
    }

    /// Increase volume
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn volume_up(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        let new_vol = self.volume.step_up().await?;
        self.state.set_volume(new_vol.as_f32()).await;
        Ok(())
    }

    /// Decrease volume
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn volume_down(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        let new_vol = self.volume.step_down().await?;
        self.state.set_volume(new_vol.as_f32()).await;
        Ok(())
    }

    /// Mute
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn mute(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.volume.mute().await?;
        self.state.set_muted(true).await;
        Ok(())
    }

    /// Unmute
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn unmute(&self) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.volume.unmute().await?;
        self.state.set_muted(false).await;
        Ok(())
    }

    /// Toggle mute
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails.
    pub async fn toggle_mute(&self) -> Result<bool, AirPlayError> {
        self.ensure_connected().await?;
        let muted = self.volume.toggle_mute().await?;
        self.state.set_muted(muted).await;
        Ok(muted)
    }

    /// Set track metadata
    ///
    /// # Errors
    ///
    /// Returns error if network fails
    pub async fn set_metadata(&self, metadata: TrackMetadata) -> Result<(), AirPlayError> {
        self.playback.set_metadata(metadata).await
    }

    /// Set playback progress
    ///
    /// # Errors
    ///
    /// Returns error if network fails
    pub async fn set_progress(&self, progress: DmapProgress) -> Result<(), AirPlayError> {
        self.playback.set_progress(progress).await
    }

    /// Set artwork
    ///
    /// # Errors
    ///
    /// Returns error if network fails
    pub async fn set_artwork(&self, data: &[u8], mime_type: &str) -> Result<(), AirPlayError> {
        self.playback.set_artwork(data, mime_type).await
    }

    // === Queue ===

    /// Add a track to the queue
    pub async fn add_to_queue(&self, track: TrackInfo) -> QueueItemId {
        let id = self.queue.write().await.add(track);
        self.events.emit(ClientEvent::QueueUpdated {
            length: self.queue.read().await.len(),
        });
        id
    }

    /// Add track to play next
    pub async fn play_next(&self, track: TrackInfo) -> QueueItemId {
        let id = self.queue.write().await.add_next(track);
        self.events.emit(ClientEvent::QueueUpdated {
            length: self.queue.read().await.len(),
        });
        id
    }

    /// Remove from queue
    pub async fn remove_from_queue(&self, id: QueueItemId) {
        self.queue.write().await.remove(id);
        self.events.emit(ClientEvent::QueueUpdated {
            length: self.queue.read().await.len(),
        });
    }

    /// Clear the queue
    pub async fn clear_queue(&self) {
        self.queue.write().await.clear();
        self.events.emit(ClientEvent::QueueUpdated { length: 0 });
    }

    /// Get queue items
    pub async fn queue(&self) -> Vec<QueueItem> {
        self.queue.read().await.items().to_vec()
    }

    /// Enable/disable shuffle
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn set_shuffle(&self, enabled: bool) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        if enabled {
            self.queue.write().await.shuffle();
            self.playback.set_shuffle(ShuffleMode::On).await?;
        } else {
            self.queue.write().await.unshuffle();
            self.playback.set_shuffle(ShuffleMode::Off).await?;
        }
        Ok(())
    }

    /// Set repeat mode
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails.
    pub async fn set_repeat(&self, mode: RepeatMode) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;
        self.playback.set_repeat(mode).await
    }

    // === Streaming ===

    /// Play a URL
    ///
    /// # Errors
    ///
    /// Returns error if playback fails or device is disconnected.
    pub async fn play_url(&self, url: &str) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;

        let mut url_streamer_lock = self.url_streamer.lock().await;

        if url_streamer_lock.is_none() {
            *url_streamer_lock = Some(UrlStreamer::new(self.connection.clone()));
        }

        if let Some(streamer) = url_streamer_lock.as_mut() {
            streamer.play(url).await?;
            self.state.update(|s| s.playback.is_playing = true).await;
        }

        Ok(())
    }

    /// Get playback info from device (debug)
    ///
    /// Sends a `GET_PARAMETER` request with body "playback-info\r\n"
    ///
    /// # Errors
    ///
    /// Returns error if network operation fails.
    pub async fn get_playback_info(&self) -> Result<Vec<u8>, AirPlayError> {
        self.ensure_connected().await?;

        // Try querying playback-info
        // Some devices might prefer "progress"
        let body = "playback-info\r\n";
        self.connection
            .send_command(
                crate::protocol::rtsp::Method::GetParameter,
                Some(body.as_bytes().to_vec()),
                Some("text/parameters".to_string()),
            )
            .await
    }

    /// Check if PTP timing is active for the current connection.
    pub async fn is_ptp_active(&self) -> bool {
        self.connection.is_ptp_active().await
    }

    /// Get PTP clock synchronization status.
    ///
    /// Returns `None` if PTP is not active.
    /// Returns `Some((is_synchronized, offset_ms, measurement_count))` otherwise.
    pub async fn ptp_status(&self) -> Option<(bool, f64, usize)> {
        if let Some(clock) = self.connection.ptp_clock().await {
            let clock = clock.read().await;
            Some((
                clock.is_synchronized(),
                clock.offset_millis(),
                clock.measurement_count(),
            ))
        } else {
            None
        }
    }

    /// Stream raw PCM audio from a source
    ///
    /// # Errors
    ///
    /// Returns error if streaming fails or device is disconnected.
    #[allow(
        clippy::too_many_lines,
        reason = "Complex streaming logic with multiple phases requires length"
    )]
    pub async fn stream_audio<S: AudioSource + 'static>(
        &self,
        source: S,
    ) -> Result<(), AirPlayError> {
        self.ensure_connected().await?;

        // Use the concrete negotiated parameters from SETUP Step 2 when available,
        // falling back to config + device capabilities (e.g. for RAOP / mock sessions).
        let (active_codec, target_format) =
            if let Some(params) = self.connection.negotiated_params().await {
                (
                    params.codec,
                    crate::audio::AudioFormat {
                        sample_rate: params.sample_rate,
                        channels: crate::audio::ChannelConfig::Stereo,
                        sample_format: params.sample_format(),
                    },
                )
            } else {
                let device = self.connected_device().await;
                let use_hires = self.config.prefer_hires_audio
                    && device.is_some_and(|d| d.capabilities.supports_hires_audio);
                let use_24bit = self.config.bit_depth == 24
                    && matches!(
                        self.config.audio_codec,
                        crate::audio::AudioCodec::Pcm | crate::audio::AudioCodec::Alac
                    );
                (
                    self.config.audio_codec,
                    crate::audio::AudioFormat {
                        sample_rate: if use_hires {
                            crate::audio::SampleRate::Hz48000
                        } else {
                            crate::audio::SampleRate::Hz44100
                        },
                        channels: crate::audio::ChannelConfig::Stereo,
                        sample_format: if use_24bit {
                            crate::audio::SampleFormat::I24
                        } else {
                            crate::audio::SampleFormat::I16
                        },
                    },
                )
            };

        // Refuse a second track before anything is sent for it.
        if self.streamer.read().is_ok_and(|slot| slot.is_some()) {
            return Err(already_streaming());
        }

        let streamer = Arc::new(PcmStreamer::new(
            self.connection.clone(),
            target_format,
            self.config.audio_buffer_frames,
        ));

        // Configure encoder to match the negotiated codec
        match active_codec {
            AudioCodec::Alac => streamer.use_alac().await,
            AudioCodec::Aac => streamer.use_aac(self.config.aac_bitrate).await,
            AudioCodec::AacEld => streamer.use_aac_eld(self.config.aac_bitrate).await,
            AudioCodec::Pcm => streamer.use_pcm().await,
            // There is no Opus encoder; sending PCM instead would not match SETUP.
            AudioCodec::Opus => {
                return Err(AirPlayError::NotImplemented {
                    feature: "Opus streaming".to_string(),
                });
            }
        }

        // Configure encryption if available
        if let Some(key) = self.connection.encryption_key().await {
            tracing::info!(
                "Enabling ChaCha20-Poly1305 audio encryption (key[0..4]={:02X?})",
                &key[..4]
            );
            streamer.set_encryption_key(key).await;
        } else {
            tracing::warn!(
                "No encryption key available — audio will be sent UNENCRYPTED (HomePod will \
                 reject this)"
            );
        }

        let is_buffered = self.connection.is_buffered_audio().await;
        if is_buffered {
            streamer.set_buffered_mode(true).await;
        }

        let (start_seq, start_ts, start_nonce) = self.connection.rtp_position().await;
        let resuming_warm_session = start_seq != 0 || start_ts != 0 || start_nonce != 0;
        if resuming_warm_session {
            streamer
                .set_rtp_position(start_seq, start_ts, start_nonce)
                .await;
            // Flush any stale receiver state up to (start_seq, start_ts) before
            // starting the next track on an already-recording warm session.
            let flush_res = if is_buffered {
                self.connection
                    .send_flush_buffered(start_seq, start_ts)
                    .await
            } else {
                self.connection.send_flush(start_seq, start_ts).await
            };
            if let Err(e) = flush_res {
                tracing::debug!("Pre-stream flush failed (continuing): {}", e);
            }
        }

        if let Ok(mut guard) = self.streamer.write() {
            if guard.is_some() {
                return Err(already_streaming());
            }
            *guard = Some(streamer.clone());
        }
        let streamer_guard = StreamerGuard {
            slot: self.streamer.clone(),
        };

        self.state.update(|s| s.playback.is_playing = true).await;
        self.playback.set_playing(true).await;

        // For AirPlay 2 Buffered Audio (PTP devices, e.g. HomePod) the session
        // handshake must complete here, right before audio starts:
        //
        //   1. Wait for PTP to synchronize so networkTimeSecs is accurate.
        //   2. Fire RECORD (short timeout — HomePod won't reply until step 3).
        //   3. Send SETRATEANCHORTIME immediately after.
        //
        // Sending RECORD and SETRATEANCHORTIME back-to-back here guarantees the
        // two messages arrive at the HomePod within milliseconds of each other —
        // well inside its ~10 s patience window.
        //
        // CSeq-aware response matching in send_rtsp_request discards the deferred
        // RECORD response automatically when it reads the SETRATEANCHORTIME reply.
        if self.connection.is_ptp_active().await {
            // Brief poll in case PTP isn't quite synchronized yet.
            // In practice PTP syncs within ~500 ms of connect(), so this loop
            // typically exits on the first or second iteration.
            let start = tokio::time::Instant::now();
            let max_wait = Duration::from_secs(2);
            loop {
                if self.connection.is_ptp_synchronized().await {
                    break;
                }
                if start.elapsed() > max_wait {
                    tracing::warn!("PTP not synchronized after 2 s — proceeding anyway");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            // Send RECORD to start the AirPlay 2 streaming session.
            tracing::info!("Sending RECORD for AirPlay 2 stream...");
            match tokio::time::timeout(Duration::from_millis(500), self.connection.record()).await {
                Ok(Ok(())) => tracing::info!("✓ RECORD accepted"),
                Ok(Err(e)) => tracing::warn!("RECORD failed: {e}"),
                Err(_) => {
                    tracing::debug!(
                        "RECORD sent — device will reply after first audio packets arrive"
                    );
                }
            }

            if is_buffered {
                self.connection
                    .send_set_rate_anchor_time_at(1.0, start_ts)
                    .await?;
            }
        } else if is_buffered {
            tracing::info!("Sending RECORD + SETRATEANCHORTIME for buffered NTP stream...");
            let _ =
                tokio::time::timeout(Duration::from_millis(500), self.connection.record()).await;
            self.connection
                .send_set_rate_anchor_time_at(1.0, start_ts)
                .await?;
        } else {
            // Send RECORD request to start buffering on device.
            // For non-PTP (AirPlay 1 / NTP) devices where RECORD is
            // deferred until the actual streaming begins.
            let connection = self.connection.clone();
            tokio::spawn(async move {
                // Short delay to allow streamer to fill buffer and start sending
                tokio::time::sleep(Duration::from_millis(100)).await;
                tracing::info!("Sending RECORD request to device...");
                match connection.record().await {
                    Ok(()) => tracing::info!("RECORD request accepted by device"),
                    Err(e) => tracing::error!("RECORD request failed: {}", e),
                }
            });
        }

        let res = streamer.stream(source).await;
        drop(streamer_guard);
        let (end_seq, end_ts, end_nonce) = streamer.rtp_position().await;
        self.connection
            .set_rtp_position(end_seq, end_ts, end_nonce)
            .await;
        // On normal EOF, allow the receiver's buffered tail (latency_ms) to
        // finish playing out before returning so neither a subsequent track's
        // FLUSH nor an immediate disconnect() clips the end of the track.
        if res.is_ok() {
            let drain_ms = u64::from(self.config.latency_ms);
            if drain_ms > 0 {
                tokio::time::sleep(Duration::from_millis(drain_ms)).await;
            }
        }
        res
    }

    // === Events ===

    /// Subscribe to client events
    #[must_use]
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    /// Get current state
    pub async fn state(&self) -> ClientState {
        self.state.get().await
    }

    /// Subscribe to state changes
    #[must_use]
    pub fn subscribe_state(&self) -> tokio::sync::watch::Receiver<ClientState> {
        self.state.subscribe()
    }

    /// Get the shared PTP clock, if PTP timing is active.
    pub async fn ptp_clock(&self) -> Option<crate::protocol::ptp::handler::SharedPtpClock> {
        self.connection.ptp_clock().await
    }

    /// Return the parsed `AirPlay` 2 receiver audio capabilities (from `GET /info` + mDNS).
    pub async fn receiver_capabilities(&self) -> Option<crate::types::ReceiverAudioCapabilities> {
        self.connection.receiver_capabilities().await
    }

    /// Return the concrete negotiated stream parameters from `SETUP Step 2`.
    pub async fn negotiated_params(&self) -> Option<crate::types::NegotiatedStreamParams> {
        self.connection.negotiated_params().await
    }

    /// Send an `AirPlay` 2 `POST /feedback` keep-alive and return any stream
    /// telemetry plist reported by the receiver.
    ///
    /// # Errors
    ///
    /// Returns an error if not connected or the RTSP request fails.
    pub async fn send_feedback(
        &self,
    ) -> Result<Option<crate::protocol::plist::PlistValue>, AirPlayError> {
        self.ensure_connected().await?;
        self.connection.send_feedback().await
    }
}

/// RAOP-specific unified-client settings.
#[derive(Debug, Clone)]
pub struct RaopClientConfig {
    /// Send unencrypted 44.1 kHz 16-bit stereo PCM, not RSA-encrypted ALAC, to
    /// any device which does not advertise that it cannot take it. On by
    /// default: connecting is about 0.45 s quicker on a gen 1 `AirPort`
    /// Express, which then has no key to decrypt. Anyone on the network can
    /// read the audio, so turn it off where that matters.
    pub unencrypted_pcm: bool,
    /// How far ahead of playing audio is sent. Sound starts this long, plus
    /// the device's own quarter second, after the first packet. It is also
    /// the time there is to resend a lost packet and to ride out a stall, so
    /// raise it on a poor network.
    pub buffer: std::time::Duration,
    /// Continue after a short RECORD acknowledgement timeout for devices
    /// that accept media without responding to this request.
    pub allow_record_timeout: bool,
    /// Public key for a local development surrogate instead of the built-in
    /// Apple-compatible device key.
    pub rsa_public_key: Option<rsa::RsaPublicKey>,
    /// The device's `AirPlay` password, if it has one set.
    pub password: Option<crate::types::Password>,
}

impl Default for RaopClientConfig {
    fn default() -> Self {
        Self {
            unencrypted_pcm: true,
            allow_record_timeout: false,
            rsa_public_key: None,
            password: None,
            buffer: std::time::Duration::from_millis(500),
        }
    }
}

/// Whether nothing the device advertises rules out unencrypted PCM. An address
/// entered by hand advertises nothing.
fn accepts_unencrypted_pcm(device: &AirPlayDevice) -> bool {
    use crate::types::raop::{RaopCodec, RaopEncryption};

    device.raop_capabilities.as_ref().is_none_or(|caps| {
        (caps.encryption_types.is_empty() || caps.encryption_types.contains(&RaopEncryption::None))
            && (caps.codecs.is_empty() || caps.codecs.contains(&RaopCodec::Pcm))
    })
}

/// Unified `AirPlay` client configuration
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Preferred protocol
    pub preferred_protocol: PreferredProtocol,
    /// Legacy RAOP protocol behavior
    pub raop: RaopClientConfig,
    /// Connection timeout
    pub connection_timeout: std::time::Duration,
    /// Enable DACP remote control (RAOP)
    pub enable_dacp: bool,
    /// Enable metadata transmission
    pub enable_metadata: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            preferred_protocol: PreferredProtocol::PreferAirPlay2,
            raop: RaopClientConfig::default(),
            connection_timeout: std::time::Duration::from_secs(10),
            enable_dacp: true,
            enable_metadata: true,
        }
    }
}

/// Unified `AirPlay` client that supports both `AirPlay` 2 and `RAOP` protocols.
///
/// This client automatically selects the best available protocol for a device
/// (preferring `AirPlay` 2 by default) and provides a common interface for
/// connection, playback control, and streaming.
pub struct UnifiedAirPlayClient {
    /// Client configuration determining protocol selection and behavior
    config: ClientConfig,
    /// Currently active session (either `AirPlay` 2 or `RAOP`)
    session: Option<Box<dyn AirPlaySession>>,
    /// Information about the currently connected device
    device: Option<AirPlayDevice>,
    /// The protocol currently being used
    protocol: Option<SelectedProtocol>,
}

impl UnifiedAirPlayClient {
    /// Create new client with default configuration
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(ClientConfig::default())
    }

    /// Create client with custom configuration
    #[must_use]
    pub fn with_config(config: ClientConfig) -> Self {
        Self {
            config,
            session: None,
            device: None,
            protocol: None,
        }
    }

    /// Connect to a discovered device
    ///
    /// # Errors
    ///
    /// Returns error if connection fails or no protocol can be selected.
    pub async fn connect(&mut self, device: AirPlayDevice) -> Result<(), AirPlayError> {
        // Select protocol
        let protocol = select_protocol(&device, self.config.preferred_protocol).map_err(|e| {
            AirPlayError::ConnectionFailed {
                device_name: device.name.clone(),
                message: e.to_string(),
                source: None,
            }
        })?;

        // Create appropriate session
        let mut session: Box<dyn AirPlaySession> = match protocol {
            SelectedProtocol::AirPlay2 => Box::new(AirPlay2SessionImpl::new(
                device.clone(),
                AirPlayConfig::default(),
            )),
            SelectedProtocol::Raop => {
                // RaopSessionImpl uses IPv4-only sockets, so prefer any IPv4 address
                // (routable first, link-local second) before falling back to device.address().
                let addr = device
                    .ipv4_address()
                    .map_or_else(|| device.address(), std::net::IpAddr::V4);
                let port = device.raop_port.unwrap_or(5000);
                let mut config = self.config.raop.clone();
                config.unencrypted_pcm &= accepts_unencrypted_pcm(&device);
                Box::new(RaopSessionImpl::with_config(
                    &addr.to_string(),
                    port,
                    &config,
                ))
            }
        };

        // Connect
        session.connect().await?;

        self.session = Some(session);
        self.device = Some(device);
        self.protocol = Some(protocol);

        Ok(())
    }

    /// Disconnect from current device
    ///
    /// # Errors
    ///
    /// Returns error if disconnection fails.
    pub async fn disconnect(&mut self) -> Result<(), AirPlayError> {
        if let Some(ref mut session) = self.session {
            session.disconnect().await?;
        }
        self.session = None;
        self.device = None;
        self.protocol = None;
        Ok(())
    }

    /// Check if connected
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_connected())
    }

    /// Get selected protocol
    #[must_use]
    pub fn protocol(&self) -> Option<SelectedProtocol> {
        self.protocol
    }

    /// Get session reference
    #[must_use]
    pub fn session(&self) -> Option<&dyn AirPlaySession> {
        self.session.as_deref()
    }

    /// Get mutable session reference
    #[must_use]
    pub fn session_mut(&mut self) -> Option<&mut (dyn AirPlaySession + 'static)> {
        self.session.as_deref_mut()
    }

    /// Start playback
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails or not connected.
    pub async fn play(&mut self) -> Result<(), AirPlayError> {
        if let Some(session) = self.session_mut() {
            session.play().await
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Pause playback
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails or not connected.
    pub async fn pause(&mut self) -> Result<(), AirPlayError> {
        if let Some(session) = self.session_mut() {
            session.pause().await
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Stop playback
    ///
    /// # Errors
    ///
    /// Returns error if playback command fails or not connected.
    pub async fn stop(&mut self) -> Result<(), AirPlayError> {
        if let Some(session) = self.session_mut() {
            session.stop().await
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Set volume
    ///
    /// # Errors
    ///
    /// Returns error if volume command fails or not connected.
    pub async fn set_volume(&mut self, volume: f32) -> Result<(), AirPlayError> {
        if let Some(session) = self.session_mut() {
            session.set_volume(volume).await
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Stream audio data
    ///
    /// # Errors
    ///
    /// Returns error if streaming fails or not connected.
    pub async fn stream_audio(&mut self, data: &[u8]) -> Result<(), AirPlayError> {
        if let Some(session) = self.session_mut() {
            session.stream_audio(data).await
        } else {
            Err(AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
        }
    }

    /// Send track details to the device.
    ///
    /// # Errors
    ///
    /// Returns error if not connected or the device refuses.
    pub async fn set_metadata(&mut self, track: &TrackInfo) -> Result<(), AirPlayError> {
        self.require_session()?.set_metadata(track).await
    }

    /// Send cover art (JPEG or PNG) to the device.
    ///
    /// # Errors
    ///
    /// Returns error if not connected or the device refuses.
    pub async fn set_artwork(&mut self, data: &[u8]) -> Result<(), AirPlayError> {
        self.require_session()?.set_artwork(data).await
    }

    /// Tell the device the position within the current track.
    ///
    /// # Errors
    ///
    /// Returns error if not connected, unsupported by the protocol, or refused.
    pub async fn set_progress(
        &mut self,
        position: std::time::Duration,
        duration: std::time::Duration,
    ) -> Result<(), AirPlayError> {
        self.require_session()?
            .set_progress(position, duration)
            .await
    }

    /// Delay between streaming audio and hearing it, when the session knows it.
    pub async fn output_latency(&self) -> Option<std::time::Duration> {
        self.session()?.output_latency().await
    }

    fn require_session(&mut self) -> Result<&mut (dyn AirPlaySession + 'static), AirPlayError> {
        self.session_mut()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: "none".to_string(),
            })
    }
}

impl Default for UnifiedAirPlayClient {
    fn default() -> Self {
        Self::new()
    }
}
