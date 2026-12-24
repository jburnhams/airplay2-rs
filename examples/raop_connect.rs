//! Explicit-target RAOP qualification probe. Never falls back to a development address.
//! It uses unencrypted PCM and can tolerate a missing RECORD reply for this diagnostic.
//!
//! Usage: `cargo run --example raop_connect -- 192.168.0.25:5000 [tone-seconds]`

use std::net::SocketAddr;
use std::time::Duration;

use airplay2::types::RaopCapabilities;
use airplay2::{
    AirPlayDevice, ClientConfig, DeviceCapabilities, PreferredProtocol, RaopClientConfig,
    UnifiedAirPlayClient,
};

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "The bounded test tone uses f32 phase and deliberately quantizes to i16 samples"
)]
fn next_stereo_packet(phase_l: &mut f32, phase_r: &mut f32) -> Vec<u8> {
    const PACKETS_PER_SECOND: f32 = 44_100.0;
    let mut pcm = Vec::with_capacity(352 * 4);
    for _ in 0..352 {
        let left = (phase_l.sin() * 4096.0) as i16;
        let right = (phase_r.sin() * 4096.0) as i16;
        pcm.extend_from_slice(&left.to_le_bytes());
        pcm.extend_from_slice(&right.to_le_bytes());
        *phase_l =
            (*phase_l + 440.0 * std::f32::consts::TAU / PACKETS_PER_SECOND) % std::f32::consts::TAU;
        *phase_r =
            (*phase_r + 880.0 * std::f32::consts::TAU / PACKETS_PER_SECOND) % std::f32::consts::TAU;
    }
    pcm
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter("airplay2=debug")
        .init();

    let address = std::env::args()
        .nth(1)
        .ok_or("usage: raop_connect <device-ip:port> [tone-seconds]")?
        .parse::<SocketAddr>()?;
    let tone_seconds = std::env::args()
        .nth(2)
        .map_or(Ok(0), |value| value.parse::<u32>())?;
    let unencrypted_pcm = std::env::args().nth(3).as_deref() != Some("alac");

    let device = AirPlayDevice {
        id: "explicit-raop-target".to_string(),
        name: "Explicit RAOP target".to_string(),
        model: None,
        addresses: vec![address.ip()],
        port: address.port(),
        capabilities: DeviceCapabilities::default(),
        raop_port: Some(address.port()),
        raop_capabilities: Some(RaopCapabilities::default()),
        txt_records: std::collections::HashMap::new(),
        last_seen: None,
        ipv6_scope_id: None,
    };
    let config = ClientConfig {
        preferred_protocol: PreferredProtocol::ForceRaop,
        raop: RaopClientConfig {
            unencrypted_pcm,
            allow_record_timeout: std::env::var("RAOP_RECORD_ACK_REQUIRED").as_deref() != Ok("1"),
            rsa_public_key: None,
            password: std::env::var("RAOP_PASSWORD").ok().map(Into::into),
            ..RaopClientConfig::default()
        },
        ..ClientConfig::default()
    };
    let mut client = UnifiedAirPlayClient::with_config(config);

    let mode = if unencrypted_pcm {
        "unencrypted PCM"
    } else {
        "RSA-encrypted ALAC"
    };
    println!("Opening {mode} RAOP session to {address}");
    client.connect(device).await?;
    println!(
        "Connected with {:?}; inspect RECORD acknowledgement above",
        client.protocol()
    );

    if tone_seconds > 0 {
        // The bounded diagnostic applies -20.1 dB before RECORD.
        let frames = u64::from(tone_seconds) * 44_100;
        let packet_count = frames.div_ceil(352);
        let packet_duration = Duration::from_secs_f64(352.0 / 44_100.0);
        let mut interval = tokio::time::interval(packet_duration);
        // A late tick must be caught up, or the lead over the device shrinks for good.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        let mut phase_l = 0.0f32;
        let mut phase_r = 0.0f32;

        println!("Sending {frames} frames of 440 Hz left / 880 Hz right PCM");
        let pause_halfway = std::env::var_os("RAOP_PAUSE").is_some();
        for index in 0..packet_count {
            if pause_halfway && index == packet_count / 2 {
                client.pause().await?;
                println!("Paused for 3 seconds");
                tokio::time::sleep(Duration::from_secs(3)).await;
                client.play().await?;
                println!("Resumed");
                // Only late packets are caught up, not the pause itself.
                interval.reset();
            }
            // RAOP_CONTROLS=1: a new volume every 3 s, then metadata and artwork.
            if std::env::var_os("RAOP_CONTROLS").is_some() && index % 376 == 188 {
                let step = usize::try_from(index / 376)?;
                if let Some(volume) = [1.0, 0.5, 0.1, 0.02, 0.0, 0.5].get(step) {
                    if let Some(session) = client.session_mut() {
                        println!("volume {volume}: {:?}", session.set_volume(*volume).await);
                    }
                }
            }
            interval.tick().await;
            let packet = next_stereo_packet(&mut phase_l, &mut phase_r);
            if index == 0 {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
                println!("FIRST_SEND {}", now.as_secs_f64());
            }
            client.stream_audio(&packet).await?;
        }
        if let Some(session) = client
            .session_mut()
            .filter(|_| std::env::var_os("RAOP_CONTROLS").is_some())
        {
            let track = airplay2::types::TrackInfo {
                title: "Probe".to_string(),
                artist: "airplay2".to_string(),
                duration_secs: Some(20.0),
                ..Default::default()
            };
            println!("metadata: {:?}", session.set_metadata(&track).await);
            let artwork = [0xFF, 0xD8, 0xFF, 0xD9];
            println!("artwork: {:?}", session.set_artwork(&artwork).await);
            let progress = session.set_progress(
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(20),
            );
            println!("progress: {:?}", progress.await);
        }
        println!("Source complete; draining the receiver's 1.5-second startup buffer");
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }

    client.disconnect().await?;
    println!("RAOP teardown completed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_source_uses_client_little_endian_pcm_contract() {
        let mut phase_l = 0.0;
        let mut phase_r = 0.0;
        let packet = next_stereo_packet(&mut phase_l, &mut phase_r);
        let expected_left = ((440.0 * std::f32::consts::TAU / 44_100.0).sin() * 4096.0) as i16;
        let expected_right = ((880.0 * std::f32::consts::TAU / 44_100.0).sin() * 4096.0) as i16;
        assert_eq!(&packet[..2], &0i16.to_le_bytes());
        assert_eq!(&packet[4..6], &expected_left.to_le_bytes());
        assert_eq!(&packet[6..8], &expected_right.to_le_bytes());
    }
}
