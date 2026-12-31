//! Backpressured `AudioSource` framing for RAOP.
//!
//! RAOP's source API is synchronous. A single blocking worker produces reads
//! into a one-element channel, so pause and slow pacing cannot create an
//! unbounded prefetch queue, and it owns only one in-flight read.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::streaming::AudioSource;

pub(super) const PCM_FRAME_BYTES: usize = 352 * 2 * 2;

/// Outcome of a finite or cancelled RAOP source stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RaopSourceStats {
    /// Frames accepted by the sender, excluding a partially paused queued frame.
    pub packets_sent: u64,
    /// Bytes deliberately read from the source, not zero-fill at its EOF.
    pub bytes_read: usize,
    /// Whether the source reached a confirmed EOF before ending.
    pub eof: bool,
    /// Time spent reading, pacing, and emitting the source.
    pub elapsed: Duration,
}

struct SourceReader {
    reads: mpsc::Receiver<Result<Option<Vec<u8>>, String>>,
    pending: Vec<u8>,
    eof: bool,
    task: JoinHandle<()>,
}

impl SourceReader {
    fn new<S: AudioSource + 'static>(mut source: S) -> Self {
        let (send, reads) = mpsc::channel(1);
        let task = tokio::task::spawn_blocking(move || {
            let mut buffer = vec![0u8; PCM_FRAME_BYTES];
            loop {
                let result = match source.read(&mut buffer) {
                    Ok(0) => Ok(None),
                    Ok(count) => Ok(Some(buffer[..count].to_vec())),
                    Err(error) => Err(error.to_string()),
                };
                if send.blocking_send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            reads,
            pending: Vec::with_capacity(2 * PCM_FRAME_BYTES),
            eof: false,
            task,
        }
    }

    async fn next_frame(&mut self) -> Result<Option<(Vec<u8>, usize)>, String> {
        if self.eof {
            return Ok(None);
        }
        loop {
            if self.pending.len() >= PCM_FRAME_BYTES {
                let frame = self.pending.drain(..PCM_FRAME_BYTES).collect();
                return Ok(Some((frame, PCM_FRAME_BYTES)));
            }
            let Some(read) = self.reads.recv().await else {
                return Err("RAOP source worker stopped without an EOF or an error".to_string());
            };
            let Some(read) = read? else {
                self.eof = true;
                if self.pending.is_empty() {
                    return Ok(None);
                }
                let byte_count = self.pending.len();
                self.pending.resize(PCM_FRAME_BYTES, 0);
                return Ok(Some((std::mem::take(&mut self.pending), byte_count)));
            };
            self.pending.extend_from_slice(&read);
        }
    }
}

impl Drop for SourceReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl super::session::RaopSessionImpl {
    /// Stream 44.1 kHz, stereo, little-endian 16-bit PCM from an `AudioSource`.
    ///
    /// The source is read on a blocking worker with one bounded prefetch entry.
    /// Cancelling this future stops prefetch once its current blocking read
    /// returns; the synchronous source trait cannot forcibly interrupt that
    /// read. Clock service remains independently active while a source blocks
    /// or reaches EOF. Session pause state is checked at frame boundaries.
    /// A short final read is zero-padded to one RAOP frame; source EOF
    /// does not invent extra media to drain the receiver.
    ///
    /// # Errors
    ///
    /// Returns an error if the session is disconnected, the source is not CD-quality PCM,
    /// a source read fails, or media transport fails. Cancellation stops prefetch at the
    /// boundary described above rather than reporting EOF.
    pub async fn stream_audio_source<S: AudioSource + 'static>(
        &mut self,
        source: S,
    ) -> Result<RaopSourceStats, crate::AirPlayError> {
        if !super::session::AirPlaySession::is_connected(self) {
            return Err(crate::AirPlayError::Disconnected {
                device_name: "RAOP receiver".to_string(),
            });
        }
        let format = source.format();
        if format != crate::audio::AudioFormat::CD_QUALITY {
            return Err(crate::AirPlayError::InvalidParameter {
                name: "RAOP audio source format".to_string(),
                message: format!("expected 44.1 kHz stereo signed 16-bit PCM, got {format:?}"),
            });
        }
        let mut source = SourceReader::new(source);
        let mut stats = RaopSourceStats::default();
        let started = std::time::Instant::now();
        // Packets are due on a fixed timetable: sleeping a packet's length after
        // each one falls behind real time, and the device keeps running dry.
        let packet_length = std::time::Duration::from_secs_f64(f64::from(352u16) / 44_100.0);
        let mut due = tokio::time::Instant::now();
        // As far behind as the device can be and still hold audio to play. This
        // matches when the streamer starts a new stretch.
        let catch_up = self
            .lead()
            .saturating_sub(std::time::Duration::from_millis(100))
            .max(std::time::Duration::from_millis(200));
        while !stats.eof {
            if super::session::AirPlaySession::playback_state(self)
                .await
                .is_playing
            {
                match source.next_frame().await {
                    Ok(Some((frame, byte_count))) => {
                        stats.bytes_read += byte_count;
                        super::session::AirPlaySession::stream_audio(self, &frame).await?;
                        stats.packets_sent += 1;
                    }
                    Ok(None) => {
                        stats.eof = true;
                        break;
                    }
                    Err(error) => {
                        return Err(crate::AirPlayError::PlaybackError {
                            message: format!("RAOP audio source failed: {error}"),
                        });
                    }
                }
            }
            due += packet_length;
            // Catch up after a short hold up. After a long one, or a pause, the
            // device has run dry, so carry on from now instead of bursting.
            let now = tokio::time::Instant::now();
            if now.saturating_duration_since(due) > catch_up {
                due = now;
            }
            tokio::time::sleep_until(due).await;
        }
        stats.elapsed = started.elapsed();
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct ShortReads {
        remaining: usize,
        eof: bool,
    }

    impl AudioSource for ShortReads {
        fn format(&self) -> crate::audio::AudioFormat {
            crate::audio::AudioFormat::CD_QUALITY
        }

        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                if self.eof {
                    return Err(std::io::Error::other("probe error"));
                }
                self.eof = true;
                return Ok(0);
            }
            let n = self.remaining.min(7).min(buffer.len());
            buffer[..n].fill(0x5a);
            self.remaining -= n;
            Ok(n)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn short_reads_form_one_bounded_frame_and_pad_only_at_eof() {
        let mut reader = SourceReader::new(ShortReads {
            remaining: PCM_FRAME_BYTES + 3,
            eof: false,
        });
        let (first, bytes) = reader.next_frame().await.unwrap().unwrap();
        assert_eq!(bytes, PCM_FRAME_BYTES);
        assert_eq!(first.len(), PCM_FRAME_BYTES);
        assert!(first.iter().all(|byte| *byte == 0x5a));
        let (tail, bytes) = reader.next_frame().await.unwrap().unwrap();
        assert_eq!(bytes, 3);
        assert_eq!(tail.len(), PCM_FRAME_BYTES);
        assert_eq!(&tail[..3], &[0x5a; 3]);
        assert!(tail[3..].iter().all(|byte| *byte == 0));
        assert!(reader.next_frame().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn source_errors_propagate_without_another_read() {
        let mut reader = SourceReader::new(ShortReads {
            remaining: 0,
            eof: true,
        });
        assert!(
            reader
                .next_frame()
                .await
                .unwrap_err()
                .contains("probe error")
        );
    }
}
