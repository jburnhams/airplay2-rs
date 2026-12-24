//! Listen to real hardware through a sound card input: record with `pw-record`
//! and find which test tones were played, when and how loud.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const RATE: usize = 44_100;
/// The stretch judged at a time: 50 ms.
const WINDOW: usize = RATE / 20;
/// Quietest tone taken as played, well above the noise of an idle input.
const AUDIBLE: f64 = 30.0;

/// What a track sounds like: 440 Hz left, 880 Hz right.
pub const WANTED: (f64, f64) = (440.0, 880.0);
/// Audio which must never come out, because it was paused or flushed away.
pub const UNWANTED: (f64, f64) = (1500.0, 2200.0);

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
/// Quiet enough not to clip a line input fed by a speaker output.
pub fn signal((left, right): (f64, f64), seconds: f64) -> Vec<i16> {
    (0..(seconds * RATE as f64) as usize)
        .flat_map(|frame| {
            let time = frame as f64 / RATE as f64 * std::f64::consts::TAU;
            [
                ((time * left).sin() * 1000.0) as i16,
                ((time * right).sin() * 1000.0) as i16,
            ]
        })
        .collect()
}

pub struct Recording {
    recorder: Child,
    file: PathBuf,
}

impl Recording {
    pub async fn start(source: &str) -> std::io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let file = std::env::temp_dir().join(format!(
            "airplay-matrix-{}-{}.wav",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let recorder = Command::new("pw-record")
            .args(["--rate", "44100", "--channels", "2", "--format", "s16"])
            .args(["--target", source])
            .arg(&file)
            .spawn()?;
        let recording = Self { recorder, file };
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(recording)
    }

    /// Stop, and describe what was heard.
    pub fn finish(mut self) -> Result<Heard, String> {
        // The header's length is left unfinished, so take all that follows it.
        self.recorder.kill().map_err(|e| e.to_string())?;
        self.recorder.wait().map_err(|e| e.to_string())?;
        let bytes = std::fs::read(&self.file).map_err(|e| e.to_string())?;
        let data = bytes
            .windows(4)
            .position(|w| w == b"data")
            .ok_or("nothing was recorded")?;
        let samples: Vec<i16> = bytes
            .get(data + 8..)
            .ok_or("the recording is cut short")?
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        Ok(Heard {
            wanted: windows(&samples, WANTED),
            unwanted: windows(&samples, UNWANTED),
        })
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.recorder.kill();
        let _ = self.recorder.wait();
        let _ = std::fs::remove_file(&self.file);
    }
}

/// The level of the tone pair in each window, zero unless both are there.
#[allow(clippy::cast_precision_loss)]
fn windows(samples: &[i16], (left, right): (f64, f64)) -> Vec<f64> {
    samples
        .chunks_exact(WINDOW * 2)
        .map(|window| {
            let strength = |channel: usize, frequency: f64| {
                let step = frequency * std::f64::consts::TAU / RATE as f64;
                let (mut re, mut im) = (0.0, 0.0);
                for (n, frame) in window.chunks_exact(2).enumerate() {
                    let sample = f64::from(frame[channel]);
                    re += sample * (step * n as f64).cos();
                    im += sample * (step * n as f64).sin();
                }
                2.0 * f64::hypot(re, im) / WINDOW as f64
            };
            let level = strength(0, left).min(strength(1, right));
            if level > AUDIBLE { level } else { 0.0 }
        })
        .collect()
}

pub struct Heard {
    wanted: Vec<f64>,
    unwanted: Vec<f64>,
}

/// Unbroken stretches of sound, as (seconds, typical level). Clicks under
/// 200 ms are not counted.
#[allow(clippy::cast_precision_loss)]
fn stretches(levels: &[f64]) -> Vec<(f64, f64)> {
    levels
        .split(|&level| level == 0.0)
        .filter(|run| run.len() >= 4)
        .map(|run| {
            let mut sorted = run.to_vec();
            sorted.sort_by(f64::total_cmp);
            (run.len() as f64 / 20.0, sorted[sorted.len() / 2])
        })
        .collect()
}

impl Heard {
    /// Require one unbroken stretch of the track for each entry of `seconds`,
    /// and nothing that should have been dropped. Returns their levels.
    pub fn tracks(&self, seconds: &[f64]) -> Result<Vec<f64>, String> {
        let dropped = stretches(&self.unwanted);
        if !dropped.is_empty() {
            return Err(format!(
                "heard audio that was paused or flushed: {dropped:?}"
            ));
        }
        let mut heard = stretches(&self.wanted);
        // The device clicks faintly as a session ends.
        let loudest = heard.iter().map(|&(_, level)| level).fold(0.0, f64::max);
        heard.retain(|&(_, level)| level > loudest / 100.0);
        let right = heard.len() == seconds.len()
            && heard
                .iter()
                .zip(seconds)
                .all(|((got, _), want)| (got - want).abs() < 0.25);
        if !right {
            return Err(format!(
                "heard (seconds, level) {heard:?}, wanted stretches of {seconds:?} s"
            ));
        }
        Ok(heard.iter().map(|&(_, level)| level).collect())
    }
}
