//! Test signals and the judging of what arrived.

/// Stereo noise that never repeats within a test, so a dropped, repeated or
/// reordered sample cannot go unnoticed.
pub fn noise(frames: usize, seed: u32) -> Vec<i16> {
    let mut state = seed | 1;
    (0..frames * 2)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let [low, high, ..] = state.to_le_bytes();
            i16::from_le_bytes([low, high]) / 4
        })
        .collect()
}

/// 440 Hz left, 880 Hz right, for the lossy codecs.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn tones(frames: usize, rate: u32) -> Vec<i16> {
    (0..frames)
        .flat_map(|frame| {
            let time = frame as f64 / f64::from(rate) * std::f64::consts::TAU;
            [
                ((time * 440.0).sin() * 8000.0) as i16,
                ((time * 880.0).sin() * 8000.0) as i16,
            ]
        })
        .collect()
}

pub fn bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// `received` must be `sent`, sample for sample. Silence padding after the end
/// is allowed.
pub fn exactly(sent: &[i16], received: &[i16]) -> Result<(), String> {
    let same = sent
        .iter()
        .zip(received)
        .take_while(|(a, b)| a == b)
        .count();
    if same < sent.len() {
        return Err(format!(
            "differs at sample {same} of {} (received {})",
            sent.len(),
            received.len()
        ));
    }
    if received[same..].iter().any(|&s| s != 0) {
        return Err(format!("{} extra samples", received.len() - same));
    }
    Ok(())
}

/// Each tone on its own channel, nearly all of it there, with no holes.
pub fn tone_intact(received: &[i16], frames: usize, rate: u32) -> Result<(), String> {
    let got = received.len() / 2;
    if got < frames * 9 / 10 {
        return Err(format!("only {got} of {frames} frames arrived"));
    }
    for (channel, wanted, other) in [(0, 440.0, 880.0), (1, 880.0, 440.0)] {
        // Codecs take a while to start and may pad the end.
        let side: Vec<f64> = received
            .chunks_exact(2)
            .skip(4096)
            .take(frames * 8 / 10)
            .map(|frame| f64::from(frame[channel]))
            .collect();
        if side.is_empty() {
            return Err(format!("too little audio to analyse ({got} frames)"));
        }
        let strength = |frequency: f64| {
            let step = frequency * std::f64::consts::TAU / f64::from(rate);
            #[allow(clippy::cast_precision_loss)]
            let (mut re, mut im, mut n) = (0.0, 0.0, 0.0);
            for sample in &side {
                re += sample * (step * n).cos();
                im += sample * (step * n).sin();
                n += 1.0;
            }
            2.0 * f64::hypot(re, im) / n
        };
        // The whole stretch has to stay in phase to add up to this.
        let (right, wrong) = (strength(wanted), strength(other));
        if right < 6000.0 || wrong > 500.0 {
            return Err(format!(
                "channel {channel}: {wanted} Hz at {right:.0}, {other} Hz at {wrong:.0}"
            ));
        }
    }
    Ok(())
}
