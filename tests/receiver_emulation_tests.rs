//! End-to-end loopback regression tests: our real `AirPlayClient` sender talking
//! directly to our in-process `AirPlay2Receiver` in both `AirPortExpressGen2`
//! (`AirPort10,115`) and `Universal` device emulation modes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::audio::{AudioCodec, AudioFormat, ChannelConfig, SampleFormat, SampleRate};
use airplay2::group::MultiRoomPlayer;
use airplay2::net::secure::HapSecureSession;
use airplay2::protocol::daap::TrackMetadata;
use airplay2::protocol::pairing::PairingStepResult;
use airplay2::protocol::pairing::setup::PairSetup;
use airplay2::protocol::plist::{PlistValue, decode as plist_decode, encode as plist_encode};
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config, DeviceProfile, ReceiverEvent};
use airplay2::streaming::AudioSource;
use airplay2::{
    AirPlayClient, AirPlayConfig, AirPlayDevice, AudioStreamMode, DeviceCapabilities,
    TimingProtocol,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct ShortTone {
    samples_left: usize,
    phase: f32,
    sample_rate: SampleRate,
}

impl ShortTone {
    fn new(frames: usize) -> Self {
        Self::with_sample_rate(frames, SampleRate::Hz44100)
    }

    fn with_sample_rate(frames: usize, sample_rate: SampleRate) -> Self {
        Self {
            samples_left: frames,
            phase: 0.0,
            sample_rate,
        }
    }
}

impl AudioSource for ShortTone {
    fn format(&self) -> AudioFormat {
        AudioFormat::new(SampleFormat::I16, self.sample_rate, ChannelConfig::Stereo)
    }

    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.samples_left == 0 {
            return Ok(0);
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "Audio sample rate fits accurately in f32"
        )]
        let sr = self.sample_rate.as_u32() as f32;
        let mut written = 0;
        for chunk in buffer.chunks_exact_mut(4) {
            if self.samples_left == 0 {
                break;
            }
            #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
            let s = ((self.phase * std::f32::consts::TAU).sin() * 16000.0) as i16;
            chunk[0..2].copy_from_slice(&s.to_le_bytes());
            chunk[2..4].copy_from_slice(&s.to_le_bytes());
            self.phase = (self.phase + 440.0 / sr).fract();
            self.samples_left -= 1;
            written += 4;
        }
        Ok(written)
    }
}

fn loopback_device_with_id(id: &str, name: &str, port: u16, features: u64) -> AirPlayDevice {
    AirPlayDevice {
        id: id.to_string(),
        name: name.to_string(),
        model: Some("AirPort10,115".to_string()),
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        capabilities: DeviceCapabilities::from_features(features),
        raop_port: None,
        raop_capabilities: None,
        txt_records: std::collections::HashMap::new(),
        last_seen: None,
        ipv6_scope_id: None,
    }
}

fn loopback_device(name: &str, port: u16, features: u64) -> AirPlayDevice {
    loopback_device_with_id("DC:9B:9C:EF:90:E9", name, port, features)
}

#[tokio::test]
async fn test_sender_vs_emulated_airport_express_gen2_realtime_and_clamping() {
    let rx_cfg = Ap2Config::airport_express_gen2("bedroom-emu")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let features = DeviceProfile::AirPortExpressGen2.spec().features;

    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    let mut events = receiver.subscribe();
    receiver.start().await.expect("receiver start");
    let port = receiver.local_port();
    assert!(port > 0);

    // Ask for 24-bit PCM with auto-negotiation enabled; emulated AirPort10,115
    // omits audioFormats from GET /info, so sender must safely clamp to 16-bit!
    let client_cfg = AirPlayConfig::builder()
        .stream_mode(AudioStreamMode::Realtime)
        .timing_protocol(TimingProtocol::Ntp)
        .audio_codec(AudioCodec::Pcm)
        .bit_depth(24)
        .auto_negotiate_format(true)
        .latency_ms(100)
        .build();
    let mut client = AirPlayClient::new(client_cfg);
    let device = loopback_device("bedroom-emu", port, features);

    client.connect(&device).await.expect("client connect");

    let negotiated = client
        .negotiated_params()
        .await
        .expect("negotiated params must be populated");
    assert_eq!(negotiated.stream_mode, AudioStreamMode::Realtime);
    assert_eq!(negotiated.codec, AudioCodec::Pcm);
    assert_eq!(
        negotiated.bit_depth, 16,
        "AirPort10,115 must clamp 24-bit to 16-bit"
    );

    client.set_volume(0.5).await.expect("set_volume");
    let feedback = client
        .send_feedback()
        .await
        .expect("POST /feedback should succeed")
        .expect("POST /feedback should return stream telemetry plist");
    assert!(
        feedback
            .as_dict()
            .is_some_and(|d| d.contains_key("streams")),
        "expected streams telemetry in POST /feedback response"
    );
    client
        .stream_audio(ShortTone::new(4410))
        .await
        .expect("stream_audio");
    client.disconnect().await.expect("disconnect");

    // Verify receiver saw pairing, volume change, and decrypted non-zero PCM audio
    let mut saw_pairing = false;
    let mut saw_volume = false;
    let mut total_samples = 0usize;
    let mut peak: i16 = 0;

    while let Ok(ev) = events.try_recv() {
        match ev {
            ReceiverEvent::PairingComplete => saw_pairing = true,
            ReceiverEvent::VolumeChanged { .. } => saw_volume = true,
            ReceiverEvent::AudioData { samples, .. } => {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
            _ => {}
        }
    }

    receiver.stop().await.expect("receiver stop");

    assert!(saw_pairing, "receiver must complete SRP pairing");
    assert!(saw_volume, "receiver must receive volume SET_PARAMETER");
    assert!(
        total_samples >= 1000,
        "expected decrypted audio samples, got {total_samples}"
    );
    assert!(peak > 10_000, "expected sine wave peak > 10000, got {peak}");
}

#[tokio::test]
async fn test_sender_vs_universal_receiver_negotiates_buffered_24bit_pcm() {
    let rx_cfg = Ap2Config::new("universal-emu")
        .with_profile(DeviceProfile::Universal)
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let features = DeviceProfile::Universal.spec().features;

    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    let mut events = receiver.subscribe();
    receiver.start().await.expect("receiver start");
    let port = receiver.local_port();

    // Request Auto stream mode + 24-bit PCM; Universal receiver advertises
    // explicit 24-bit audioFormats + buffered + PTP -> must negotiate Buffered 24-bit!
    let client_cfg = AirPlayConfig::builder()
        .stream_mode(AudioStreamMode::Auto)
        .timing_protocol(TimingProtocol::Ptp)
        .audio_codec(AudioCodec::Pcm)
        .bit_depth(24)
        .auto_negotiate_format(true)
        .latency_ms(100)
        .build();
    let mut client = AirPlayClient::new(client_cfg);
    let device = loopback_device("universal-emu", port, features);

    client.connect(&device).await.expect("client connect");

    let negotiated = client
        .negotiated_params()
        .await
        .expect("negotiated params must be populated");
    assert_eq!(negotiated.stream_mode, AudioStreamMode::Buffered);
    assert_eq!(negotiated.codec, AudioCodec::Pcm);
    assert_eq!(
        negotiated.bit_depth, 24,
        "Universal receiver explicitly advertises 24-bit PCM"
    );

    // Stream 150ms of audio over buffered TCP (type=103)
    client
        .stream_audio(ShortTone::new(6615))
        .await
        .expect("buffered 24-bit stream_audio");
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.disconnect().await.expect("disconnect");

    let mut total_samples = 0usize;
    let mut peak: i16 = 0;
    while let Ok(ev) = events.try_recv() {
        if let ReceiverEvent::AudioData { samples, .. } = ev {
            total_samples += samples.len();
            for s in samples {
                peak = peak.max(s.saturating_abs());
            }
        }
    }

    receiver.stop().await.expect("receiver stop");

    assert!(
        total_samples >= 1000,
        "expected decrypted buffered 24-bit audio samples, got {total_samples}"
    );
    assert!(
        peak > 10_000,
        "expected buffered 24-bit sine peak > 10000, got {peak}"
    );
}

#[tokio::test]
async fn test_sender_vs_universal_receiver_decodes_alac_24bit_and_aac_lc() {
    let cases: &[(AudioCodec, u8, usize)] = &[
        #[cfg(feature = "decoders")]
        (AudioCodec::Alac, 24u8, 6615usize),
        #[cfg(not(feature = "decoders"))]
        (AudioCodec::Pcm, 24u8, 6615usize),
        (AudioCodec::Aac, 16u8, 12_288usize),
    ];
    for &(codec, bit_depth, frames) in cases {
        let rx_cfg = Ap2Config::new("universal-codecs")
            .with_profile(DeviceProfile::Universal)
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns();
        let features = DeviceProfile::Universal.spec().features;

        let mut receiver = AirPlay2Receiver::new(rx_cfg);
        let mut events = receiver.subscribe();
        receiver.start().await.expect("receiver start");
        let port = receiver.local_port();

        let client_cfg = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .timing_protocol(TimingProtocol::Ptp)
            .audio_codec(codec)
            .bit_depth(bit_depth)
            .auto_negotiate_format(true)
            .latency_ms(100)
            .build();
        let mut client = AirPlayClient::new(client_cfg);
        let device = loopback_device("universal-codecs", port, features);

        client.connect(&device).await.expect("client connect");
        let negotiated = client.negotiated_params().await.expect("negotiated params");
        assert_eq!(negotiated.codec, codec);
        assert_eq!(negotiated.bit_depth, bit_depth);

        client
            .stream_audio(ShortTone::new(frames))
            .await
            .expect("stream_audio");
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.disconnect().await.expect("disconnect");

        let mut total_samples = 0usize;
        let mut peak: i16 = 0;
        while let Ok(ev) = events.try_recv() {
            if let ReceiverEvent::AudioData { samples, .. } = ev {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
        }
        receiver.stop().await.expect("receiver stop");

        assert!(
            total_samples >= 2000,
            "{codec:?}/{bit_depth}-bit: expected decoded audio samples, got {total_samples}"
        );
        assert!(
            peak > 10_000,
            "{codec:?}/{bit_depth}-bit: expected decoded sine peak > 10000, got {peak}"
        );
    }
}

#[tokio::test]
async fn test_sender_vs_airport_express_gen2_buffered_ptp_and_volume_sync() {
    let rx_cfg = Ap2Config::airport_express_gen2("bedroom-buffered")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let features = DeviceProfile::AirPortExpressGen2.spec().features;

    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    let mut events = receiver.subscribe();
    receiver.start().await.expect("receiver start");
    let port = receiver.local_port();

    let client_cfg = AirPlayConfig::builder()
        .stream_mode(AudioStreamMode::Auto)
        .timing_protocol(TimingProtocol::Ptp)
        .audio_codec(AudioCodec::Pcm)
        .bit_depth(24)
        .auto_negotiate_format(true)
        .latency_ms(100)
        .build();
    let mut client = AirPlayClient::new(client_cfg);
    let device = loopback_device("bedroom-buffered", port, features);

    client.connect(&device).await.expect("client connect");

    // AirPortExpressGen2 initializes volume to -30 dB (~0.0 linear) and clamps to 16-bit buffered
    let negotiated = client.negotiated_params().await.expect("negotiated params");
    assert_eq!(negotiated.stream_mode, AudioStreamMode::Buffered);
    assert_eq!(negotiated.bit_depth, 16);

    client.set_volume(0.75).await.expect("set_volume");
    client
        .stream_audio(ShortTone::new(6615))
        .await
        .expect("stream_audio");
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.disconnect().await.expect("disconnect");

    let mut saw_disconnected = false;
    let mut saw_volume = false;
    let mut total_samples = 0usize;
    let mut peak: i16 = 0;
    while let Ok(ev) = events.try_recv() {
        match ev {
            ReceiverEvent::Disconnected => saw_disconnected = true,
            ReceiverEvent::VolumeChanged { .. } => saw_volume = true,
            ReceiverEvent::AudioData { samples, .. } => {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
            _ => {}
        }
    }
    receiver.stop().await.expect("receiver stop");

    assert!(saw_disconnected, "expected Disconnected event on TEARDOWN");
    assert!(saw_volume, "expected VolumeChanged event");
    assert!(
        total_samples >= 2000,
        "expected decrypted buffered 16-bit audio samples, got {total_samples}"
    );
    assert!(peak > 10_000, "expected sine wave peak > 10000, got {peak}");
}

#[tokio::test]
async fn test_sender_vs_universal_receiver_metadata_artwork_and_controls() {
    let rx_cfg = Ap2Config::new("universal-meta")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let features = DeviceProfile::Universal.spec().features;

    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    let mut events = receiver.subscribe();
    receiver.start().await.expect("receiver start");
    let port = receiver.local_port();

    let client_cfg = AirPlayConfig::builder()
        .stream_mode(AudioStreamMode::Auto)
        .timing_protocol(TimingProtocol::Ptp)
        .audio_codec(AudioCodec::Pcm)
        .latency_ms(100)
        .build();
    let client = AirPlayClient::new(client_cfg);
    let device = loopback_device("universal-meta", port, features);

    client.connect(&device).await.expect("client connect");

    let meta = TrackMetadata::builder()
        .title("Universal Test Track")
        .artist("AirPlay2-RS")
        .album("Integration Suite")
        .build();
    client.set_metadata(meta).await.expect("set_metadata");

    let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
    client
        .set_artwork(&jpeg_bytes, "image/jpeg")
        .await
        .expect("set_artwork");
    client.set_volume(0.6).await.expect("set_volume");
    client
        .set_progress(airplay2::protocol::daap::DmapProgress::new(
            0, 44_100, 88_200,
        ))
        .await
        .expect("set_progress");

    tokio::time::sleep(Duration::from_millis(50)).await;
    client.disconnect().await.expect("disconnect");

    let mut saw_metadata = false;
    let mut saw_artwork = false;
    let mut saw_volume = false;
    let mut progress = None;
    while let Ok(ev) = events.try_recv() {
        match ev {
            ReceiverEvent::MetadataUpdated {
                title,
                artist,
                album,
                ..
            } => {
                assert_eq!(album.as_deref(), Some("Integration Suite"));
                if title.as_deref() == Some("Universal Test Track")
                    && artist.as_deref() == Some("AirPlay2-RS")
                {
                    saw_metadata = true;
                }
            }
            ReceiverEvent::ArtworkUpdated { data, mime_type } => {
                if data == jpeg_bytes && mime_type == "image/jpeg" {
                    saw_artwork = true;
                }
            }
            ReceiverEvent::VolumeChanged { .. } => saw_volume = true,
            ReceiverEvent::ProgressUpdated {
                position_secs,
                duration_secs,
            } => progress = Some((position_secs, duration_secs)),
            _ => {}
        }
    }
    receiver.stop().await.expect("receiver stop");

    assert!(
        saw_metadata,
        "expected MetadataUpdated event with DMAP title/artist"
    );
    assert!(
        saw_artwork,
        "expected ArtworkUpdated event with JPEG payload"
    );
    assert!(saw_volume, "expected VolumeChanged event");
    let (position, duration) = progress.expect("expected ProgressUpdated event");
    assert!((position - 1.0).abs() < 0.01, "position {position}");
    assert!((duration - 2.0).abs() < 0.01, "duration {duration}");
}

#[tokio::test]
async fn test_sender_vs_universal_receiver_aac_eld_and_hires_48khz() {
    // 1. AAC-ELD end-to-end (ANNOUNCE SDP config=<hex> + fdk-aac decode)
    {
        let rx_cfg = Ap2Config::new("universal-eld")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns();
        let features = DeviceProfile::Universal.spec().features;
        let mut receiver = AirPlay2Receiver::new(rx_cfg);
        let mut events = receiver.subscribe();
        receiver.start().await.expect("receiver start");
        let port = receiver.local_port();

        let client_cfg = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .timing_protocol(TimingProtocol::Ptp)
            .audio_codec(AudioCodec::AacEld)
            .auto_negotiate_format(true)
            .latency_ms(100)
            .build();
        let mut client = AirPlayClient::new(client_cfg);
        let device = loopback_device("universal-eld", port, features);

        client.connect(&device).await.expect("client connect");
        let negotiated = client.negotiated_params().await.expect("negotiated params");
        assert_eq!(negotiated.codec, AudioCodec::AacEld);

        client
            .stream_audio(ShortTone::new(8192))
            .await
            .expect("stream_audio");
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.disconnect().await.expect("disconnect");

        let mut total_samples = 0usize;
        let mut peak: i16 = 0;
        while let Ok(ev) = events.try_recv() {
            if let ReceiverEvent::AudioData { samples, .. } = ev {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
        }
        receiver.stop().await.expect("receiver stop");

        assert!(
            total_samples >= 2000,
            "AAC-ELD: expected decoded audio samples, got {total_samples}"
        );
        assert!(
            peak > 5_000,
            "AAC-ELD: expected sine peak > 5000, got {peak}"
        );
    }

    // 2. Hi-res 48 kHz 24-bit PCM end-to-end
    {
        let rx_cfg = Ap2Config::new("universal-48k")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns();
        let features = DeviceProfile::Universal.spec().features;
        let mut receiver = AirPlay2Receiver::new(rx_cfg);
        let mut events = receiver.subscribe();
        receiver.start().await.expect("receiver start");
        let port = receiver.local_port();

        let client_cfg = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Auto)
            .timing_protocol(TimingProtocol::Ptp)
            .audio_codec(AudioCodec::Pcm)
            .prefer_hires_audio(true)
            .bit_depth(24)
            .auto_negotiate_format(true)
            .latency_ms(100)
            .build();
        let mut client = AirPlayClient::new(client_cfg);
        let device = loopback_device("universal-48k", port, features);

        client.connect(&device).await.expect("client connect");
        let negotiated = client.negotiated_params().await.expect("negotiated params");
        assert_eq!(negotiated.sample_rate, SampleRate::Hz48000);
        assert_eq!(negotiated.bit_depth, 24);

        client
            .stream_audio(ShortTone::with_sample_rate(7200, SampleRate::Hz48000))
            .await
            .expect("stream_audio");
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.disconnect().await.expect("disconnect");

        let mut total_samples = 0usize;
        let mut peak: i16 = 0;
        while let Ok(ev) = events.try_recv() {
            if let ReceiverEvent::AudioData { samples, .. } = ev {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
        }
        receiver.stop().await.expect("receiver stop");

        assert!(
            total_samples >= 2000,
            "48kHz/24-bit: expected decoded audio samples, got {total_samples}"
        );
        assert!(
            peak > 10_000,
            "48kHz/24-bit: expected sine peak > 10000, got {peak}"
        );
    }
}

#[tokio::test]
async fn test_multiroom_player_streams_to_two_emulated_receivers() {
    let mut rx1 = AirPlay2Receiver::new(
        Ap2Config::airport_express_gen2("bedroom-mr")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns(),
    );
    let mut rx2 = AirPlay2Receiver::new(
        Ap2Config::new("studio-mr")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns(),
    );
    let mut ev1 = rx1.subscribe();
    let mut ev2 = rx2.subscribe();
    rx1.start().await.expect("rx1 start");
    rx2.start().await.expect("rx2 start");

    let dev1 = loopback_device_with_id(
        "AA:BB:CC:DD:EE:01",
        "bedroom-mr",
        rx1.local_port(),
        DeviceProfile::AirPortExpressGen2.spec().features,
    );
    let dev2 = loopback_device_with_id(
        "AA:BB:CC:DD:EE:02",
        "studio-mr",
        rx2.local_port(),
        DeviceProfile::Universal.spec().features,
    );

    let cfg = AirPlayConfig::builder()
        .timing_protocol(TimingProtocol::Ntp)
        .audio_codec(AudioCodec::Pcm)
        .latency_ms(100)
        .build();
    let mut player = MultiRoomPlayer::new(cfg);
    player
        .connect_all(&[dev1, dev2])
        .await
        .expect("multiroom connect_all");
    assert_eq!(player.member_count(), 2);

    player
        .set_group_volume(0.5)
        .await
        .expect("set_group_volume");
    player
        .stream_audio(ShortTone::new(4410))
        .await
        .expect("multiroom stream_audio");
    tokio::time::sleep(Duration::from_millis(50)).await;
    player.disconnect_all().await.expect("disconnect_all");

    for (name, rx_ev) in [("bedroom-mr", &mut ev1), ("studio-mr", &mut ev2)] {
        let mut total_samples = 0usize;
        let mut peak: i16 = 0;
        while let Ok(ev) = rx_ev.try_recv() {
            if let ReceiverEvent::AudioData { samples, .. } = ev {
                total_samples += samples.len();
                for s in samples {
                    peak = peak.max(s.saturating_abs());
                }
            }
        }
        assert!(
            total_samples >= 1000,
            "{name}: expected decrypted multiroom audio samples, got {total_samples}"
        );
        assert!(
            peak > 10_000,
            "{name}: expected multiroom sine peak > 10000, got {peak}"
        );
    }

    rx1.stop().await.expect("rx1 stop");
    rx2.stop().await.expect("rx2 stop");
}

#[tokio::test]
async fn test_sender_reconnect_after_disconnect_to_emulated_receiver() {
    let mut receiver = AirPlay2Receiver::new(
        Ap2Config::airport_express_gen2("bedroom-reconnect")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns(),
    );
    let mut events = receiver.subscribe();
    receiver.start().await.expect("receiver start");
    let port = receiver.local_port();
    let features = DeviceProfile::AirPortExpressGen2.spec().features;
    let device = loopback_device("bedroom-reconnect", port, features);

    for session_idx in 0..2usize {
        let cfg = AirPlayConfig::builder()
            .stream_mode(AudioStreamMode::Realtime)
            .timing_protocol(TimingProtocol::Ntp)
            .audio_codec(AudioCodec::Pcm)
            .latency_ms(100)
            .build();
        let mut client = AirPlayClient::new(cfg);
        client.connect(&device).await.expect("connect");
        client
            .stream_audio(ShortTone::new(4410))
            .await
            .expect("stream_audio");
        client.disconnect().await.expect("disconnect");

        let mut samples_seen = 0usize;
        let mut saw_disconnect = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                ReceiverEvent::AudioData { samples, .. } => samples_seen += samples.len(),
                ReceiverEvent::Disconnected => saw_disconnect = true,
                _ => {}
            }
        }
        assert!(
            samples_seen >= 1000,
            "session {session_idx}: expected audio samples, got {samples_seen}"
        );
        assert!(
            saw_disconnect,
            "session {session_idx}: expected Disconnected event"
        );
    }

    receiver.stop().await.expect("receiver stop");
}

struct WireResp {
    status_line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn parse_wire_resp(buf: &[u8]) -> Option<(WireResp, usize)> {
    let hdr_end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let total = hdr_end + 4 + content_len;
    if buf.len() < total {
        return None;
    }
    Some((
        WireResp {
            status_line,
            headers,
            body: buf[hdr_end + 4..total].to_vec(),
        },
        total,
    ))
}

async fn send_plain_wire(addr: &str, raw: &[u8]) -> WireResp {
    let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
    stream.write_all(raw).await.expect("write");
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp).await.expect("read");
        assert!(n > 0, "unexpected EOF reading plain response");
        buf.extend_from_slice(&tmp[..n]);
        if let Some((resp, _)) = parse_wire_resp(&buf) {
            return resp;
        }
    }
}

struct HapTestClient {
    stream: TcpStream,
    hap: HapSecureSession,
    raw_buf: Vec<u8>,
    plain_buf: Vec<u8>,
}

impl HapTestClient {
    async fn pair(addr: &str) -> Self {
        let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
        let mut pairing = PairSetup::new();
        pairing.set_transient(true);
        pairing.set_pin("3939");

        let m1 = pairing.start().expect("m1");
        let req1 = format!(
            "POST /pair-setup HTTP/1.1\r\nHost: {addr}\r\nX-Apple-HKP: 4\r\nContent-Type: \
             application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            m1.len()
        );
        stream.write_all(req1.as_bytes()).await.expect("write m1");
        stream.write_all(&m1).await.expect("write m1 body");
        let m2 = Self::read_plain(&mut stream).await;
        assert_eq!(m2.status_line, "HTTP/1.1 200 OK");

        let PairingStepResult::SendData(m3) = pairing.process_m2(&m2.body).expect("m2") else {
            panic!("expected m3");
        };
        let req3 = format!(
            "POST /pair-setup HTTP/1.1\r\nHost: {addr}\r\nX-Apple-HKP: 4\r\nContent-Type: \
             application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            m3.len()
        );
        stream.write_all(req3.as_bytes()).await.expect("write m3");
        stream.write_all(&m3).await.expect("write m3 body");
        let m4 = Self::read_plain(&mut stream).await;
        assert_eq!(m4.status_line, "HTTP/1.1 200 OK");

        let PairingStepResult::Complete(keys) = pairing.process_m4(&m4.body).expect("m4") else {
            panic!("expected Complete");
        };
        Self {
            stream,
            hap: HapSecureSession::new(&keys.encrypt_key, &keys.decrypt_key),
            raw_buf: Vec::new(),
            plain_buf: Vec::new(),
        }
    }

    async fn read_plain(stream: &mut TcpStream) -> WireResp {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await.expect("read");
            assert!(n > 0, "EOF reading plain response");
            buf.extend_from_slice(&tmp[..n]);
            if let Some((resp, _)) = parse_wire_resp(&buf) {
                return resp;
            }
        }
    }

    async fn send(
        &mut self,
        method: &str,
        uri: &str,
        cseq: u32,
        ct: Option<&str>,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> WireResp {
        let mut req = format!("{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n");
        for (k, v) in extra {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        if let Some(c) = ct {
            req.push_str(&format!("Content-Type: {c}\r\n"));
        }
        req.push_str("\r\n");
        let mut plain = req.into_bytes();
        plain.extend_from_slice(body);
        let enc = self.hap.encrypt(&plain).expect("hap encrypt");
        self.stream.write_all(&enc).await.expect("write enc");

        let mut tmp = [0u8; 4096];
        loop {
            if let Some((resp, consumed)) = parse_wire_resp(&self.plain_buf) {
                self.plain_buf.drain(..consumed);
                return resp;
            }
            let n = self.stream.read(&mut tmp).await.expect("read enc");
            assert!(n > 0, "EOF reading encrypted response");
            self.raw_buf.extend_from_slice(&tmp[..n]);
            loop {
                if self.raw_buf.len() < 2 {
                    break;
                }
                let blen = u16::from_le_bytes([self.raw_buf[0], self.raw_buf[1]]) as usize;
                let total = 2 + blen + 16;
                if self.raw_buf.len() < total {
                    break;
                }
                let (dec, _) = self.hap.decrypt_block(&self.raw_buf[..total]).expect("dec");
                self.plain_buf.extend_from_slice(&dec);
                self.raw_buf.drain(..total);
            }
        }
    }
}

/// Offline CI regression lock for all 66 hardware-verified `AirPort10,115` (`AirTunes/366.0`)
/// wire behaviors: unauthenticated gating, negative/malformed inputs, header parity,
/// `451`/`455`/`456`/`501`/`400` status codes, `-144 dB` mute sentinel, empty/unknown stream
/// `SETUP Step 2`, `POST /command`, and stream-only vs full `TEARDOWN`.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "Comprehensive hardware wire-parity regression lock across all session states"
)]
async fn test_airport_express_gen2_wire_parity_regression() {
    let mut receiver = AirPlay2Receiver::new(
        Ap2Config::airport_express_gen2("bedroom")
            .with_bind_addr("127.0.0.1")
            .with_port(0)
            .without_mdns(),
    );
    receiver.start().await.expect("receiver start");
    let addr = format!("127.0.0.1:{}", receiver.local_port());

    // 1. Unauthenticated wire parity (14 probes verified against physical AirPort10,115)
    let opt = send_plain_wire(&addr, b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n").await;
    assert_eq!(opt.status_line, "RTSP/1.0 200 OK");
    assert_eq!(
        opt.headers.get("server").map(String::as_str),
        Some("AirTunes/366.0")
    );
    assert_eq!(
        opt.headers.get("public").map(String::as_str),
        Some(
            "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, OPTIONS, POST, GET, \
             PUT"
        )
    );

    let info = send_plain_wire(&addr, b"GET /info RTSP/1.0\r\nCSeq: 2\r\n\r\n").await;
    assert_eq!(info.status_line, "RTSP/1.0 200 OK");
    assert_eq!(
        info.headers.get("content-type").map(String::as_str),
        Some("application/x-apple-binary-plist")
    );
    let info_plist = plist_decode(&info.body).expect("info plist");
    let info_keys: BTreeSet<&str> = info_plist
        .as_dict()
        .expect("dict")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(info_keys.len(), 16);
    assert!(!info_keys.contains("audioFormats"));
    assert!(!info_keys.contains("pk"));

    for (raw, expected_status) in [
        (b"GET /unknown RTSP/1.0\r\nCSeq: 3\r\n\r\n".as_slice(), "RTSP/1.0 404 Not Found"),
        (b"POST /feedback RTSP/1.0\r\nCSeq: 4\r\n\r\n", "RTSP/1.0 200 OK"),
        (b"SETUP rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 5\r\n\r\n", "RTSP/1.0 455 Method Not Valid In This State"),
        (b"RECORD rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 6\r\n\r\n", "RTSP/1.0 455 Method Not Valid In This State"),
        (b"FLUSH rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 7\r\n\r\n", "RTSP/1.0 455 Method Not Valid In This State"),
        (b"SETRATEANCHORTIME rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 8\r\n\r\n", "RTSP/1.0 400 Bad Request"),
        (b"PAUSE rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 9\r\n\r\n", "RTSP/1.0 501 Not Implemented"),
        (b"TEARDOWN rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 10\r\n\r\n", "RTSP/1.0 200 OK"),
        (b"GET_PARAMETER rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 11\r\nContent-Type: text/parameters\r\nContent-Length: 8\r\n\r\nvolume\r\n", "RTSP/1.0 455 Method Not Valid In This State"),
        (b"SET_PARAMETER rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 12\r\nContent-Type: text/parameters\r\nContent-Length: 20\r\n\r\nvolume: -15.000000\r\n", "RTSP/1.0 455 Method Not Valid In This State"),
        (b"POST /pair-setup HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n", "HTTP/1.1 400 Bad Request"),
        (b"POST /pair-verify HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n", "HTTP/1.1 400 Bad Request"),
    ] {
        let r = send_plain_wire(&addr, raw).await;
        assert_eq!(r.status_line, expected_status);
    }

    // 2. Authenticated HAP-encrypted state machine + negative paths
    let mut cli = HapTestClient::pair(&addr).await;

    // Pre-SETUP gating
    assert_eq!(
        cli.send("PAUSE", "/s", 1, None, &[], &[]).await.status_line,
        "RTSP/1.0 501 Not Implemented"
    );
    assert_eq!(
        cli.send(
            "FLUSH",
            "/s",
            2,
            None,
            &[("RTP-Info", "seq=1;rtptime=0")],
            &[]
        )
        .await
        .status_line,
        "RTSP/1.0 455 Method Not Valid In This State"
    );
    assert_eq!(
        cli.send(
            "GET_PARAMETER",
            "/s",
            3,
            Some("text/parameters"),
            &[],
            b"volume\r\n"
        )
        .await
        .status_line,
        "RTSP/1.0 455 Method Not Valid In This State"
    );
    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            4,
            Some("text/parameters"),
            &[],
            b"volume: -15.0\r\n"
        )
        .await
        .status_line,
        "RTSP/1.0 455 Method Not Valid In This State"
    );

    let mut srat_ok = HashMap::new();
    srat_ok.insert("rate".to_string(), PlistValue::Real(0.0));
    let srat_ok_body = plist_encode(&PlistValue::Dictionary(srat_ok)).unwrap();
    assert_eq!(
        cli.send(
            "SETRATEANCHORTIME",
            "/s",
            5,
            Some("application/x-apple-binary-plist"),
            &[],
            &srat_ok_body
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );

    // Corrupt SETUP Step 1 -> 400; valid PTP SETUP Step 1 -> 200
    assert_eq!(
        cli.send(
            "SETUP",
            "/s",
            6,
            Some("application/x-apple-binary-plist"),
            &[],
            b"not-a-bplist"
        )
        .await
        .status_line,
        "RTSP/1.0 400 Bad Request"
    );
    let mut setup1 = HashMap::new();
    setup1.insert(
        "timingProtocol".to_string(),
        PlistValue::String("PTP".into()),
    );
    let setup1_body = plist_encode(&PlistValue::Dictionary(setup1)).unwrap();
    let r_s1 = cli
        .send(
            "SETUP",
            "/s",
            7,
            Some("application/x-apple-binary-plist"),
            &[],
            &setup1_body,
        )
        .await;
    assert_eq!(r_s1.status_line, "RTSP/1.0 200 OK");
    assert_eq!(r_s1.headers.get("cseq").map(String::as_str), Some("7"));

    // Parameters: initial volume 0.0, unknown key -> 451, mute sentinel -144 preserves stored
    // volume
    let r_v0 = cli
        .send(
            "GET_PARAMETER",
            "/s",
            8,
            Some("text/parameters"),
            &[],
            b"volume\r\n",
        )
        .await;
    assert_eq!(r_v0.status_line, "RTSP/1.0 200 OK");
    assert_eq!(r_v0.body, b"volume: 0.000000\r\n");

    let r_unk_get = cli
        .send(
            "GET_PARAMETER",
            "/s",
            9,
            Some("text/parameters"),
            &[],
            b"unknown_key\r\n",
        )
        .await;
    assert_eq!(
        r_unk_get.status_line,
        "RTSP/1.0 451 Parameter Not Understood"
    );
    assert!(!r_unk_get.headers.contains_key("content-type"));

    let r_unk_set = cli
        .send(
            "SET_PARAMETER",
            "/s",
            10,
            Some("text/parameters"),
            &[],
            b"unknown_key: 1\r\n",
        )
        .await;
    assert_eq!(
        r_unk_set.status_line,
        "RTSP/1.0 451 Parameter Not Understood"
    );

    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            11,
            Some("text/parameters"),
            &[],
            b"volume: 10.000000\r\n"
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );
    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            12,
            Some("text/parameters"),
            &[],
            b"volume: -144.000000\r\n"
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );
    let r_vmute = cli
        .send(
            "GET_PARAMETER",
            "/s",
            13,
            Some("text/parameters"),
            &[],
            b"volume\r\n",
        )
        .await;
    assert_eq!(r_vmute.body, b"volume: 10.000000\r\n");

    // Headless AirPort10,115 rejects DMAP & artwork with 456, accepts progress with 200
    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            14,
            Some("text/parameters"),
            &[],
            b"progress: 0/44100/88200\r\n"
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );
    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            15,
            Some("application/x-dmap-tagged"),
            &[("RTP-Info", "rtptime=0")],
            b"mlit\0\0\0\0"
        )
        .await
        .status_line,
        "RTSP/1.0 456 Header Field Not Valid"
    );
    assert_eq!(
        cli.send(
            "SET_PARAMETER",
            "/s",
            16,
            Some("image/jpeg"),
            &[("RTP-Info", "rtptime=0")],
            &[0xFF, 0xD8, 0xFF, 0xD9]
        )
        .await
        .status_line,
        "RTSP/1.0 456 Header Field Not Valid"
    );
    assert_eq!(
        cli.send("SET_PARAMETER", "/s", 17, Some("image/none"), &[], &[])
            .await
            .status_line,
        "RTSP/1.0 456 Header Field Not Valid"
    );

    // Empty / unsupported SETUP Step 2 -> 200 OK with empty bplist00 dict
    let mut empty_streams = HashMap::new();
    empty_streams.insert("streams".to_string(), PlistValue::Array(vec![]));
    let r_es = cli
        .send(
            "SETUP",
            "/s",
            18,
            Some("application/x-apple-binary-plist"),
            &[],
            &plist_encode(&PlistValue::Dictionary(empty_streams)).unwrap(),
        )
        .await;
    assert_eq!(r_es.status_line, "RTSP/1.0 200 OK");
    assert_eq!(
        plist_decode(&r_es.body).unwrap(),
        PlistValue::Dictionary(HashMap::new())
    );

    let mut bad_s = HashMap::new();
    bad_s.insert("type".to_string(), PlistValue::Integer(999));
    let mut bad_d = HashMap::new();
    bad_d.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(bad_s)]),
    );
    let r_bs = cli
        .send(
            "SETUP",
            "/s",
            19,
            Some("application/x-apple-binary-plist"),
            &[],
            &plist_encode(&PlistValue::Dictionary(bad_d)).unwrap(),
        )
        .await;
    assert_eq!(r_bs.status_line, "RTSP/1.0 200 OK");
    assert_eq!(
        plist_decode(&r_bs.body).unwrap(),
        PlistValue::Dictionary(HashMap::new())
    );

    // FLUSH pre-RECORD -> 455; post-RECORD with RTP-Info -> 200; without RTP-Info -> 400
    assert_eq!(
        cli.send(
            "FLUSH",
            "/s",
            20,
            None,
            &[("RTP-Info", "seq=1;rtptime=0")],
            &[]
        )
        .await
        .status_line,
        "RTSP/1.0 455 Method Not Valid In This State"
    );
    assert_eq!(
        cli.send("RECORD", "/s", 21, None, &[], &[])
            .await
            .status_line,
        "RTSP/1.0 200 OK"
    );
    assert_eq!(
        cli.send(
            "FLUSH",
            "/s",
            22,
            None,
            &[("RTP-Info", "seq=1;rtptime=0")],
            &[]
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );
    assert_eq!(
        cli.send("FLUSH", "/s", 23, None, &[], &[])
            .await
            .status_line,
        "RTSP/1.0 400 Bad Request"
    );

    // Active type=103 stream + feedback + corrupt SETRATEANCHORTIME / FLUSHBUFFERED + POST /command
    let mut s103 = HashMap::new();
    s103.insert("type".to_string(), PlistValue::Integer(103));
    s103.insert("ct".to_string(), PlistValue::Integer(2));
    s103.insert("spf".to_string(), PlistValue::Integer(352));
    s103.insert("sr".to_string(), PlistValue::Integer(44100));
    s103.insert("shk".to_string(), PlistValue::Data(vec![0x42u8; 32]));
    let mut d103 = HashMap::new();
    d103.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(s103)]),
    );
    let r_s2 = cli
        .send(
            "SETUP",
            "/s",
            24,
            Some("application/x-apple-binary-plist"),
            &[],
            &plist_encode(&PlistValue::Dictionary(d103)).unwrap(),
        )
        .await;
    assert_eq!(r_s2.status_line, "RTSP/1.0 200 OK");
    let fb = cli.send("POST", "/feedback", 25, None, &[], &[]).await;
    assert_eq!(fb.status_line, "RTSP/1.0 200 OK");
    assert!(
        plist_decode(&fb.body)
            .unwrap()
            .as_dict()
            .unwrap()
            .contains_key("streams")
    );

    assert_eq!(
        cli.send(
            "SETRATEANCHORTIME",
            "/s",
            26,
            Some("application/x-apple-binary-plist"),
            &[],
            b"corrupt"
        )
        .await
        .status_line,
        "RTSP/1.0 400 Bad Request"
    );
    let empty_dict = plist_encode(&PlistValue::Dictionary(HashMap::new())).unwrap();
    assert_eq!(
        cli.send(
            "FLUSHBUFFERED",
            "/s",
            27,
            Some("application/x-apple-binary-plist"),
            &[],
            &empty_dict
        )
        .await
        .status_line,
        "RTSP/1.0 400 Bad Request"
    );

    let cmd = cli
        .send(
            "POST",
            "/command",
            28,
            Some("application/x-apple-binary-plist"),
            &[],
            &empty_dict,
        )
        .await;
    assert_eq!(cmd.status_line, "RTSP/1.0 200 OK");
    assert_eq!(
        plist_decode(&cmd.body).unwrap(),
        PlistValue::Dictionary(HashMap::new())
    );

    // Stream-only TEARDOWN clears active stream & recording state while keeping session alive
    let mut td_s = HashMap::new();
    td_s.insert("type".to_string(), PlistValue::Integer(103));
    let mut td_d = HashMap::new();
    td_d.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(td_s)]),
    );
    assert_eq!(
        cli.send(
            "TEARDOWN",
            "/s",
            29,
            Some("application/x-apple-binary-plist"),
            &[],
            &plist_encode(&PlistValue::Dictionary(td_d)).unwrap()
        )
        .await
        .status_line,
        "RTSP/1.0 200 OK"
    );
    let fb_after = cli.send("POST", "/feedback", 30, None, &[], &[]).await;
    assert_eq!(fb_after.status_line, "RTSP/1.0 200 OK");
    assert!(
        fb_after.body.is_empty(),
        "stream-only TEARDOWN must clear active stream telemetry"
    );
    assert_eq!(
        cli.send(
            "FLUSH",
            "/s",
            31,
            None,
            &[("RTP-Info", "seq=1;rtptime=0")],
            &[]
        )
        .await
        .status_line,
        "RTSP/1.0 455 Method Not Valid In This State"
    );

    // Full TEARDOWN
    assert_eq!(
        cli.send("TEARDOWN", "/s", 32, None, &[], &[])
            .await
            .status_line,
        "RTSP/1.0 200 OK"
    );
    receiver.stop().await.expect("receiver stop");
}
