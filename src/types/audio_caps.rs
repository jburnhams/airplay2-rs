//! `AirPlay` 2 receiver audio capability parsing (`GET /info` `audioFormats`)
//! and automatic stream format / transport mode negotiation.

use crate::audio::{AudioCodec, SampleFormat, SampleRate};
use crate::protocol::plist::PlistValue;
use crate::types::{AirPlayConfig, AudioStreamMode, DeviceCapabilities, TimingProtocol};

/// Standard `AirPlay` 2 `audioFormat` bitmask constants (used in `GET /info`
/// `audioFormats`, `SETUP` `audioFormat`, and `type=103` buffered SSRC).
pub mod audio_format_flags {
    use crate::audio::{AudioCodec, SampleRate};

    /// PCM 44.1 kHz, 16-bit, mono (bit 10)
    pub const PCM_44100_16_1: u64 = 1 << 10;
    /// PCM 44.1 kHz, 16-bit, stereo (bit 11)
    pub const PCM_44100_16_2: u64 = 1 << 11;
    /// PCM 44.1 kHz, 24-bit, mono (bit 12)
    pub const PCM_44100_24_1: u64 = 1 << 12;
    /// PCM 44.1 kHz, 24-bit, stereo (bit 13)
    pub const PCM_44100_24_2: u64 = 1 << 13;
    /// PCM 48 kHz, 16-bit, mono (bit 14)
    pub const PCM_48000_16_1: u64 = 1 << 14;
    /// PCM 48 kHz, 16-bit, stereo (bit 15)
    pub const PCM_48000_16_2: u64 = 1 << 15;
    /// PCM 48 kHz, 24-bit, mono (bit 16)
    pub const PCM_48000_24_1: u64 = 1 << 16;
    /// PCM 48 kHz, 24-bit, stereo (bit 17)
    pub const PCM_48000_24_2: u64 = 1 << 17;

    /// ALAC 44.1 kHz, 16-bit, stereo (bit 18)
    pub const ALAC_44100_16_2: u64 = 1 << 18;
    /// ALAC 44.1 kHz, 24-bit, stereo (bit 19)
    pub const ALAC_44100_24_2: u64 = 1 << 19;
    /// ALAC 48 kHz, 16-bit, stereo (bit 20)
    pub const ALAC_48000_16_2: u64 = 1 << 20;
    /// ALAC 48 kHz, 24-bit, stereo (bit 21)
    pub const ALAC_48000_24_2: u64 = 1 << 21;

    /// AAC-LC 44.1 kHz, stereo (bit 22)
    pub const AAC_LC_44100_2: u64 = 1 << 22;
    /// AAC-LC 48 kHz, stereo (bit 23)
    pub const AAC_LC_48000_2: u64 = 1 << 23;
    /// AAC-ELD 44.1 kHz, stereo (bit 24)
    pub const AAC_ELD_44100_2: u64 = 1 << 24;
    /// AAC-ELD 48 kHz, stereo (bit 25)
    pub const AAC_ELD_48000_2: u64 = 1 << 25;

    /// Opus 16 kHz, mono (bit 26, telephony/Siri)
    pub const OPUS_16000_1: u64 = 1 << 26;
    /// Opus 24 kHz, mono (bit 27, telephony/Siri)
    pub const OPUS_24000_1: u64 = 1 << 27;
    /// Opus 48 kHz, mono (bit 28, telephony/Siri)
    pub const OPUS_48000_1: u64 = 1 << 28;

    /// Baseline 16-bit stereo formats assumed when a legacy receiver (e.g.
    /// `AirPort10,115` / `AirTunes/366.0`) omits `audioFormats` from `GET /info`.
    pub const LEGACY_16BIT_STEREO: u64 = PCM_44100_16_2
        | PCM_48000_16_2
        | ALAC_44100_16_2
        | ALAC_48000_16_2
        | AAC_LC_44100_2
        | AAC_LC_48000_2
        | AAC_ELD_44100_2
        | AAC_ELD_48000_2;

    /// All stereo music formats supported by the `airplay2-rs` sender.
    pub const ALL_SUPPORTED_STEREO: u64 =
        LEGACY_16BIT_STEREO | PCM_44100_24_2 | PCM_48000_24_2 | ALAC_44100_24_2 | ALAC_48000_24_2;

    /// Bitmask of all 24-bit stereo formats.
    pub const ALL_24BIT_STEREO: u64 =
        PCM_44100_24_2 | PCM_48000_24_2 | ALAC_44100_24_2 | ALAC_48000_24_2;

    /// Bitmask of all 48 kHz stereo formats.
    pub const ALL_48KHZ_STEREO: u64 = PCM_48000_16_2
        | PCM_48000_24_2
        | ALAC_48000_16_2
        | ALAC_48000_24_2
        | AAC_LC_48000_2
        | AAC_ELD_48000_2;

    /// Map `(codec, sample_rate, bit_depth)` to its `AirPlay` 2 `audioFormat` bitmask.
    #[must_use]
    pub const fn to_mask(codec: AudioCodec, sample_rate: SampleRate, bit_depth: u8) -> u64 {
        let is_48k = matches!(sample_rate, SampleRate::Hz48000);
        let is_24bit = bit_depth == 24;
        match (codec, is_48k, is_24bit) {
            (AudioCodec::Pcm, false, false) => PCM_44100_16_2,
            (AudioCodec::Pcm, false, true) => PCM_44100_24_2,
            (AudioCodec::Pcm, true, false) => PCM_48000_16_2,
            (AudioCodec::Pcm, true, true) => PCM_48000_24_2,
            (AudioCodec::Alac, false, false) => ALAC_44100_16_2,
            (AudioCodec::Alac, false, true) => ALAC_44100_24_2,
            (AudioCodec::Alac, true, false) => ALAC_48000_16_2,
            (AudioCodec::Alac, true, true) => ALAC_48000_24_2,
            (AudioCodec::Aac, false, _) => AAC_LC_44100_2,
            (AudioCodec::Aac, true, _) => AAC_LC_48000_2,
            (AudioCodec::AacEld, false, _) => AAC_ELD_44100_2,
            (AudioCodec::AacEld, true, _) => AAC_ELD_48000_2,
            (AudioCodec::Opus, _, _) => 0,
        }
    }
}

/// Parsed `AirPlay` 2 receiver audio capabilities from `GET /info` and mDNS discovery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Receiver capability flags naturally map to independent boolean fields"
)]
pub struct ReceiverAudioCapabilities {
    /// Bitmask of realtime (`type=100`) audio formats from `GET /info` `audioFormats`.
    pub realtime_formats: u64,
    /// Bitmask of buffered (`type=101`) audio formats from `GET /info` `audioFormats`.
    pub buffered_formats: u64,
    /// `true` if the receiver explicitly returned an `audioFormats` array in `GET /info`.
    /// When `false` (e.g. `AirPort10,115`), 24-bit formats are NOT assumed supported.
    pub has_explicit_audio_formats: bool,
    /// Whether the receiver advertises buffered audio (`type=103`, feature bit 38).
    pub supports_buffered_audio: bool,
    /// Whether the receiver advertises PTP timing (feature bit 40 or `supportsPTP`).
    pub supports_ptp: bool,
    /// Whether the receiver advertises high-resolution audio (48 kHz / 24-bit).
    pub supports_hires_audio: bool,
    /// Receiver model string from `GET /info` (if present).
    pub model: Option<String>,
    /// Receiver source version from `GET /info` (if present).
    pub source_version: Option<String>,
}

/// Concrete stream parameters negotiated for an `AirPlay` 2 session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedStreamParams {
    /// Concrete transport mode (`Realtime` or `Buffered`, never `Auto`).
    pub stream_mode: AudioStreamMode,
    /// Negotiated audio codec.
    pub codec: AudioCodec,
    /// Negotiated sample rate (`44.1 kHz` or `48 kHz`).
    pub sample_rate: SampleRate,
    /// Negotiated bit depth (`16` or `24`).
    pub bit_depth: u8,
    /// Exact `AirPlay` 2 `audioFormat` bitmask for `SETUP Step 2`.
    pub audio_format_mask: u64,
}

impl NegotiatedStreamParams {
    /// Return the `AirPlay` 2 `SETUP` `ct` (compression type) field.
    #[must_use]
    pub const fn compression_type(self) -> u64 {
        match self.codec {
            AudioCodec::Pcm => 0x1,
            AudioCodec::Alac => 0x2,
            AudioCodec::Aac => 0x4,
            AudioCodec::AacEld => 0x8,
            AudioCodec::Opus => 0x0,
        }
    }

    /// Return the nominal `spf` (samples per frame / packet).
    #[must_use]
    pub const fn samples_per_frame(self) -> u32 {
        match self.codec {
            AudioCodec::Aac => 1024,
            AudioCodec::AacEld => 512,
            AudioCodec::Opus => 480,
            AudioCodec::Pcm | AudioCodec::Alac => 352,
        }
    }

    /// Return the corresponding [`SampleFormat`] for [`crate::streaming::PcmStreamer`].
    #[must_use]
    pub const fn sample_format(self) -> SampleFormat {
        if self.bit_depth == 24 && matches!(self.codec, AudioCodec::Pcm | AudioCodec::Alac) {
            SampleFormat::I24
        } else {
            SampleFormat::I16
        }
    }

    /// Return the `AirPlay` 2 buffered (`type=103`) RTP SSRC format identifier
    /// (`audioFormat_bit_index << 24`).
    #[must_use]
    pub const fn buffered_format_ssrc(self) -> u32 {
        if self.audio_format_mask == 0 {
            0x1200_0000
        } else {
            self.audio_format_mask.trailing_zeros() << 24
        }
    }
}

fn plist_u64(val: &PlistValue) -> Option<u64> {
    match val {
        PlistValue::UnsignedInteger(u) => Some(*u),
        PlistValue::Integer(i) if *i >= 0 =>
        {
            #[allow(clippy::cast_sign_loss, reason = "Guarded by *i >= 0")]
            Some(*i as u64)
        }
        _ => None,
    }
}

impl ReceiverAudioCapabilities {
    /// Build baseline capabilities from mDNS [`DeviceCapabilities`] alone
    /// (used when `GET /info` is unavailable or returns no `audioFormats`).
    #[must_use]
    pub fn from_device_capabilities(caps: &DeviceCapabilities) -> Self {
        Self {
            realtime_formats: 0,
            buffered_formats: 0,
            has_explicit_audio_formats: false,
            supports_buffered_audio: caps.supports_buffered_audio,
            supports_ptp: caps.supports_ptp,
            supports_hires_audio: caps.supports_hires_audio,
            model: None,
            source_version: None,
        }
    }

    /// Parse receiver audio capabilities from a `GET /info` plist combined with
    /// mDNS [`DeviceCapabilities`].
    #[must_use]
    pub fn from_info_plist(plist: &PlistValue, device_caps: &DeviceCapabilities) -> Self {
        let mut out = Self::from_device_capabilities(device_caps);

        let PlistValue::Dictionary(dict) = plist else {
            return out;
        };

        if let Some(PlistValue::String(m)) = dict.get("model") {
            out.model = Some(m.clone());
        }
        if let Some(PlistValue::String(sv)) =
            dict.get("sourceVersion").or_else(|| dict.get("srcvers"))
        {
            out.source_version = Some(sv.clone());
        }

        if let Some(features) = dict.get("features").and_then(plist_u64) {
            let parsed = DeviceCapabilities::from_features(features);
            out.supports_buffered_audio |= parsed.supports_buffered_audio;
            out.supports_ptp |= parsed.supports_ptp;
        }
        if let Some(PlistValue::Boolean(true)) = dict.get("supportsPTP") {
            out.supports_ptp = true;
        }

        if let Some(PlistValue::Array(entries)) = dict.get("audioFormats") {
            for entry in entries {
                let PlistValue::Dictionary(fmt_dict) = entry else {
                    continue;
                };
                let stream_type = fmt_dict.get("type").and_then(plist_u64).unwrap_or(100);
                let in_mask = fmt_dict
                    .get("audioInputFormats")
                    .and_then(plist_u64)
                    .unwrap_or(0);
                let out_mask = fmt_dict
                    .get("audioOutputFormats")
                    .and_then(plist_u64)
                    .unwrap_or(0);
                let mask = in_mask | out_mask;
                if mask == 0 {
                    continue;
                }
                out.has_explicit_audio_formats = true;
                match stream_type {
                    101 | 103 => out.buffered_formats |= mask,
                    _ => out.realtime_formats |= mask,
                }
            }
        }

        if out.buffered_formats != 0 {
            out.supports_buffered_audio = true;
        }
        let all_formats = out.realtime_formats | out.buffered_formats;
        if (all_formats
            & (audio_format_flags::ALL_24BIT_STEREO | audio_format_flags::ALL_48KHZ_STEREO))
            != 0
        {
            out.supports_hires_audio = true;
        }

        out
    }

    /// Return whether this receiver explicitly advertises 24-bit audio support.
    #[must_use]
    pub const fn supports_24bit(&self) -> bool {
        self.has_explicit_audio_formats
            && ((self.realtime_formats | self.buffered_formats)
                & audio_format_flags::ALL_24BIT_STEREO)
                != 0
    }

    /// Return the effective `audioFormat` bitmask for the given concrete `mode`.
    ///
    /// If the receiver omitted `audioFormats` from `GET /info` (e.g.
    /// `AirPort10,115`), returns [`audio_format_flags::LEGACY_16BIT_STEREO`]
    /// (capped at 16-bit).
    #[must_use]
    pub const fn supported_formats_for_mode(&self, mode: AudioStreamMode) -> u64 {
        if !self.has_explicit_audio_formats {
            return audio_format_flags::LEGACY_16BIT_STEREO;
        }
        let mask = match mode {
            AudioStreamMode::Buffered => {
                if self.buffered_formats != 0 {
                    self.buffered_formats
                } else {
                    self.realtime_formats
                }
            }
            AudioStreamMode::Realtime | AudioStreamMode::Auto => {
                if self.realtime_formats != 0 {
                    self.realtime_formats
                } else {
                    self.buffered_formats
                }
            }
        };
        if mask == 0 {
            audio_format_flags::LEGACY_16BIT_STEREO
        } else {
            mask
        }
    }

    /// Resolve [`AudioStreamMode::Auto`] into a concrete mode (`Buffered` or `Realtime`).
    #[must_use]
    pub fn resolve_stream_mode(&self, config: &AirPlayConfig) -> AudioStreamMode {
        match config.stream_mode {
            AudioStreamMode::Auto => {
                if self.supports_buffered_audio
                    && self.supports_ptp
                    && config.timing_protocol != TimingProtocol::Ntp
                {
                    AudioStreamMode::Buffered
                } else {
                    AudioStreamMode::Realtime
                }
            }
            explicit => explicit,
        }
    }

    /// Negotiate concrete stream parameters from `config` and these receiver
    /// capabilities.
    ///
    /// When `config.auto_negotiate_format` is `true`, the returned format is
    /// guaranteed to be supported by both the `airplay2-rs` sender and this
    /// receiver (with legacy receivers that omit `audioFormats` safely capped
    /// at 16-bit). When `false`, the user's explicit `(codec, hires, bit_depth)`
    /// settings are preserved verbatim.
    #[must_use]
    pub fn negotiate(&self, config: &AirPlayConfig) -> NegotiatedStreamParams {
        let ptp_available = self.supports_ptp && config.timing_protocol != TimingProtocol::Ntp;
        self.negotiate_with_ptp(config, ptp_available)
    }

    /// Negotiate concrete stream parameters given whether PTP timing (`use_ptp`)
    /// is actually active for this session.
    ///
    /// Resolving the effective transport (`Buffered` requires PTP; otherwise
    /// falls back to `Realtime`) *before* selecting the audio format ensures
    /// format selection always consults the active transport's capability mask.
    #[must_use]
    pub fn negotiate_with_ptp(
        &self,
        config: &AirPlayConfig,
        use_ptp: bool,
    ) -> NegotiatedStreamParams {
        let mut stream_mode = self.resolve_stream_mode(config);
        if stream_mode == AudioStreamMode::Buffered && !use_ptp {
            stream_mode = AudioStreamMode::Realtime;
        }
        let want_hires = config.prefer_hires_audio && self.supports_hires_audio;
        let want_sr = if want_hires {
            SampleRate::Hz48000
        } else {
            SampleRate::Hz44100
        };
        let want_24bit = config.bit_depth == 24
            && matches!(config.audio_codec, AudioCodec::Pcm | AudioCodec::Alac);
        let want_depth: u8 = if want_24bit { 24 } else { 16 };

        if !config.auto_negotiate_format {
            let mask = audio_format_flags::to_mask(config.audio_codec, want_sr, want_depth);
            return NegotiatedStreamParams {
                stream_mode,
                codec: config.audio_codec,
                sample_rate: want_sr,
                bit_depth: want_depth,
                audio_format_mask: mask,
            };
        }

        let supported =
            self.supported_formats_for_mode(stream_mode) & audio_format_flags::ALL_SUPPORTED_STEREO;

        // Build candidate preference list:
        // 1. Requested codec at (want_sr, want_depth) -> downgrade depth -> downgrade rate ->
        //    baseline
        // 2. Fallback codecs in lossless-first order (ALAC -> PCM -> AAC-LC -> AAC-ELD)
        let mut codec_order = Vec::with_capacity(4);
        if matches!(
            config.audio_codec,
            AudioCodec::Alac | AudioCodec::Pcm | AudioCodec::Aac | AudioCodec::AacEld
        ) {
            codec_order.push(config.audio_codec);
        }
        for c in [
            AudioCodec::Alac,
            AudioCodec::Pcm,
            AudioCodec::Aac,
            AudioCodec::AacEld,
        ] {
            if !codec_order.contains(&c) {
                codec_order.push(c);
            }
        }

        let rate_order: &[SampleRate] = if want_hires {
            &[SampleRate::Hz48000, SampleRate::Hz44100]
        } else {
            &[SampleRate::Hz44100, SampleRate::Hz48000]
        };

        // Prefer requested depth first, then fall back to the other supported
        // depth if the receiver explicitly advertises only 24-bit formats.
        let depth_order: &[u8] = if want_depth == 24 {
            &[24, 16]
        } else {
            &[16, 24]
        };

        for &codec in &codec_order {
            let depths: &[u8] = if matches!(codec, AudioCodec::Pcm | AudioCodec::Alac) {
                depth_order
            } else {
                &[16]
            };
            for &sr in rate_order {
                for &depth in depths {
                    let mask = audio_format_flags::to_mask(codec, sr, depth);
                    if mask != 0 && (supported & mask) != 0 {
                        return NegotiatedStreamParams {
                            stream_mode,
                            codec,
                            sample_rate: sr,
                            bit_depth: depth,
                            audio_format_mask: mask,
                        };
                    }
                }
            }
        }

        // Safe fallback: 16-bit 44.1 kHz ALAC
        NegotiatedStreamParams {
            stream_mode,
            codec: AudioCodec::Alac,
            sample_rate: SampleRate::Hz44100,
            bit_depth: 16,
            audio_format_mask: audio_format_flags::ALAC_44100_16_2,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn info_plist_with_formats(entries: Vec<(u64, u64, u64)>, features: u64) -> PlistValue {
        let arr: Vec<PlistValue> = entries
            .into_iter()
            .map(|(ty, in_fmt, out_fmt)| {
                let mut d = HashMap::new();
                d.insert("type".to_string(), PlistValue::UnsignedInteger(ty));
                d.insert(
                    "audioInputFormats".to_string(),
                    PlistValue::UnsignedInteger(in_fmt),
                );
                d.insert(
                    "audioOutputFormats".to_string(),
                    PlistValue::UnsignedInteger(out_fmt),
                );
                PlistValue::Dictionary(d)
            })
            .collect();
        let mut root = HashMap::new();
        root.insert(
            "features".to_string(),
            PlistValue::UnsignedInteger(features),
        );
        root.insert("audioFormats".to_string(), PlistValue::Array(arr));
        PlistValue::Dictionary(root)
    }

    #[test]
    fn test_airport_express_without_audio_formats_clamps_24bit_to_16bit() {
        // AirPort10,115 omits audioFormats from GET /info and advertises buffered + PTP
        let device_caps = DeviceCapabilities {
            airplay2: true,
            supports_buffered_audio: true,
            supports_ptp: true,
            supports_hires_audio: true,
            ..Default::default()
        };
        let plist = PlistValue::Dictionary(HashMap::new());
        let caps = ReceiverAudioCapabilities::from_info_plist(&plist, &device_caps);

        assert!(!caps.has_explicit_audio_formats);
        assert!(!caps.supports_24bit());

        let config = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .audio_codec(AudioCodec::Alac)
            .prefer_hires_audio(true)
            .bit_depth(24)
            .auto_negotiate_format(true)
            .build();

        let negotiated = caps.negotiate(&config);
        assert_eq!(negotiated.stream_mode, AudioStreamMode::Buffered);
        assert_eq!(negotiated.codec, AudioCodec::Alac);
        assert_eq!(negotiated.sample_rate, SampleRate::Hz48000);
        // Safely clamped from 24-bit to 16-bit!
        assert_eq!(negotiated.bit_depth, 16);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::ALAC_48000_16_2
        );
        assert_eq!(negotiated.buffered_format_ssrc(), 0x1400_0000);
    }

    #[test]
    fn test_modern_receiver_with_explicit_24bit_alac_negotiates_24bit() {
        let features = (1u64 << 38) | (1u64 << 40); // buffered (bit 38) + PTP (bit 40)
        let mask_24 = audio_format_flags::ALAC_44100_16_2
            | audio_format_flags::ALAC_44100_24_2
            | audio_format_flags::ALAC_48000_24_2;
        let plist = info_plist_with_formats(vec![(100, mask_24, 0), (101, mask_24, 0)], features);
        let caps =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());

        assert!(caps.has_explicit_audio_formats);
        assert!(caps.supports_24bit());
        assert!(caps.supports_buffered_audio);
        assert!(caps.supports_ptp);

        let config = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .audio_codec(AudioCodec::Alac)
            .prefer_hires_audio(true)
            .bit_depth(24)
            .auto_negotiate_format(true)
            .build();

        let negotiated = caps.negotiate(&config);
        assert_eq!(negotiated.stream_mode, AudioStreamMode::Buffered);
        assert_eq!(negotiated.codec, AudioCodec::Alac);
        assert_eq!(negotiated.sample_rate, SampleRate::Hz48000);
        assert_eq!(negotiated.bit_depth, 24);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::ALAC_48000_24_2
        );
        assert_eq!(negotiated.buffered_format_ssrc(), 0x1500_0000);
    }

    #[test]
    fn test_fallback_to_aac_when_receiver_only_advertises_aac() {
        let plist = info_plist_with_formats(vec![(100, audio_format_flags::AAC_LC_44100_2, 0)], 0);
        let caps =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());

        let config = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .audio_codec(AudioCodec::Alac)
            .auto_negotiate_format(true)
            .build();

        let negotiated = caps.negotiate(&config);
        assert_eq!(negotiated.stream_mode, AudioStreamMode::Realtime);
        assert_eq!(negotiated.codec, AudioCodec::Aac);
        assert_eq!(negotiated.sample_rate, SampleRate::Hz44100);
        assert_eq!(negotiated.bit_depth, 16);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::AAC_LC_44100_2
        );
    }

    #[test]
    fn test_auto_mode_falls_back_to_realtime_under_ntp() {
        let device_caps = DeviceCapabilities {
            supports_buffered_audio: true,
            supports_ptp: true,
            ..Default::default()
        };
        let caps = ReceiverAudioCapabilities::from_device_capabilities(&device_caps);
        let config = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .timing_protocol(TimingProtocol::Ntp)
            .build();

        assert_eq!(caps.resolve_stream_mode(&config), AudioStreamMode::Realtime);
    }

    #[test]
    fn test_force_24bit_when_auto_negotiate_disabled() {
        let device_caps = DeviceCapabilities::default();
        let caps = ReceiverAudioCapabilities::from_device_capabilities(&device_caps);
        let config = AirPlayConfig::builder()
            .audio_codec(AudioCodec::Alac)
            .bit_depth(24)
            .auto_negotiate_format(false)
            .build();

        let negotiated = caps.negotiate(&config);
        assert_eq!(negotiated.bit_depth, 24);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::ALAC_44100_24_2
        );
    }

    #[test]
    fn test_buffered_ntp_fallback_negotiates_against_realtime_formats() {
        // Receiver advertises ALAC for buffered (type=101) and AAC for realtime (type=100)
        let plist = info_plist_with_formats(
            vec![
                (100, audio_format_flags::AAC_LC_44100_2, 0),
                (101, audio_format_flags::ALAC_44100_16_2, 0),
            ],
            1u64 << 38,
        );
        let caps =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());
        let config = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Buffered)
            .timing_protocol(TimingProtocol::Ntp)
            .audio_codec(AudioCodec::Aac)
            .auto_negotiate_format(true)
            .build();

        // NTP disables PTP -> Buffered falls back to Realtime BEFORE format selection,
        // so AAC is selected from realtime_formats (instead of ALAC from buffered_formats).
        let negotiated = caps.negotiate_with_ptp(&config, false);
        assert_eq!(negotiated.stream_mode, AudioStreamMode::Realtime);
        assert_eq!(negotiated.codec, AudioCodec::Aac);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::AAC_LC_44100_2
        );
    }

    #[test]
    fn test_fallback_to_24bit_when_receiver_only_advertises_24bit() {
        let plist = info_plist_with_formats(vec![(100, audio_format_flags::ALAC_44100_24_2, 0)], 0);
        let caps =
            ReceiverAudioCapabilities::from_info_plist(&plist, &DeviceCapabilities::default());
        let config = AirPlayConfig::builder()
            .audio_codec(AudioCodec::Alac)
            .bit_depth(16)
            .auto_negotiate_format(true)
            .build();

        let negotiated = caps.negotiate_with_ptp(&config, false);
        assert_eq!(negotiated.codec, AudioCodec::Alac);
        assert_eq!(negotiated.bit_depth, 24);
        assert_eq!(
            negotiated.audio_format_mask,
            audio_format_flags::ALAC_44100_24_2
        );
    }
}
