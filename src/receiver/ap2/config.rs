//! Configuration for `AirPlay` 2 Receiver

use super::features::{FeatureFlag, FeatureFlags, StatusFlags};
use super::profile::DeviceProfile;
use crate::types::RaopCodec as AudioFormat;

/// Configuration for an `AirPlay` 2 receiver instance
#[derive(Debug, Clone)]
pub struct Ap2Config {
    /// Device name (shown to senders)
    pub name: String,

    /// Unique device ID (typically MAC address format: AA:BB:CC:DD:EE:FF)
    pub device_id: String,

    /// Model identifier (e.g., "Receiver1,1" or "`AirPort10,115`")
    pub model: String,

    /// Manufacturer name
    pub manufacturer: String,

    /// Serial number (optional)
    pub serial_number: Option<String>,

    /// Firmware version
    pub firmware_version: String,

    /// RTSP/HTTP server port (default: 7000; `0` binds an ephemeral port)
    pub server_port: u16,

    /// Bind IP address (default: `"0.0.0.0"`)
    pub bind_addr: String,

    /// Whether to advertise over mDNS (`_airplay._tcp` / `_raop._tcp`, default: `true`).
    /// Set to `false` for in-process loopback testing.
    pub advertise_mdns: bool,

    /// Target device emulation profile (`Universal` or `AirPortExpressGen2`).
    pub profile: DeviceProfile,

    /// Enable password authentication
    pub password: Option<String>,

    /// Supported audio formats
    pub audio_formats: Vec<AudioFormat>,

    /// Enable multi-room support (feature bit 40)
    pub multi_room_enabled: bool,

    /// Audio buffer size in milliseconds
    pub buffer_size_ms: u32,

    /// Maximum concurrent sessions (usually 1)
    pub max_sessions: usize,

    /// Enable verbose protocol logging
    pub debug_logging: bool,
}

impl Default for Ap2Config {
    fn default() -> Self {
        Self {
            name: "AirPlay Receiver".to_string(),
            device_id: Self::generate_device_id(),
            model: "Receiver1,1".to_string(),
            manufacturer: "airplay2-rs".to_string(),
            serial_number: None,
            firmware_version: env!("CARGO_PKG_VERSION").to_string(),
            server_port: 7000,
            bind_addr: "0.0.0.0".to_string(),
            advertise_mdns: true,
            profile: DeviceProfile::Universal,
            password: None,
            audio_formats: vec![AudioFormat::Pcm, AudioFormat::Alac, AudioFormat::AacEld],
            multi_room_enabled: true,
            buffer_size_ms: 2000,
            max_sessions: 1,
            debug_logging: false,
        }
    }
}

impl Ap2Config {
    /// Create a new configuration with the given device name
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Create a configuration pre-populated to emulate an Apple `AirPort` Express
    /// 2nd gen (`AirPort10,115`, `AirTunes/366.0`, firmware `78100.3`).
    #[must_use]
    pub fn airport_express_gen2(name: impl Into<String>) -> Self {
        let spec = DeviceProfile::AirPortExpressGen2.spec();
        Self {
            name: name.into(),
            model: spec.model.to_string(),
            manufacturer: spec.manufacturer.to_string(),
            firmware_version: spec.firmware_revision.to_string(),
            profile: DeviceProfile::AirPortExpressGen2,
            ..Default::default()
        }
    }

    /// Set device emulation profile (updates model, manufacturer, and firmware version
    /// to match the profile defaults).
    #[must_use]
    pub fn with_profile(mut self, profile: DeviceProfile) -> Self {
        let spec = profile.spec();
        self.profile = profile;
        self.model = spec.model.to_string();
        self.manufacturer = spec.manufacturer.to_string();
        self.firmware_version = spec.firmware_revision.to_string();
        self
    }

    /// Disable mDNS service advertisement (useful for loopback / CI tests).
    #[must_use]
    pub fn without_mdns(mut self) -> Self {
        self.advertise_mdns = false;
        self
    }

    /// Set the IP address to bind the TCP/UDP listeners to (e.g. `"127.0.0.1"`).
    #[must_use]
    pub fn with_bind_addr(mut self, addr: impl Into<String>) -> Self {
        self.bind_addr = addr.into();
        self
    }

    /// Set password protection
    #[must_use]
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Disable multi-room support
    #[must_use]
    pub fn without_multi_room(mut self) -> Self {
        self.multi_room_enabled = false;
        self
    }

    /// Set custom server port
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.server_port = port;
        self
    }

    /// Generate a random device ID in MAC address format
    fn generate_device_id() -> String {
        use rand::RngExt;
        let mut rng = rand::rng();
        let bytes: [u8; 6] = rng.random();
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
        )
    }

    /// Calculate feature flags based on configuration
    #[must_use]
    pub fn feature_flags(&self) -> u64 {
        let mut flags = if self.multi_room_enabled {
            FeatureFlags::multi_room_receiver()
        } else {
            FeatureFlags::audio_receiver()
        };

        // Add compatibility flags
        flags.set(FeatureFlag::Video);
        flags.set(FeatureFlag::Photo);
        flags.set(FeatureFlag::UnifiedMediaControl);

        flags.raw()
    }

    /// Get status flags for TXT record
    #[must_use]
    pub fn status_flags(&self) -> u32 {
        let flags = if self.password.is_some() {
            StatusFlags::with_password()
        } else {
            StatusFlags::healthy()
        };

        flags.raw()
    }

    /// Check if password authentication is enabled
    #[must_use]
    pub fn has_password(&self) -> bool {
        self.password.as_ref().is_some_and(|p| !p.is_empty())
    }

    /// Validate password requirements
    ///
    /// # Errors
    ///
    /// Returns `PasswordValidationError` if password does not meet requirements.
    pub fn validate_password(password: &str) -> Result<(), PasswordValidationError> {
        if password.is_empty() {
            return Err(PasswordValidationError::Empty);
        }

        if password.len() < 4 {
            return Err(PasswordValidationError::TooShort { min: 4 });
        }

        if password.len() > 64 {
            return Err(PasswordValidationError::TooLong { max: 64 });
        }

        // Check for problematic characters
        if password.contains('\0') {
            return Err(PasswordValidationError::InvalidCharacter('\0'));
        }

        Ok(())
    }
}

/// Builder for `Ap2Config` with validation
pub struct Ap2ConfigBuilder {
    config: Ap2Config,
}

impl Ap2ConfigBuilder {
    /// Create a new builder with default configuration
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: Ap2Config::default(),
        }
    }

    /// Set device name
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.config.name = name.into();
        self
    }

    /// Set device ID (MAC address format)
    #[must_use]
    pub fn device_id(mut self, id: impl Into<String>) -> Self {
        self.config.device_id = id.into();
        self
    }

    /// Set password protection
    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.config.password = Some(password.into());
        self
    }

    /// Set server port
    #[must_use]
    pub fn port(mut self, port: u16) -> Self {
        self.config.server_port = port;
        self
    }

    /// Set audio buffer size in milliseconds
    #[must_use]
    pub fn buffer_size_ms(mut self, ms: u32) -> Self {
        self.config.buffer_size_ms = ms;
        self
    }

    /// Build the configuration
    ///
    /// # Errors
    ///
    /// Returns `ConfigError` if validation fails (e.g. empty name, invalid ID format)
    pub fn build(self) -> Result<Ap2Config, ConfigError> {
        // Validate configuration
        if self.config.name.is_empty() {
            return Err(ConfigError::InvalidName("Name cannot be empty".into()));
        }

        let parts: Vec<_> = self.config.device_id.split(':').collect();
        if parts.len() != 6
            || parts
                .iter()
                .any(|p| p.len() != 2 || !p.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(ConfigError::InvalidDeviceId(
                "Device ID must be in MAC address format XX:XX:XX:XX:XX:XX".into(),
            ));
        }

        if self.config.server_port == 0 {
            return Err(ConfigError::InvalidPort("Port cannot be 0".into()));
        }

        Ok(self.config)
    }
}

impl Default for Ap2ConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Configuration error
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Invalid device name
    #[error("Invalid device name: {0}")]
    InvalidName(String),

    /// Invalid device ID
    #[error("Invalid device ID: {0}")]
    InvalidDeviceId(String),

    /// Invalid port number
    #[error("Invalid port: {0}")]
    InvalidPort(String),
}

/// Password validation error
#[derive(Debug, thiserror::Error)]
pub enum PasswordValidationError {
    /// Password is empty
    #[error("Password cannot be empty")]
    Empty,

    /// Password is too short
    #[error("Password too short (minimum {min} characters)")]
    TooShort {
        /// Minimum required length
        min: usize,
    },

    /// Password is too long
    #[error("Password too long (maximum {max} characters)")]
    TooLong {
        /// Maximum allowed length
        max: usize,
    },

    /// Password contains invalid character
    #[error("Password contains invalid character: {0:?}")]
    InvalidCharacter(char),
}
