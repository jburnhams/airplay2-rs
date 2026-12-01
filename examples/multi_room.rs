//! Example: Synchronized multi-room `AirPlay` 2 playback.
//!
//! Usage:
//!   cargo run --example multi_room -- bedroom bathroom
//!   cargo run --example multi_room -- --ntp bedroom bathroom
//!   cargo run --example multi_room -- --ntp --dynamic bathroom bedroom

use std::f32::consts::PI;
use std::time::{Duration, Instant};

use airplay2::audio::AudioFormat;
use airplay2::streaming::AudioSource;
use airplay2::{AirPlayConfig, MultiRoomPlayer, TimingProtocol, scan};

struct StereoTone {
    phase_l: f32,
    phase_r: f32,
    freq_l: f32,
    freq_r: f32,
    samples_generated: u64,
    max_samples: u64,
}

impl StereoTone {
    fn new(freq_l: f32, freq_r: f32, secs: u32) -> Self {
        Self {
            phase_l: 0.0,
            phase_r: 0.0,
            freq_l,
            freq_r,
            samples_generated: 0,
            max_samples: u64::from(secs) * 44100,
        }
    }
}

impl AudioSource for StereoTone {
    fn format(&self) -> AudioFormat {
        AudioFormat::CD_QUALITY
    }

    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.samples_generated >= self.max_samples {
            return Ok(0);
        }
        let mut written = 0;
        for chunk in buffer.chunks_exact_mut(4) {
            if self.samples_generated >= self.max_samples {
                break;
            }
            #[allow(
                clippy::cast_possible_truncation,
                reason = "Sine wave scaled to 50% of i16::MAX fits in i16"
            )]
            let l = ((self.phase_l * 2.0 * PI).sin() * f32::from(i16::MAX) * 0.5) as i16;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "Sine wave scaled to 50% of i16::MAX fits in i16"
            )]
            let r = ((self.phase_r * 2.0 * PI).sin() * f32::from(i16::MAX) * 0.5) as i16;
            chunk[0..2].copy_from_slice(&l.to_le_bytes());
            chunk[2..4].copy_from_slice(&r.to_le_bytes());
            self.phase_l = (self.phase_l + self.freq_l / 44100.0).fract();
            self.phase_r = (self.phase_r + self.freq_r / 44100.0).fract();
            self.samples_generated += 1;
            written += 4;
        }
        Ok(written)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("airplay2=info")),
        )
        .init();

    let mut use_ntp = false;
    let mut dynamic_mode = false;
    let mut target_names: Vec<String> = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--ntp" {
            use_ntp = true;
        } else if arg == "--dynamic" {
            dynamic_mode = true;
        } else {
            target_names.push(arg);
        }
    }

    println!("Scanning for AirPlay 2 devices...");
    let discovered = scan(Duration::from_secs(3)).await?;

    let devices: Vec<_> = if target_names.is_empty() {
        discovered
            .into_iter()
            .filter(airplay2::AirPlayDevice::supports_airplay2)
            .take(2)
            .collect()
    } else {
        target_names
            .iter()
            .filter_map(|name| {
                discovered
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(name))
                    .cloned()
            })
            .collect()
    };

    if devices.len() < 2 {
        println!(
            "Need at least 2 AirPlay 2 devices (found {}). Pass device names as args, e.g.: cargo \
             run --example multi_room -- bedroom bathroom",
            devices.len()
        );
        return Ok(());
    }

    let timing = if use_ntp {
        TimingProtocol::Ntp
    } else {
        TimingProtocol::Ptp
    };
    let config = AirPlayConfig::builder()
        .timing_protocol(timing)
        .latency_ms(200)
        .build();

    let mut player = MultiRoomPlayer::new(config);
    if dynamic_mode {
        println!(
            "Dynamic mode: connecting initially to {} (timing={:?}, groupUUID={})...",
            devices[0].name,
            timing,
            player.group_uuid()
        );
        let t0 = Instant::now();
        player.connect_all(&devices[..1]).await?;
        println!(
            "Connected {} in {:.0}ms; starting 14s stream...",
            devices[0].name,
            t0.elapsed().as_secs_f64() * 1000.0
        );

        let second = devices[1].clone();
        let first_name = devices[0].name.clone();
        let stream_fut = player.stream_audio(StereoTone::new(440.0, 880.0, 14));
        let control_fut = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let t_add = Instant::now();
            println!("[+1s] Dynamically adding {} mid-stream...", second.name);
            player.add_member(&second).await?;
            println!(
                "[+{:.1}s] {} joined live! (add_member took {:.0}ms, members={})",
                1.0 + t_add.elapsed().as_secs_f64(),
                second.name,
                t_add.elapsed().as_secs_f64() * 1000.0,
                player.member_count()
            );

            tokio::time::sleep(Duration::from_secs(5)).await;
            println!("Removing {} mid-stream...", first_name);
            player.remove_member(&first_name).await?;
            println!(
                "{} removed cleanly! (remaining members={})",
                first_name,
                player.member_count()
            );
            Ok::<(), airplay2::AirPlayError>(())
        };
        let (stream_res, ctrl_res) = tokio::join!(stream_fut, control_fut);
        stream_res?;
        ctrl_res?;
    } else {
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        println!(
            "Connecting in parallel to {:?} (timing={:?}, groupUUID={})...",
            names,
            timing,
            player.group_uuid()
        );

        let t0 = Instant::now();
        player.connect_all(&devices).await?;
        println!(
            "Connected and synchronized {} speakers in {:.0}ms!",
            player.member_count(),
            t0.elapsed().as_secs_f64() * 1000.0
        );

        println!("Streaming synchronized 440Hz L / 880Hz R stereo tone for 5 seconds...");
        player
            .stream_audio(StereoTone::new(440.0, 880.0, 5))
            .await?;
    }

    println!("Disconnecting...");
    player.disconnect_all().await?;
    println!("Done!");
    Ok(())
}
