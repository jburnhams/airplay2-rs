//! End-to-end loopback regression tests: our real `AirPlayClient` sender talking
//! directly to our in-process `AirPlay2Receiver` in both `AirPortExpressGen2`
//! (`AirPort10,115`) and `Universal` device emulation modes.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::audio::{AudioCodec, AudioFormat, ChannelConfig, SampleFormat, SampleRate};
use airplay2::group::MultiRoomPlayer;
use airplay2::protocol::daap::TrackMetadata;
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config, DeviceProfile, ReceiverEvent};
use airplay2::streaming::AudioSource;
use airplay2::{
    AirPlayClient, AirPlayConfig, AirPlayDevice, AudioStreamMode, DeviceCapabilities,
    TimingProtocol,
};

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

    tokio::time::sleep(Duration::from_millis(50)).await;
    client.disconnect().await.expect("disconnect");

    let mut saw_metadata = false;
    let mut saw_artwork = false;
    let mut saw_volume = false;
    while let Ok(ev) = events.try_recv() {
        match ev {
            ReceiverEvent::MetadataUpdated { title, artist } => {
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
