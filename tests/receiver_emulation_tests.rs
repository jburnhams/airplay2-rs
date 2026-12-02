//! End-to-end loopback regression tests: our real `AirPlayClient` sender talking
//! directly to our in-process `AirPlay2Receiver` in both `AirPortExpressGen2`
//! (`AirPort10,115`) and `Universal` device emulation modes.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::audio::{AudioCodec, AudioFormat};
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config, DeviceProfile, ReceiverEvent};
use airplay2::streaming::AudioSource;
use airplay2::{
    AirPlayClient, AirPlayConfig, AirPlayDevice, AudioStreamMode, DeviceCapabilities,
    TimingProtocol,
};

struct ShortTone {
    samples_left: usize,
    phase: f32,
}

impl ShortTone {
    fn new(frames: usize) -> Self {
        Self {
            samples_left: frames,
            phase: 0.0,
        }
    }
}

impl AudioSource for ShortTone {
    fn format(&self) -> AudioFormat {
        AudioFormat::CD_QUALITY
    }

    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.samples_left == 0 {
            return Ok(0);
        }
        let mut written = 0;
        for chunk in buffer.chunks_exact_mut(4) {
            if self.samples_left == 0 {
                break;
            }
            #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
            let s = ((self.phase * std::f32::consts::TAU).sin() * 16000.0) as i16;
            chunk[0..2].copy_from_slice(&s.to_le_bytes());
            chunk[2..4].copy_from_slice(&s.to_le_bytes());
            self.phase = (self.phase + 440.0 / 44100.0).fract();
            self.samples_left -= 1;
            written += 4;
        }
        Ok(written)
    }
}

fn loopback_device(name: &str, port: u16, features: u64) -> AirPlayDevice {
    AirPlayDevice {
        id: "DC:9B:9C:EF:90:E9".to_string(),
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
