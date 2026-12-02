use std::time::Duration;

use crate::audio::AudioCodec;

/// Timing protocol to use for clock synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimingProtocol {
    /// NTP-style timing (`AirPlay` 1 / RAOP legacy).
    Ntp,
    /// PTP (IEEE 1588) timing for `AirPlay` 2 devices.
    Ptp,
    /// Automatically select based on device capabilities.
    /// Uses PTP if the device supports it, otherwise falls back to NTP.
    #[default]
    Auto,
}

/// Streaming transport mode for `AirPlay` 2 audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioStreamMode {
    /// Realtime UDP streaming (`type=96`, default, lowest latency).
    #[default]
    Realtime,
    /// Buffered TCP streaming (`type=103`, reliable TCP delivery with
    /// `SETRATEANCHORTIME` clock anchoring).
    Buffered,
    /// Automatically choose `Buffered` (`type=103`) when the receiver advertises
    /// both buffered audio and PTP timing (and NTP isn't forced), otherwise
    /// fall back to `Realtime` (`type=96`).
    Auto,
}

/// Configuration for `AirPlay` client behavior
#[derive(Debug, Clone)]
pub struct AirPlayConfig {
    /// Timeout for device discovery scan (default: 5 seconds)
    pub discovery_timeout: Duration,

    /// Timeout for connection attempts (default: 10 seconds)
    pub connection_timeout: Duration,

    /// Interval for polling playback state (default: 500ms)
    pub state_poll_interval: Duration,

    /// Enable debug logging of protocol messages
    pub debug_protocol: bool,

    /// Number of reconnection attempts (default: 3)
    pub reconnect_attempts: u32,

    /// Delay between reconnection attempts (default: 1 second)
    pub reconnect_delay: Duration,

    /// Audio buffer size in frames (default: 44100 = 1 second at 44.1kHz)
    pub audio_buffer_frames: usize,

    /// Path to store persistent pairing keys (None = transient only)
    pub pairing_storage_path: Option<std::path::PathBuf>,

    /// Audio codec to use for streaming (default: PCM - uncompressed)
    pub audio_codec: AudioCodec,

    /// Prefer high-resolution audio (24-bit/48kHz) if supported by the device.
    /// Default is false (16-bit/44.1kHz).
    pub prefer_hires_audio: bool,

    /// Optional PIN for pairing (if device requires one)
    pub pin: Option<String>,

    /// Bitrate for AAC encoding (bps) (default: `128_000`)
    pub aac_bitrate: u32,

    /// Timing protocol for clock synchronization (default: Auto)
    pub timing_protocol: TimingProtocol,

    /// PTP priority1 value (lower = higher priority).
    /// When `None` (default), uses 255 so `HomePod` (248) wins BMCA and we become slave.
    /// Set to e.g. `Some(128)` to force this client to become PTP master.
    pub ptp_priority: Option<u8>,

    /// Target real-time playback buffer latency in milliseconds (default: 250 ms).
    /// Controls `latencyMin` in SETUP Step 2 and the `TimeAnnounce` anchor lead time.
    /// Lower values (e.g., 100 ms) reduce time-to-first-audio on warm sessions.
    pub latency_ms: u32,

    /// `AirPlay` 2 audio transport mode (`Realtime` UDP `type=96` or `Buffered` TCP `type=103`).
    pub stream_mode: AudioStreamMode,

    /// Bit depth for PCM and ALAC streaming (`16` or `24`, default: `16`).
    ///
    /// Note: Some older receivers (such as `AirPort10,115` / `AirPort` Express 2nd gen)
    /// have a 16-bit internal output pipeline and clip or stall on 24-bit streams;
    /// 24-bit ALAC (`1 << 19` / `1 << 21`) and L24 PCM (`1 << 13` / `1 << 17`) are intended
    /// for receivers with true 24-bit pipelines such as `HomePod`, Apple TV, Shairport Sync,
    /// and modern `AirPlay` 2 speakers.
    pub bit_depth: u8,

    /// Automatically negotiate codec, sample rate, and bit depth against the
    /// receiver's `GET /info` `audioFormats` capabilities (default: `true`).
    ///
    /// When `true`, requests like `bit_depth = 24` are safely clamped to 16-bit
    /// on legacy receivers (such as `AirPort10,115`) that omit `audioFormats` or
    /// only advertise 16-bit formats. Set to `false` to force exact settings.
    pub auto_negotiate_format: bool,
}

impl Default for AirPlayConfig {
    fn default() -> Self {
        Self {
            discovery_timeout: Duration::from_secs(5),
            connection_timeout: Duration::from_secs(10),
            state_poll_interval: Duration::from_millis(500),
            debug_protocol: false,
            reconnect_attempts: 3,
            reconnect_delay: Duration::from_secs(1),
            audio_buffer_frames: 44100,
            pairing_storage_path: None,
            audio_codec: AudioCodec::Pcm, // Default to uncompressed PCM
            prefer_hires_audio: false,
            pin: None,
            aac_bitrate: 128_000,
            timing_protocol: TimingProtocol::default(),
            ptp_priority: None,
            latency_ms: 250,
            stream_mode: AudioStreamMode::default(),
            bit_depth: 16,
            auto_negotiate_format: true,
        }
    }
}

impl AirPlayConfig {
    /// Create a new config builder
    #[must_use]
    pub fn builder() -> AirPlayConfigBuilder {
        AirPlayConfigBuilder::default()
    }
}

/// Builder for `AirPlayConfig`
#[derive(Debug, Clone, Default)]
pub struct AirPlayConfigBuilder {
    config: AirPlayConfig,
}

impl AirPlayConfigBuilder {
    /// Set discovery timeout
    #[must_use]
    pub fn discovery_timeout(mut self, timeout: Duration) -> Self {
        self.config.discovery_timeout = timeout;
        self
    }

    /// Set connection timeout
    #[must_use]
    pub fn connection_timeout(mut self, timeout: Duration) -> Self {
        self.config.connection_timeout = timeout;
        self
    }

    /// Set state polling interval
    #[must_use]
    pub fn state_poll_interval(mut self, interval: Duration) -> Self {
        self.config.state_poll_interval = interval;
        self
    }

    /// Enable protocol debug logging
    #[must_use]
    pub fn debug_protocol(mut self, enable: bool) -> Self {
        self.config.debug_protocol = enable;
        self
    }

    /// Set pairing storage path for persistent pairing
    #[must_use]
    pub fn pairing_storage(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.config.pairing_storage_path = Some(path.into());
        self
    }

    /// Set audio codec for streaming (PCM or ALAC)
    #[must_use]
    pub fn audio_codec(mut self, codec: AudioCodec) -> Self {
        self.config.audio_codec = codec;
        self
    }

    /// Prefer high-resolution audio (24-bit/48kHz) if supported by the device.
    #[must_use]
    pub fn prefer_hires_audio(mut self, prefer: bool) -> Self {
        self.config.prefer_hires_audio = prefer;
        self
    }

    /// Set PIN for pairing
    #[must_use]
    pub fn pin(mut self, pin: impl Into<String>) -> Self {
        self.config.pin = Some(pin.into());
        self
    }

    /// Set AAC bitrate in bits per second (default: `128_000`)
    #[must_use]
    pub fn aac_bitrate(mut self, bitrate: u32) -> Self {
        self.config.aac_bitrate = bitrate;
        self
    }

    /// Set timing protocol for clock synchronization
    #[must_use]
    pub fn timing_protocol(mut self, protocol: TimingProtocol) -> Self {
        self.config.timing_protocol = protocol;
        self
    }

    /// Set PTP priority1 value (lower = higher priority)
    #[must_use]
    pub fn ptp_priority(mut self, priority: u8) -> Self {
        self.config.ptp_priority = Some(priority);
        self
    }

    /// Set target real-time playback buffer latency in milliseconds (default: 250 ms)
    #[must_use]
    pub fn latency_ms(mut self, latency_ms: u32) -> Self {
        self.config.latency_ms = latency_ms.max(1);
        self
    }

    /// Set `AirPlay` 2 audio transport mode (`Realtime` UDP `type=96` or `Buffered` TCP `type=103`)
    #[must_use]
    pub fn stream_mode(mut self, mode: AudioStreamMode) -> Self {
        self.config.stream_mode = mode;
        self
    }

    /// Set bit depth for PCM and ALAC streaming (`16` or `24`, default: `16`)
    #[must_use]
    pub fn bit_depth(mut self, bit_depth: u8) -> Self {
        self.config.bit_depth = if bit_depth == 24 { 24 } else { 16 };
        self
    }

    /// Enable or disable automatic format negotiation against `GET /info`
    /// `audioFormats` (default: `true`).
    #[must_use]
    pub fn auto_negotiate_format(mut self, enable: bool) -> Self {
        self.config.auto_negotiate_format = enable;
        self
    }

    /// Build the configuration
    #[must_use]
    pub fn build(self) -> AirPlayConfig {
        self.config
    }
}
