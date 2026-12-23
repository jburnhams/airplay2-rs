//! `AirPlay` 2 Service Advertisement
//!
//! Handles mDNS advertisement for the `AirPlay` 2 receiver, making it
//! discoverable by iOS/macOS devices on the local network.

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::receiver::ap2::config::Ap2Config;
use crate::receiver::ap2::profile::DeviceProfile;

/// TXT record keys for `AirPlay` 2 service advertisement
pub mod txt_keys {
    /// Access control level (0=any, 1=same network)
    pub const ACL: &str = "acl";
    /// Device ID (MAC address format)
    pub const DEVICE_ID: &str = "deviceid";
    /// Feature flags (64-bit hex)
    pub const FEATURES: &str = "features";
    /// Firmware source version
    pub const FIRMWARE_VERSION: &str = "fv";
    /// Group UUID (for multi-room)
    pub const GROUP_UUID: &str = "gid";
    /// Group contains group leader (`0` or `1`)
    pub const GROUP_CONTAINS_LEADER: &str = "gcgl";
    /// Model identifier
    pub const MODEL: &str = "model";
    /// Protocol version
    pub const PROTOCOL_VERSION: &str = "protovers";
    /// Public key (Ed25519, base64)
    pub const PUBLIC_KEY: &str = "pk";
    /// Pairing identity (UUID)
    pub const PAIRING_IDENTITY: &str = "pi";
    /// Required sender features (hex)
    pub const REQUIRED_SENDER: &str = "rsf";
    /// Source version
    pub const SOURCE_VERSION: &str = "srcvers";
    /// Status flags
    pub const STATUS_FLAGS: &str = "flags";
    /// Serial number
    pub const SERIAL_NUMBER: &str = "serialNumber";
    /// Manufacturer
    pub const MANUFACTURER: &str = "manufacturer";
    /// OS build version
    pub const OS_BUILD: &str = "osvers";
    /// Volume control type
    pub const VOLUME_CONTROL: &str = "vv";
}

const PASSWORD_REQUIRED_FLAG: u32 = 1 << 4;
const PASSWORD_CONFIGURED_FLAG: u32 = 1 << 5;

/// Builder for `AirPlay` 2 TXT records
#[derive(Debug, Clone)]
pub struct Ap2TxtRecord {
    entries: HashMap<String, String>,
}

impl Ap2TxtRecord {
    /// Create TXT record from receiver configuration
    #[must_use]
    pub fn from_config(config: &Ap2Config, public_key: &[u8; 32]) -> Self {
        let mut entries = HashMap::new();

        // Device identification
        entries.insert(txt_keys::DEVICE_ID.to_string(), config.device_id.clone());
        entries.insert(txt_keys::MODEL.to_string(), config.model.clone());
        entries.insert(
            txt_keys::MANUFACTURER.to_string(),
            config.manufacturer.clone(),
        );

        if let Some(ref serial) = config.serial_number {
            entries.insert(txt_keys::SERIAL_NUMBER.to_string(), serial.clone());
        }

        // Version information
        let spec = config.profile.spec();
        let fv = if config.profile == DeviceProfile::AirPortExpressGen2 {
            format!("p20.{}", config.firmware_version)
        } else {
            config.firmware_version.clone()
        };
        entries.insert(txt_keys::FIRMWARE_VERSION.to_string(), fv);
        entries.insert(
            txt_keys::SOURCE_VERSION.to_string(),
            spec.source_version.to_string(),
        );
        entries.insert(
            txt_keys::PROTOCOL_VERSION.to_string(),
            spec.protocol_version.to_string(),
        );

        // Feature flags (split into two 32-bit parts for compatibility)
        let features = if config.profile == DeviceProfile::AirPortExpressGen2 {
            // Exact mDNS features advertised by physical AirPort10,115 (0x445D0A00,0x1C340)
            0x0001_C340_445D_0A00u64
        } else {
            config.feature_flags()
        };
        let features_str = format!("0x{:X},0x{:X}", features & 0xFFFF_FFFF, features >> 32);
        entries.insert(txt_keys::FEATURES.to_string(), features_str);

        // Status flags
        let mut status_flags = config.status_flags();

        if config.password.is_some() {
            // Set password required flag if password is set
            status_flags |= PASSWORD_REQUIRED_FLAG;
        } else {
            // Clear password flags
            status_flags &= !(PASSWORD_REQUIRED_FLAG | PASSWORD_CONFIGURED_FLAG);
        }

        entries.insert(
            txt_keys::STATUS_FLAGS.to_string(),
            format!("0x{status_flags:X}"),
        );

        // Pairing identity (UUID derived from device ID)
        let pi = Self::derive_pairing_identity(&config.device_id);
        entries.insert(txt_keys::PAIRING_IDENTITY.to_string(), pi.clone());

        // Access control (0 = open, 1 = requires same network)
        entries.insert(txt_keys::ACL.to_string(), "0".to_string());

        if config.profile == DeviceProfile::AirPortExpressGen2 {
            // Exact AirPort10,115 mDNS fields: hex-encoded Ed25519 pk, rsf, gid, gcgl
            entries.insert(txt_keys::PUBLIC_KEY.to_string(), hex::encode(public_key));
            entries.insert(txt_keys::REQUIRED_SENDER.to_string(), "0x0".to_string());
            entries.insert(txt_keys::GROUP_UUID.to_string(), pi);
            entries.insert(txt_keys::GROUP_CONTAINS_LEADER.to_string(), "0".to_string());
        } else {
            // Public key for pairing (Ed25519, base64 encoded)
            let pk_b64 = base64::engine::general_purpose::STANDARD.encode(public_key);
            entries.insert(txt_keys::PUBLIC_KEY.to_string(), pk_b64);

            // Volume control type (2 = hardware volume control available)
            entries.insert(txt_keys::VOLUME_CONTROL.to_string(), "2".to_string());
        }

        Self { entries }
    }

    /// Build the companion `_raop._tcp` TXT record (`<MAC>@<name>`) required by
    /// macOS/iOS Control Center alongside `_airplay._tcp`.
    #[must_use]
    pub fn raop_from_config(config: &Ap2Config, public_key: &[u8; 32]) -> Self {
        let mut entries = HashMap::new();
        let spec = config.profile.spec();
        let features = if config.profile == DeviceProfile::AirPortExpressGen2 {
            0x0001_C340_445D_0A00u64
        } else {
            config.feature_flags()
        };
        let ft = format!("0x{:X},0x{:X}", features & 0xFFFF_FFFF, features >> 32);
        let fv = if config.profile == DeviceProfile::AirPortExpressGen2 {
            format!("p20.{}", config.firmware_version)
        } else {
            config.firmware_version.clone()
        };
        let cn = if config.profile == DeviceProfile::AirPortExpressGen2 {
            "0,1"
        } else {
            "0,1,2,3"
        };

        entries.insert("cn".to_string(), cn.to_string());
        entries.insert("da".to_string(), "true".to_string());
        entries.insert("et".to_string(), "0,4".to_string());
        entries.insert("ft".to_string(), ft);
        entries.insert("fv".to_string(), fv);
        entries.insert("md".to_string(), "2".to_string());
        entries.insert("am".to_string(), config.model.clone());
        entries.insert("sf".to_string(), format!("0x{:X}", config.status_flags()));
        entries.insert("tp".to_string(), "UDP".to_string());
        entries.insert("vn".to_string(), "65537".to_string());
        entries.insert("vs".to_string(), spec.source_version.to_string());
        entries.insert("pk".to_string(), hex::encode(public_key));

        Self { entries }
    }

    /// Derive pairing identity UUID from device ID
    fn derive_pairing_identity(device_id: &str) -> String {
        // Hash device ID to create deterministic UUID
        let mut hasher = Sha256::new();
        hasher.update(device_id.as_bytes());
        hasher.update(b"AirPlay2-PI");
        let hash = hasher.finalize();

        // Format as UUID (version 4 format, but deterministic)
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:\
             02x}{:02x}{:02x}",
            hash[0],
            hash[1],
            hash[2],
            hash[3],
            hash[4],
            hash[5],
            (hash[6] & 0x0f) | 0x40,
            hash[7], // Version 4
            (hash[8] & 0x3f) | 0x80,
            hash[9], // Variant 1
            hash[10],
            hash[11],
            hash[12],
            hash[13],
            hash[14],
            hash[15]
        )
    }

    /// Get all entries as key-value pairs
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Get a specific entry
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Update an entry
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.entries.insert(key.into(), value.into());
    }

    /// Update password status in TXT record
    pub fn update_password_status(&mut self, has_password: bool) {
        // Update status flags
        let mut status_flags = self
            .get(txt_keys::STATUS_FLAGS)
            .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);

        if has_password {
            status_flags |= PASSWORD_REQUIRED_FLAG | PASSWORD_CONFIGURED_FLAG;
        } else {
            status_flags &= !(PASSWORD_REQUIRED_FLAG | PASSWORD_CONFIGURED_FLAG);
        }

        self.set(txt_keys::STATUS_FLAGS, format!("0x{status_flags:X}"));
    }

    /// Convert to mdns-sd compatible format
    #[must_use]
    pub fn to_txt_properties(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// Service type for `AirPlay` 2
pub const AIRPLAY2_SERVICE_TYPE: &str = "_airplay._tcp.local.";

/// Companion RAOP (`AirTunes`) service type required by macOS/iOS Control Center
pub const RAOP_SERVICE_TYPE: &str = "_raop._tcp.local.";

/// `AirPlay` 2 service advertiser
///
/// Manages mDNS advertisement of both `_airplay._tcp` and `_raop._tcp` on the
/// local network using `mdns-sd`.
pub struct Ap2ServiceAdvertiser {
    config: Ap2Config,
    daemon: ServiceDaemon,
    service_info: Arc<RwLock<Option<ServiceInfo>>>,
    raop_service_info: Arc<RwLock<Option<ServiceInfo>>>,
    public_key: [u8; 32],
}

impl Ap2ServiceAdvertiser {
    /// Create a new advertiser with the given configuration
    ///
    /// # Errors
    ///
    /// Returns error if mDNS daemon initialization fails.
    pub fn new(config: Ap2Config, public_key: [u8; 32]) -> Result<Self, AdvertisementError> {
        let daemon =
            ServiceDaemon::new().map_err(|e| AdvertisementError::MdnsInit(e.to_string()))?;

        Ok(Self {
            config,
            daemon,
            service_info: Arc::new(RwLock::new(None)),
            raop_service_info: Arc::new(RwLock::new(None)),
            public_key,
        })
    }

    /// Start advertising the service (`_airplay._tcp` + companion `_raop._tcp`)
    ///
    /// # Errors
    ///
    /// Returns error if service creation or registration fails.
    pub async fn start(&self) -> Result<(), AdvertisementError> {
        let txt = Ap2TxtRecord::from_config(&self.config, &self.public_key);

        // Get local hostname
        let hostname = hostname::get().map_or_else(
            |_| "airplay-receiver".to_string(),
            |s| s.to_string_lossy().to_string(),
        );

        let service_info = ServiceInfo::new(
            AIRPLAY2_SERVICE_TYPE,
            &self.config.name,
            &format!("{hostname}.local."),
            "", // Let mdns-sd determine IP
            self.config.server_port,
            txt.to_txt_properties()
                .into_iter()
                .collect::<HashMap<String, String>>(),
        )
        .map_err(|e| AdvertisementError::ServiceCreate(e.to_string()))?
        .enable_addr_auto();

        // Register _airplay._tcp with daemon
        self.daemon
            .register(service_info.clone())
            .map_err(|e| AdvertisementError::Registration(e.to_string()))?;
        *self.service_info.write().await = Some(service_info);

        // Register companion _raop._tcp (<MAC_NO_COLONS>@<name>)
        let mac_compact = self.config.device_id.replace(':', "");
        let raop_instance = format!("{mac_compact}@{}", self.config.name);
        let raop_txt = Ap2TxtRecord::raop_from_config(&self.config, &self.public_key);
        let raop_info = ServiceInfo::new(
            RAOP_SERVICE_TYPE,
            &raop_instance,
            &format!("{hostname}.local."),
            "",
            self.config.server_port,
            raop_txt
                .to_txt_properties()
                .into_iter()
                .collect::<HashMap<String, String>>(),
        )
        .map_err(|e| AdvertisementError::ServiceCreate(e.to_string()))?
        .enable_addr_auto();
        self.daemon
            .register(raop_info.clone())
            .map_err(|e| AdvertisementError::Registration(e.to_string()))?;
        *self.raop_service_info.write().await = Some(raop_info);

        tracing::info!(
            "AirPlay 2 service advertised (_airplay._tcp + _raop._tcp): {} on port {}",
            self.config.name,
            self.config.server_port
        );

        Ok(())
    }

    /// Stop advertising the service
    ///
    /// # Errors
    ///
    /// Returns error if unregistration fails.
    pub async fn stop(&self) -> Result<(), AdvertisementError> {
        if let Some(service_info) = self.service_info.write().await.take() {
            self.daemon
                .unregister(service_info.get_fullname())
                .map_err(|e| AdvertisementError::Unregistration(e.to_string()))?;

            tracing::info!("AirPlay 2 service unregistered: {}", self.config.name);
        }
        if let Some(raop_info) = self.raop_service_info.write().await.take() {
            let _ = self.daemon.unregister(raop_info.get_fullname());
        }

        Ok(())
    }

    /// Update the advertised service name
    ///
    /// # Errors
    ///
    /// Returns error if re-registration fails.
    pub async fn update_name(&mut self, new_name: String) -> Result<(), AdvertisementError> {
        // Stop current advertisement
        self.stop().await?;

        // Update config
        self.config.name = new_name;

        // Re-advertise
        self.start().await
    }

    /// Update feature flags (e.g., when multi-room is enabled/disabled)
    ///
    /// # Errors
    ///
    /// Returns error if re-registration fails.
    pub async fn update_features(&self) -> Result<(), AdvertisementError> {
        // Re-register with updated TXT record
        self.stop().await?;
        self.start().await
    }

    /// Get the public key for pairing
    #[must_use]
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    /// Get the current configuration
    #[must_use]
    pub fn config(&self) -> &Ap2Config {
        &self.config
    }
}

/// Errors from service advertisement
#[derive(Debug, thiserror::Error)]
pub enum AdvertisementError {
    /// Failed to initialize mDNS daemon
    #[error("Failed to initialize mDNS daemon: {0}")]
    MdnsInit(String),

    /// Failed to create service info
    #[error("Failed to create service info: {0}")]
    ServiceCreate(String),

    /// Failed to register service
    #[error("Failed to register service: {0}")]
    Registration(String),

    /// Failed to unregister service
    #[error("Failed to unregister service: {0}")]
    Unregistration(String),
}
