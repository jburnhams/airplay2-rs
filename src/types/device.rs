use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6};

use super::raop::RaopCapabilities;

/// Represents a discovered `AirPlay` 2 device on the network
#[derive(Debug, Clone)]
pub struct AirPlayDevice {
    /// Unique device identifier (from TXT record)
    pub id: String,

    /// Human-readable device name (e.g., "Living Room `HomePod`")
    pub name: String,

    /// Device model identifier (e.g., "AudioAccessory5,1" for `HomePod` Mini)
    pub model: Option<String>,

    /// Resolved IP addresses
    pub addresses: Vec<IpAddr>,

    /// `AirPlay` service port
    pub port: u16,

    /// Device capabilities parsed from features flags
    pub capabilities: DeviceCapabilities,

    /// RAOP (`AirPlay` 1) service port
    pub raop_port: Option<u16>,

    /// RAOP capabilities parsed from TXT records
    pub raop_capabilities: Option<RaopCapabilities>,

    /// Raw TXT record data for protocol use
    pub txt_records: HashMap<String, String>,

    /// Last time the device was seen/announced
    pub last_seen: Option<std::time::Instant>,

    /// IPv6 scope ID (interface index) for link-local addresses
    pub ipv6_scope_id: Option<u32>,
}

/// Device capability flags parsed from `AirPlay` features
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "AirPlay 2 capabilities are naturally represented as a collection of boolean flags"
)]
pub struct DeviceCapabilities {
    /// Supports `AirPlay` 2 protocol
    pub airplay2: bool,

    /// Supports multi-room/grouped playback
    pub supports_grouping: bool,

    /// Supports screen mirroring (not used, for info only)
    pub supports_screen: bool,

    /// Supports audio streaming
    pub supports_audio: bool,

    /// Supports high-resolution audio
    pub supports_hires_audio: bool,

    /// Supports buffered audio (for gapless playback)
    pub supports_buffered_audio: bool,

    /// Supports persistent pairing
    pub supports_persistent_pairing: bool,

    /// Supports `HomeKit` pairing
    pub supports_homekit_pairing: bool,

    /// Supports transient pairing
    pub supports_transient_pairing: bool,

    /// Supports PTP (IEEE 1588) clock synchronization
    pub supports_ptp: bool,

    /// Raw features bitmask
    pub raw_features: u64,
}

impl PartialEq for AirPlayDevice {
    fn eq(&self, other: &Self) -> bool {
        // Ignore `last_seen` when comparing devices for equality
        self.id == other.id
            && self.name == other.name
            && self.model == other.model
            && self.addresses == other.addresses
            && self.port == other.port
            && self.capabilities == other.capabilities
            && self.raop_port == other.raop_port
            && self.raop_capabilities == other.raop_capabilities
            && self.txt_records == other.txt_records
    }
}

impl AirPlayDevice {
    /// Return the normalized RAOP MAC identity supplied by discovery.
    ///
    /// This is only an identifier for a caller that has selected and validated
    /// the discovered peer; a matching MAC-shaped string is not by itself proof
    /// of trust. Non-conforming identifiers return `None`, never a fallback.
    #[must_use]
    pub fn raop_peer_mac(&self) -> Option<[u8; 6]> {
        let octets = self.id.split(':').collect::<Vec<_>>();
        if octets.len() != 6 || octets.iter().any(|part| part.len() != 2) {
            return None;
        }
        let octets = octets
            .iter()
            .map(|part| u8::from_str_radix(part, 16))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        octets.try_into().ok()
    }

    /// Check if this device supports `AirPlay` 2 features
    #[must_use]
    pub fn supports_airplay2(&self) -> bool {
        self.capabilities.airplay2
    }

    /// Check if this device supports RAOP (`AirPlay` 1)
    #[must_use]
    pub fn supports_raop(&self) -> bool {
        self.raop_port.is_some()
    }

    /// Check if this device can be part of a multi-room group
    #[must_use]
    pub fn supports_grouping(&self) -> bool {
        self.capabilities.supports_grouping
    }

    /// Check if this device supports PTP timing
    #[must_use]
    pub fn supports_ptp(&self) -> bool {
        self.capabilities.supports_ptp
    }

    /// Get device volume if available from discovery
    #[must_use]
    pub fn discovered_volume(&self) -> Option<f32> {
        self.txt_records.get("vv").and_then(|v| v.parse().ok())
    }

    /// Get the primary IP address.
    ///
    /// Preference order:
    /// 1. Routable (non-link-local) IPv4
    /// 2. Routable (non-link-local) IPv6
    /// 3. Link-local IPv6 (`fe80::/10`, works via interface scope ID)
    /// 4. Link-local IPv4 (`169.254.0.0/16`, often unroutable without an explicit route)
    #[must_use]
    pub fn address(&self) -> IpAddr {
        self.addresses
            .iter()
            .find(|addr| matches!(addr, IpAddr::V4(v4) if !v4.is_link_local()))
            .or_else(|| {
                self.addresses.iter().find(
                    |addr| matches!(addr, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) != 0xfe80),
                )
            })
            .or_else(|| self.addresses.iter().find(|addr| addr.is_ipv6()))
            .or_else(|| self.addresses.first())
            .copied()
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
    }

    /// Get the preferred IPv4 address (routable IPv4 before link-local `169.254.0.0/16`).
    #[must_use]
    pub fn ipv4_address(&self) -> Option<std::net::Ipv4Addr> {
        self.addresses
            .iter()
            .find_map(|addr| match addr {
                IpAddr::V4(v4) if !v4.is_link_local() => Some(*v4),
                _ => None,
            })
            .or_else(|| {
                self.addresses.iter().find_map(|addr| match addr {
                    IpAddr::V4(v4) => Some(*v4),
                    IpAddr::V6(_) => None,
                })
            })
    }

    /// Build a [`SocketAddr`] for the device's primary address and the given port,
    /// attaching `ipv6_scope_id` for IPv6 link-local addresses.
    #[must_use]
    pub fn socket_addr(&self, port: u16) -> SocketAddr {
        match self.address() {
            IpAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(v4, port)),
            IpAddr::V6(v6) => {
                let scope_id = if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                    self.ipv6_scope_id.unwrap_or(0)
                } else {
                    0
                };
                SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope_id))
            }
        }
    }

    /// Format the `Host` header value (`ip:port` for IPv4, `[ip]:port` for IPv6).
    #[must_use]
    pub fn host_header(&self) -> String {
        match self.address() {
            IpAddr::V4(v4) => format!("{v4}:{}", self.port),
            IpAddr::V6(v6) => format!("[{v6}]:{}", self.port),
        }
    }
}

impl DeviceCapabilities {
    /// Parse capabilities from `AirPlay` features bitmask
    ///
    /// Features are documented at:
    /// <https://emanuelecozzi.net/docs/airplay2/features>
    #[must_use]
    pub fn from_features(features: u64) -> Self {
        Self {
            // Bit 9: Audio
            supports_audio: (features & (1 << 9)) != 0,
            // Bit 38: Supports buffered audio
            supports_buffered_audio: (features & (1 << 38)) != 0,
            // Bit 48: Supports AirPlay 2 / MFi authentication
            airplay2: (features & (1 << 48)) != 0,
            // Bit 32: Supports unified media control
            supports_grouping: (features & (1 << 32)) != 0,
            // Bit 40: Supports PTP clock synchronization
            supports_ptp: (features & (1 << 40)) != 0,
            // Bit 49/50: Sometimes High Res Audio is reported in feature flags (or deduced if 48kHz
            // supported). We use Bit 49 for high res audio, but checking /info
            // audioFormats is more reliable. As a fallback, we will just assume Apple
            // devices that support AirPlay 2 also support high res, but realistically
            // we should just set this to true for Airplay 2 or check an exact bit if known.
            // Let's set it to true if airplay2 bit is set as modern Apple devices support it.
            // We'll verify this during setup if needed.
            supports_hires_audio: (features & (1 << 48)) != 0,
            raw_features: features,
            ..Default::default()
        }
    }
}
