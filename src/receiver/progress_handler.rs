//! Playback progress handling

use std::time::Duration;

/// Playback progress update
#[derive(Debug, Clone, Copy)]
pub struct PlaybackProgress {
    /// Start position in seconds
    pub start: f64,
    /// Current position in seconds
    pub current: f64,
    /// End position (duration) in seconds
    pub end: f64,
}

impl PlaybackProgress {
    /// Get current position as Duration
    #[must_use]
    pub fn position(&self) -> Duration {
        Duration::from_secs_f64(self.current)
    }

    /// Get total duration
    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.end)
    }

    /// Get progress as percentage (0.0 to 1.0)
    #[must_use]
    pub fn percentage(&self) -> f64 {
        if self.end <= 0.0 {
            return 0.0;
        }
        (self.current / self.end).clamp(0.0, 1.0)
    }

    /// Get remaining time
    #[must_use]
    pub fn remaining(&self) -> Duration {
        Duration::from_secs_f64((self.end - self.current).max(0.0))
    }
}

/// RTP clock rate of RAOP, and the default before a stream is set up.
pub(crate) const DEFAULT_SAMPLE_RATE: u32 = 44_100;

/// Parse progress from a RAOP `SET_PARAMETER` body (44.1 kHz RTP clock).
///
/// See [`parse_progress_at`].
#[must_use]
pub fn parse_progress(body: &str) -> Option<PlaybackProgress> {
    parse_progress_at(body, DEFAULT_SAMPLE_RATE)
}

/// Parse progress from a `SET_PARAMETER` body.
///
/// Format: `progress: start/current/end\r\n`, each an RTP timestamp. The
/// result is in seconds from `start`, so `start` is always zero.
#[must_use]
pub fn parse_progress_at(body: &str, sample_rate: u32) -> Option<PlaybackProgress> {
    for line in body.lines() {
        if let Some(value) = line.trim().strip_prefix("progress:") {
            let mut parts = value.trim().split('/').map(str::parse::<u32>);
            let (Some(Ok(start)), Some(Ok(current)), Some(Ok(end)), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            // RTP timestamps wrap, and `current` can sit just before `start`.
            let seconds = |timestamp: u32| {
                let offset = timestamp.wrapping_sub(start);
                let frames = i32::from_ne_bytes(offset.to_ne_bytes()).max(0);
                f64::from(frames) / f64::from(sample_rate.max(1))
            };
            return Some(PlaybackProgress {
                start: 0.0,
                current: seconds(current),
                end: seconds(end),
            });
        }
    }

    None
}
