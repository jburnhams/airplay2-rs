//! Declarative device emulation profiles for [`crate::receiver::ap2::AirPlay2Receiver`].
//!
//! A [`DeviceProfile`] decouples the universal `AirPlay` 2 protocol engine from
//! device-specific wire identity and quirks:
//!
//! - [`DeviceProfile::Universal`] advertises the full modern capability set (`audioFormats` with
//!   16/24-bit PCM, ALAC, AAC-LC, and AAC-ELD at 44.1/48 kHz, both realtime `type=96` and buffered
//!   `type=103`, PTP + NTP).
//! - [`DeviceProfile::AirPortExpressGen2`] reproduces a physical Apple AirPort Express 2nd gen
//!   (`AirPort10,115`, `AirTunes/366.0`, firmware `78100.3`) down to its exact `OPTIONS` `Public`
//!   header, `Server: AirTunes/366.0`, 16-key `GET /info` plist (omitting `audioFormats`), and RTSP
//!   state/error codes.

use std::collections::HashMap;

use super::config::Ap2Config;
use crate::protocol::plist::PlistValue;
use crate::protocol::rtsp::StatusCode;
use crate::types::audio_format_flags;

/// Target device emulation profile for [`crate::receiver::ap2::AirPlay2Receiver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceProfile {
    /// Universal modern `AirPlay` 2 receiver advertising all supported stereo
    /// formats (16/24-bit PCM & ALAC, AAC-LC, AAC-ELD at 44.1/48 kHz) and both
    /// realtime (`type=96`) and buffered (`type=103`) audio.
    #[default]
    Universal,

    /// Exact behavioral emulation of Apple `AirPort10,115` (`AirPort` Express 2nd
    /// gen, `AirTunes/366.0`, firmware `78100.3`, `sdk: "AirPlay;2.0.2"`).
    AirPortExpressGen2,
}

/// Wire-level identity and protocol quirks derived from a [`DeviceProfile`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Profile quirk flags are independent protocol behavior toggles"
)]
pub struct ProfileSpec {
    /// Value of the RTSP `Server:` header (e.g. `"AirTunes/366.0"`).
    pub server_header: &'static str,
    /// Value of the `OPTIONS` `Public:` header.
    pub public_methods: &'static str,
    /// Default `model` string (e.g. `"AirPort10,115"`).
    pub model: &'static str,
    /// Default `manufacturer` string (e.g. `"Apple Inc."`).
    pub manufacturer: &'static str,
    /// Default `sourceVersion` string (e.g. `"366.0"`).
    pub source_version: &'static str,
    /// Default `protocolVersion` string (e.g. `"1.1"`).
    pub protocol_version: &'static str,
    /// Default `firmwareRevision` string (e.g. `"78100.3"`).
    pub firmware_revision: &'static str,
    /// Default `firmwareBuildDate` string (if present in `GET /info`).
    pub firmware_build_date: Option<&'static str>,
    /// Default `build` string (if present in `GET /info`).
    pub build: Option<&'static str>,
    /// Default `sdk` string (if present in `GET /info`).
    pub sdk: Option<&'static str>,
    /// Default 64-bit `features` bitmask.
    pub features: u64,
    /// Default `statusFlags` integer.
    pub status_flags: u32,
    /// Whether `GET /info` includes an explicit `audioFormats` array.
    pub emit_audio_formats: bool,
    /// Supported stereo `audioFormat` bitmask for realtime (`type=100`) and
    /// buffered (`type=101`) streams.
    pub audio_format_mask: u64,
    /// Whether `POST /feedback` returns `200 OK` even before pairing completes.
    pub allow_unauth_feedback: bool,
    /// Status code returned for unauthenticated session methods (`SETUP`/`RECORD`).
    pub unauth_session_status: StatusCode,
    /// Whether `SETRATEANCHORTIME` requires PTP timing (returns `400` under NTP).
    pub require_ptp_for_setrateanchortime: bool,
    /// Whether `GET_PARAMETER`/`SET_PARAMETER` require an active `SETUP` session
    /// (returns `455` before `SETUP Step 1`).
    pub require_setup_for_parameters: bool,
    /// Whether RTSP `PAUSE` is implemented (`false` returns `501 Not Implemented`,
    /// matching `AirTunes/366.0`).
    pub pause_implemented: bool,
    /// Whether `SET_PARAMETER` accepts `application/x-dmap-tagged` and `image/*`
    /// (`false` returns `456 Header Field Not Valid`, matching headless `AirPort10,115`).
    pub accept_dmap_and_artwork: bool,
    /// Whether `FLUSH` requires an active `RECORD` state (`true` returns `455` before `RECORD`,
    /// matching physical `AirPort10,115`).
    pub require_record_for_flush: bool,
    /// Initial session volume in whole dB reported by `GET_PARAMETER volume` before any
    /// `SET_PARAMETER` (`-30` on physical `AirPort10,115`, `0` on `Universal`).
    pub initial_volume_db: i16,
}

impl DeviceProfile {
    /// Return the static [`ProfileSpec`] for this profile.
    #[must_use]
    pub const fn spec(self) -> ProfileSpec {
        match self {
            Self::Universal => ProfileSpec {
                server_header: "AirTunes/540.31",
                public_methods: "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, \
                                 OPTIONS, GET_PARAMETER, SET_PARAMETER, SETRATEANCHORTIME, \
                                 SETPEERS, POST, GET, PUT",
                model: "Receiver1,1",
                manufacturer: "airplay2-rs",
                source_version: "540.31",
                protocol_version: "1.1",
                firmware_revision: env!("CARGO_PKG_VERSION"),
                firmware_build_date: None,
                build: None,
                sdk: Some("AirPlay;2.0.2"),
                // Audio (9) | AudioMetaCovers (15) | AudioMetaProgress (16) | AudioMetaText (17)
                // | UnifiedMediaControl (32) | BufferedAudio (38) | PTP (40) | AirPlay2 (48)
                features: (1u64 << 9)
                    | (1u64 << 15)
                    | (1u64 << 16)
                    | (1u64 << 17)
                    | (1u64 << 32)
                    | (1u64 << 38)
                    | (1u64 << 40)
                    | (1u64 << 48),
                status_flags: 0x4,
                emit_audio_formats: true,
                // Advertise every stereo music format our receiver pipeline fully decodes:
                // - Always: PCM 16/24-bit, AAC-LC, AAC-ELD (44.1/48 kHz)
                // - With `decoders` (symphonia): also full ALAC 16/24-bit (compressed + verbatim)
                #[cfg(feature = "decoders")]
                audio_format_mask: audio_format_flags::ALL_SUPPORTED_STEREO,
                #[cfg(not(feature = "decoders"))]
                audio_format_mask: audio_format_flags::PCM_44100_16_2
                    | audio_format_flags::PCM_44100_24_2
                    | audio_format_flags::PCM_48000_16_2
                    | audio_format_flags::PCM_48000_24_2
                    | audio_format_flags::AAC_LC_44100_2
                    | audio_format_flags::AAC_LC_48000_2
                    | audio_format_flags::AAC_ELD_44100_2
                    | audio_format_flags::AAC_ELD_48000_2,
                allow_unauth_feedback: true,
                unauth_session_status: StatusCode(455),
                require_ptp_for_setrateanchortime: false,
                require_setup_for_parameters: false,
                pause_implemented: true,
                accept_dmap_and_artwork: true,
                require_record_for_flush: false,
                initial_volume_db: 0,
            },
            Self::AirPortExpressGen2 => ProfileSpec {
                server_header: "AirTunes/366.0",
                public_methods: "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, \
                                 OPTIONS, POST, GET, PUT",
                model: "AirPort10,115",
                manufacturer: "Apple Inc.",
                source_version: "366.0",
                protocol_version: "1.1",
                firmware_revision: "78100.3",
                firmware_build_date: Some("May 24 2019"),
                build: Some("28.0"),
                sdk: Some("AirPlay;2.0.2"),
                // Exact features bitmask advertised by physical AirPort10,115 (fw 78100.3)
                features: 496_155_768_982_016, // 0x0001_C340_405F_8A00
                status_flags: 0x4,
                emit_audio_formats: false,
                audio_format_mask: audio_format_flags::LEGACY_16BIT_STEREO,
                allow_unauth_feedback: true,
                unauth_session_status: StatusCode(455),
                require_ptp_for_setrateanchortime: true,
                require_setup_for_parameters: true,
                pause_implemented: false,
                accept_dmap_and_artwork: false,
                require_record_for_flush: true,
                initial_volume_db: -30,
            },
        }
    }

    /// Build the `GET /info` binary plist dictionary for this profile.
    #[must_use]
    pub fn build_info_plist(
        self,
        config: &Ap2Config,
        public_key: &[u8; 32],
        pairing_identity: &str,
    ) -> PlistValue {
        let spec = self.spec();
        let mut dict: HashMap<String, PlistValue> = HashMap::new();

        dict.insert("name".to_string(), PlistValue::String(config.name.clone()));
        dict.insert(
            "deviceID".to_string(),
            PlistValue::String(config.device_id.clone()),
        );
        dict.insert(
            "model".to_string(),
            PlistValue::String(config.model.clone()),
        );
        dict.insert(
            "manufacturer".to_string(),
            PlistValue::String(config.manufacturer.clone()),
        );
        dict.insert(
            "sourceVersion".to_string(),
            PlistValue::String(spec.source_version.to_string()),
        );
        dict.insert(
            "protocolVersion".to_string(),
            PlistValue::String(spec.protocol_version.to_string()),
        );
        dict.insert(
            "firmwareRevision".to_string(),
            PlistValue::String(config.firmware_version.clone()),
        );
        dict.insert(
            "pi".to_string(),
            PlistValue::String(pairing_identity.to_string()),
        );
        dict.insert("features".to_string(), PlistValue::from(spec.features));
        dict.insert(
            "statusFlags".to_string(),
            PlistValue::Integer(i64::from(config.status_flags())),
        );
        dict.insert("keepAliveLowPower".to_string(), PlistValue::Boolean(true));
        dict.insert(
            "keepAliveSendStatsAsBody".to_string(),
            PlistValue::Boolean(true),
        );

        if let Some(sdk) = spec.sdk {
            dict.insert("sdk".to_string(), PlistValue::String(sdk.to_string()));
        }
        if let Some(build) = spec.build {
            dict.insert("build".to_string(), PlistValue::String(build.to_string()));
        }
        if let Some(date) = spec.firmware_build_date {
            dict.insert(
                "firmwareBuildDate".to_string(),
                PlistValue::String(date.to_string()),
            );
        }

        // Standard 4-entry audioLatencies array matching Apple AirTunes/366.0
        let latencies = vec![
            Self::latency_entry(None, 100),
            Self::latency_entry(Some("default"), 100),
            Self::latency_entry(Some("media"), 100),
            Self::latency_entry(Some("telephony"), 100),
        ];
        dict.insert("audioLatencies".to_string(), PlistValue::Array(latencies));

        if spec.emit_audio_formats {
            // Modern AirPlay 2 receivers advertise explicit audioFormats bitmasks
            // for type=100 (realtime) and type=101 (buffered)
            let mut rt_dict = HashMap::new();
            rt_dict.insert("type".to_string(), PlistValue::Integer(100));
            rt_dict.insert(
                "audioInputFormats".to_string(),
                PlistValue::from(spec.audio_format_mask),
            );
            rt_dict.insert(
                "audioOutputFormats".to_string(),
                PlistValue::from(spec.audio_format_mask),
            );

            let mut buf_dict = HashMap::new();
            buf_dict.insert("type".to_string(), PlistValue::Integer(101));
            buf_dict.insert(
                "audioInputFormats".to_string(),
                PlistValue::from(spec.audio_format_mask),
            );
            buf_dict.insert(
                "audioOutputFormats".to_string(),
                PlistValue::from(spec.audio_format_mask),
            );

            dict.insert(
                "audioFormats".to_string(),
                PlistValue::Array(vec![
                    PlistValue::Dictionary(rt_dict),
                    PlistValue::Dictionary(buf_dict),
                ]),
            );
            dict.insert("pk".to_string(), PlistValue::Data(public_key.to_vec()));
            dict.insert("supportsPTP".to_string(), PlistValue::Boolean(true));
        }

        PlistValue::Dictionary(dict)
    }

    fn latency_entry(audio_type: Option<&str>, stream_type: i64) -> PlistValue {
        let mut d = HashMap::new();
        d.insert("type".to_string(), PlistValue::Integer(stream_type));
        d.insert("inputLatencyMicros".to_string(), PlistValue::Integer(0));
        d.insert("outputLatencyMicros".to_string(), PlistValue::Integer(0));
        if let Some(at) = audio_type {
            d.insert("audioType".to_string(), PlistValue::String(at.to_string()));
        }
        PlistValue::Dictionary(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DeviceCapabilities, ReceiverAudioCapabilities};

    #[test]
    fn test_airport_express_gen2_info_plist_matches_hardware_keys() {
        let cfg = Ap2Config::airport_express_gen2("bedroom");
        let plist = DeviceProfile::AirPortExpressGen2.build_info_plist(
            &cfg,
            &[0xAA; 32],
            "c6a2438b-4aae-41ee-aef0-24d8dc33c45f",
        );
        let dict = plist.as_dict().expect("plist must be dictionary");

        // Exact 16 keys observed on physical AirPort10,115 (fw 78100.3)
        let expected_keys = [
            "sdk",
            "pi",
            "firmwareRevision",
            "firmwareBuildDate",
            "manufacturer",
            "audioLatencies",
            "keepAliveLowPower",
            "keepAliveSendStatsAsBody",
            "model",
            "statusFlags",
            "deviceID",
            "build",
            "protocolVersion",
            "sourceVersion",
            "features",
            "name",
        ];
        assert_eq!(dict.len(), expected_keys.len());
        for key in expected_keys {
            assert!(dict.contains_key(key), "missing key {key}");
        }
        // Must NOT contain audioFormats (legacy AirPort10,115 omits it)
        assert!(!dict.contains_key("audioFormats"));
        assert_eq!(
            dict.get("model").and_then(PlistValue::as_str),
            Some("AirPort10,115")
        );
        assert_eq!(
            dict.get("sourceVersion").and_then(PlistValue::as_str),
            Some("366.0")
        );

        // Verify our sender's capability parser interprets it as 16-bit-capped, buffered + PTP
        let parsed =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());
        assert!(!parsed.has_explicit_audio_formats);
        assert!(!parsed.supports_24bit());
        assert!(parsed.supports_buffered_audio);
        assert!(parsed.supports_ptp);
    }

    #[test]
    fn test_universal_info_plist_advertises_all_stereo_formats() {
        let cfg = Ap2Config::new("Universal");
        let plist = DeviceProfile::Universal.build_info_plist(
            &cfg,
            &[0xBB; 32],
            "11111111-2222-3333-4444-555555555555",
        );
        let parsed =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());
        assert!(parsed.has_explicit_audio_formats);
        assert!(parsed.supports_24bit());
        assert!(parsed.supports_buffered_audio);
        assert!(parsed.supports_ptp);
        let expected_mask = DeviceProfile::Universal.spec().audio_format_mask;
        assert_eq!(parsed.realtime_formats, expected_mask);
        assert_eq!(parsed.buffered_formats, expected_mask);
    }
}
