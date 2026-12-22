//! Bounded loopback-only receiver for third-party sender interoperability.
//!
//! This example is deliberately not advertised on the network.
//! The optional second CLI argument writes only a public key for a matching
//! configured test key pair; private key material is never written.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};

fn tone_power(samples: &[i16], channel: usize, frequency: f64) -> f64 {
    let coefficient = 2.0 * (frequency * std::f64::consts::TAU / 44_100.0).cos();
    let (mut previous, mut before_previous) = (0.0, 0.0);
    let mut count = 0;
    for frame in samples.chunks_exact(2).skip(1_000) {
        let current = f64::from(frame[channel]) + coefficient * previous - before_previous;
        before_previous = previous;
        previous = current;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (previous * previous + before_previous * before_previous
        - coefficient * previous * before_previous)
        .max(0.0)
        / (count as f64 * count as f64)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Only the scoped RAOP warning is enabled by default: no SDP keys or audio
    // bytes. The explicitly selected recovery diagnostic exposes counters only.
    let recovery_trace = std::env::var_os("RAOP_TRACE").is_some_and(|value| value == "gaps");
    let filter = if recovery_trace {
        "airplay2::receiver::receiver_manager=debug,airplay2::receiver::raop_playback=debug,\
         airplay2::receiver::rtsp_handler=warn"
    } else {
        "airplay2::receiver::rtsp_handler=warn"
    };
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    // Only the scoped RAOP warning is enabled: no SDP keys or audio bytes.
    let mut gen1_draft = false;
    let mut fault_scenario = false;
    // Stay up across many sessions, for tools/raop_rtsp_fuzz.py.
    let mut serve = false;
    for argument in std::env::args().skip(3) {
        match argument.as_str() {
            "--gen1-draft" => gen1_draft = true,
            "--fault-scenario" => fault_scenario = true,
            "--serve" => serve = true,
            other => return Err(format!("unknown receiver option: {other}").into()),
        }
    }
    let requested_port = std::env::args()
        .nth(1)
        .map_or(Ok(0), |port| port.parse::<u16>())?;
    let private_key = RaopRsaPrivateKey::generate()?;
    if let Some(path) = std::env::args_os().nth(2) {
        use rsa::pkcs8::EncodePublicKey;

        let public_key = private_key
            .public_key()
            .to_public_key_pem(Default::default())?;
        std::fs::write(path, public_key)?;
    }
    let config = ReceiverConfig {
        port: requested_port,
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise: false,
        device_mac: Some([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
        rsa_private_key: Some(private_key),
        raop_profile: if gen1_draft {
            airplay2::receiver::RaopReceiverProfile::AirPortExpressGen1Draft
        } else {
            airplay2::receiver::RaopReceiverProfile::Generic
        },
        session_timeout: Duration::from_secs(20),
        ..Default::default()
    };
    let mut receiver = AirPlayReceiver::new(config);
    let mut events = receiver.subscribe();
    receiver.start().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(if serve { 3600 } else { 35 });
    let shutdown = async {
        use tokio::io::AsyncBufReadExt;

        let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await;
    };
    tokio::pin!(shutdown);
    let mut samples = Vec::<i16>::new();
    let mut sample_rate = 0;
    let mut channels = 0;
    let mut concealed_packets = 0;
    loop {
        let event = tokio::select! {
            event = tokio::time::timeout_at(deadline, events.recv()) => event??,
            _ = &mut shutdown => break,
        };
        match event {
            ReceiverEvent::Started { port, .. } => {
                println!("receiver_port={port}");
                std::io::stdout().flush()?;
            }
            ReceiverEvent::AudioData {
                sample_rate: current_rate,
                channels: current_channels,
                samples: current_samples,
                concealed,
                ..
            } if !serve => {
                sample_rate = current_rate;
                channels = current_channels;
                if concealed {
                    concealed_packets += 1;
                } else {
                    samples.extend(current_samples);
                }
            }
            ReceiverEvent::Error { message, .. } => eprintln!("receiver_error={message}"),
            ReceiverEvent::ClientDisconnected { reason, .. } => {
                println!("client_disconnected={reason}");
            }
            ReceiverEvent::PlaybackStarted => println!("playback_started"),
            ReceiverEvent::PlaybackStopped if !serve => break,
            ReceiverEvent::Stopped => break,
            _ => {}
        }
    }
    receiver.stop().await?;
    if serve {
        return Ok(());
    }
    let left = tone_power(&samples, 0, 440.0);
    let right = tone_power(&samples, 1, 880.0);
    let cross = tone_power(&samples, 0, 880.0);
    let valid = if fault_scenario {
        samples.len() >= 4_000
            && sample_rate == 44_100
            && channels == 2
            && left > 1_000.0
            && right > 1_000.0
            && cross < left / 100.0
    } else {
        samples.len() >= 88_200
            && sample_rate == 44_100
            && channels == 2
            && left > 1_000_000.0
            && right > 1_000_000.0
            && cross < left / 100.0
    };
    println!(
        "audio_summary sample_rate={sample_rate} channels={channels} stereo_frames={} \
         concealed_packets={concealed_packets} left_440={left:.3} right_880={right:.3} \
         left_cross_880={cross:.3} verified={valid}",
        samples.len() / 2
    );
    if !valid {
        return Err("independent sender did not decode the expected stereo signal".into());
    }
    Ok(())
}
