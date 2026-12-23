//! `AirPlay` receiver configuration

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use crate::discovery::advertiser::RaopCapabilities;

/// Receiver configuration
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
/// Device-specific RAOP behavior, selected clearly instead of silently
/// changing the generic receiver into an emulated device.
pub enum RaopReceiverProfile {
    /// Generic RAOP behavior. This is not a representation of particular hardware.
    #[default]
    Generic,
    /// Draft gen 1 behavior derived from named, measured RAOP observations.
    /// Only the declared interoperable scenarios are represented. It is not a
    /// qualified device surrogate and must not claim complete firmware fidelity.
    AirPortExpressGen1Draft,
}

#[derive(Debug, Clone)]
/// Receiver configuration.
pub struct ReceiverConfig {
    /// Device name shown to senders
    pub name: String,

    /// Address for the RTSP listener (defaults to all IPv4 interfaces).
    pub bind_addr: IpAddr,

    /// RTSP listen port (0 = auto-assign)
    pub port: u16,

    /// Optional MAC identity override. It must match the RAOP service identifier
    /// and the identity signed into Apple-Challenge responses. If omitted, the
    /// same discovered interface identity used by the advertiser is selected.
    pub device_mac: Option<[u8; 6]>,

    /// RSA private key used to decrypt OAEP-wrapped session AES keys.
    /// Required when accepting an RSA-encrypted ANNOUNCE.
    pub rsa_private_key: Option<crate::protocol::crypto::RaopRsaPrivateKey>,

    /// Whether to advertise this receiver over mDNS.
    /// Disable this for private or loopback-only test receivers.
    pub advertise: bool,
    /// Require this password from senders, by HTTP Digest authentication.
    pub password: Option<crate::types::Password>,

    /// Explicitly selected RAOP behavior profile. Defaults to generic behavior;
    /// selecting a draft hardware profile does not promote its qualification.
    pub raop_profile: RaopReceiverProfile,

    /// Receiver capabilities
    pub capabilities: RaopCapabilities,

    /// Session timeout
    pub session_timeout: Duration,

    /// Allow session preemption
    pub allow_preemption: bool,

    /// Target audio latency in milliseconds
    pub latency_ms: u32,

    /// Jitter buffer configuration
    pub jitter_buffer_depth: usize,

    /// Audio output device (None = default)
    pub audio_device: Option<String>,

    /// Initial volume (0.0 to 1.0)
    pub initial_volume: f32,

    /// Enable debug logging
    pub debug: bool,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            name: "AirPlay Receiver".to_string(),
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 5000,
            device_mac: None,
            rsa_private_key: None,
            advertise: true,
            password: None,
            raop_profile: RaopReceiverProfile::default(),
            capabilities: RaopCapabilities::default(),
            session_timeout: Duration::from_secs(60),
            allow_preemption: true,
            latency_ms: 2000,
            jitter_buffer_depth: 50,
            audio_device: None,
            initial_volume: 1.0,
            debug: false,
        }
    }
}

impl ReceiverConfig {
    /// Create with custom name
    pub fn with_name(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Set port
    #[must_use]
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Set latency
    #[must_use]
    pub fn latency_ms(mut self, ms: u32) -> Self {
        self.latency_ms = ms;
        self
    }

    /// Set audio device
    #[must_use]
    pub fn audio_device(mut self, device: impl Into<String>) -> Self {
        self.audio_device = Some(device.into());
        self
    }
}
