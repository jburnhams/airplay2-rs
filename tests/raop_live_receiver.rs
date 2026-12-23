use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::receiver::config::RaopReceiverProfile;
use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};
use airplay2::{
    AirPlayDevice, ClientConfig, DeviceCapabilities, PreferredProtocol, RaopClientConfig,
    UnifiedAirPlayClient,
};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

fn tone_packet(frame: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(352 * 4);
    for i in 0..352 {
        let t = (frame * 352 + i) as f64 / 44_100.0;
        let left = ((t * 440.0 * std::f64::consts::TAU).sin() * 3_000.0) as i16;
        let right = ((t * 880.0 * std::f64::consts::TAU).sin() * 3_000.0) as i16;
        pcm.extend_from_slice(&left.to_le_bytes());
        pcm.extend_from_slice(&right.to_le_bytes());
    }
    pcm
}

fn tone_power(samples: &[i16], channel: usize, frequency: f64) -> f64 {
    let coeff = 2.0 * (frequency * std::f64::consts::TAU / 44_100.0).cos();
    let (mut s1, mut s2) = (0.0, 0.0);
    let mut count = 0;
    for frame in samples.chunks_exact(2).skip(1_000) {
        let s0 = f64::from(frame[channel]) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0) / (count as f64 * count as f64)
}

async fn bilateral_tone(
    encrypted: bool,
    pause_and_resume: bool,
    profile: RaopReceiverProfile,
) -> TestResult<(Vec<i16>, u32, u8)> {
    let private_key = RaopRsaPrivateKey::generate()?;
    let public_key = private_key.public_key();
    let config = ReceiverConfig {
        port: 0,
        rsa_private_key: encrypted.then_some(private_key),
        raop_profile: profile,
        ..Default::default()
    };
    let mut receiver = AirPlayReceiver::new(config);
    let mut events = receiver.subscribe();
    let decoded = Arc::new(Mutex::new((Vec::<i16>::new(), 0u32, 0u8)));
    let decoded_writer = decoded.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (port_tx, port_rx) = tokio::sync::oneshot::channel::<u16>();
    let mut port_tx = Some(port_tx);
    let collector = tokio::spawn(async move {
        loop {
            tokio::select! {
                    _ = &mut stop_rx => break,
                    event = events.recv() => {
                        match event {
                            Ok(ReceiverEvent::AudioData { sample_rate, channels, samples, .. }) => {
                                let mut output = decoded_writer.lock().expect("decoded samples");
                                output.0.extend(samples);
                                output.1 = sample_rate;
                                output.2 = channels;
                            }
                            Ok(ReceiverEvent::Started { port, .. }) => {
                                if let Some(sender) = port_tx.take() {
                                    let _ = sender.send(port);
                                }
                            }
                            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }
        }
    });

    receiver.start().await?;
    let port = tokio::time::timeout(Duration::from_secs(5), port_rx).await??;
    let device = AirPlayDevice {
        id: "local-raop-surrogate".to_string(),
        name: "Local RAOP surrogate".to_string(),
        model: Some("Owned receiver".to_string()),
        addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port,
        capabilities: DeviceCapabilities::default(),
        raop_port: Some(port),
        raop_capabilities: None,
        txt_records: HashMap::new(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let mut client = UnifiedAirPlayClient::with_config(ClientConfig {
        preferred_protocol: PreferredProtocol::ForceRaop,
        raop: RaopClientConfig {
            unencrypted_pcm: !encrypted,
            rsa_public_key: encrypted.then_some(public_key),
            password: None,
            ..Default::default()
        },
        ..Default::default()
    });
    client.connect(device).await?;
    for frame in 0..125 {
        if pause_and_resume && frame == 25 {
            client.pause().await?;
            // Allow packets already in the socket/jitter buffer and the collector task to
            // drain before snapshotting the paused epoch. Frames sent below carry new RTP
            // sequence numbers, so resumed audio repeats tone content, not sequences.
            tokio::time::sleep(Duration::from_millis(250)).await;
            let before_pause = decoded.lock().expect("decoded samples").0.len();
            assert!(before_pause > 0);
            for paused_frame in frame..75 {
                client.stream_audio(&tone_packet(paused_frame)).await?;
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
            assert_eq!(
                decoded.lock().expect("decoded samples").0.len(),
                before_pause,
                "receiver decoded audio while paused"
            );
            client.play().await?;
        }
        client.stream_audio(&tone_packet(frame)).await?;
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    client.disconnect().await?;
    receiver.stop().await?;
    let _ = stop_tx.send(());
    collector.await?;
    let output = decoded.lock().expect("decoded samples").clone();
    Ok(output)
}

#[tokio::test]
async fn own_sender_and_receiver_preserve_stereo_pcm() -> TestResult<()> {
    let (samples, sample_rate, channels) =
        bilateral_tone(false, false, RaopReceiverProfile::Generic).await?;
    assert_eq!((sample_rate, channels), (44_100, 2));
    assert!(tone_power(&samples, 0, 440.0) > 1_000_000.0);
    assert!(tone_power(&samples, 1, 880.0) > 1_000_000.0);
    assert!(tone_power(&samples, 0, 880.0) < 100.0);
    Ok(())
}

#[tokio::test]
async fn own_sender_and_receiver_pause_and_resume_stereo() -> TestResult<()> {
    let (samples, sample_rate, channels) =
        bilateral_tone(false, true, RaopReceiverProfile::Generic).await?;
    assert_eq!((sample_rate, channels), (44_100, 2));
    assert!(tone_power(&samples, 0, 440.0) > 1_000_000.0);
    assert!(tone_power(&samples, 1, 880.0) > 1_000_000.0);
    Ok(())
}

#[cfg(feature = "decoders")]
#[tokio::test]
async fn own_sender_and_receiver_preserve_stereo_rsa_alac() -> TestResult<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("airplay2=debug")
        .with_test_writer()
        .try_init();
    for profile in [
        RaopReceiverProfile::Generic,
        RaopReceiverProfile::AirPortExpressGen1Draft,
    ] {
        let (samples, sample_rate, channels) = bilateral_tone(true, false, profile).await?;
        assert_eq!((sample_rate, channels), (44_100, 2));
        assert!(tone_power(&samples, 0, 440.0) > 1_000_000.0);
        assert!(tone_power(&samples, 1, 880.0) > 1_000_000.0);
        assert!(tone_power(&samples, 0, 880.0) < 100.0);
    }
    Ok(())
}
