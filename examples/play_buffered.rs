//! Example: `AirPlay` 2 buffered TCP audio (`type=103`) streaming.
//!
//! Usage:
//!   cargo run --example play_buffered -- bedroom
//!   cargo run --example play_buffered -- --alac bedroom
//!   cargo run --example play_buffered -- --aac bedroom
//!   cargo run --example play_buffered -- --ntp bedroom

use std::f32::consts::PI;
use std::time::Duration;

use airplay2::audio::{AudioCodec, AudioFormat};
use airplay2::streaming::AudioSource;
use airplay2::{AirPlayClient, AirPlayConfig, AudioStreamMode, TimingProtocol, scan};

struct StereoTone {
    phase_l: f32,
    phase_r: f32,
    freq_l: f32,
    freq_r: f32,
    gain: f32,
    samples_generated: u64,
    max_samples: u64,
}

impl StereoTone {
    fn new(freq_l: f32, freq_r: f32, secs: u32, gain: f32) -> Self {
        Self {
            phase_l: 0.0,
            phase_r: 0.0,
            freq_l,
            freq_r,
            gain,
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
                reason = "Sine wave scaled to gain of i16::MAX fits in i16"
            )]
            let l = ((self.phase_l * 2.0 * PI).sin() * f32::from(i16::MAX) * self.gain) as i16;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "Sine wave scaled to gain of i16::MAX fits in i16"
            )]
            let r = ((self.phase_r * 2.0 * PI).sin() * f32::from(i16::MAX) * self.gain) as i16;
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

    let mut codec = AudioCodec::Alac;
    let mut timing = TimingProtocol::Ptp;
    let mut hires = false;
    let mut bit_depth = 16u8;
    let mut gain = 0.5f32;
    let mut stream_mode = AudioStreamMode::Buffered;
    let mut auto_negotiate = true;
    let mut target_name = String::from("bedroom");

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pcm" => codec = AudioCodec::Pcm,
            "--alac" => codec = AudioCodec::Alac,
            "--aac" => codec = AudioCodec::Aac,
            "--ntp" => timing = TimingProtocol::Ntp,
            "--hires" => hires = true,
            "--24bit" => bit_depth = 24,
            "--realtime" => stream_mode = AudioStreamMode::Realtime,
            "--auto" => stream_mode = AudioStreamMode::Auto,
            "--force" => auto_negotiate = false,
            "--gain" => {
                if let Some(v) = args.next() {
                    gain = v.parse().unwrap_or(0.5);
                }
            }
            other => target_name = other.to_string(),
        }
    }

    println!("Scanning for {target_name}...");
    let devices = scan(Duration::from_secs(3)).await?;
    let device = devices
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(&target_name))
        .ok_or_else(|| format!("Device {target_name} not found"))?;

    let config = AirPlayConfig::builder()
        .stream_mode(stream_mode)
        .audio_codec(codec)
        .timing_protocol(timing)
        .prefer_hires_audio(hires)
        .bit_depth(bit_depth)
        .auto_negotiate_format(auto_negotiate)
        .latency_ms(1500)
        .build();

    let mut client = AirPlayClient::new(config);
    println!(
        "Connecting to {} in {:?} mode (codec={:?}, timing={:?}, hires={}, bit_depth={})...",
        device.name, stream_mode, codec, timing, hires, bit_depth
    );
    client.connect(&device).await?;
    client.set_volume(1.0).await?;
    println!("Connected! Waiting 2s for PTP clock servo to lock...");
    tokio::time::sleep(Duration::from_secs(2)).await;
    println!("Streaming 440Hz L / 880Hz R for 6 seconds...");
    client
        .stream_audio(StereoTone::new(440.0, 880.0, 6, gain))
        .await?;
    client.disconnect().await?;
    println!("Done!");
    Ok(())
}
