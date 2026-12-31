use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use airplay2::audio::AudioFormat;
use airplay2::protocol::rtp::NtpTimestamp;
use airplay2::protocol::rtp::raop_timing::{RaopTimingRequest, RaopTimingResponse};
use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};
use airplay2::streaming::AudioSource;
use airplay2::{AirPlaySession, RaopSessionImpl};

struct FragmentedTone {
    entered_read: Arc<AtomicBool>,
    remaining: Vec<u8>,
    at: usize,
}

impl AudioSource for FragmentedTone {
    fn format(&self) -> AudioFormat {
        AudioFormat::CD_QUALITY
    }

    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if !self.entered_read.swap(true, Ordering::Release) {
            std::thread::sleep(Duration::from_millis(250));
        }
        let count = self
            .remaining
            .len()
            .saturating_sub(self.at)
            .min(7)
            .min(buffer.len());
        buffer[..count].copy_from_slice(&self.remaining[self.at..self.at.saturating_add(count)]);
        self.at = self.at.saturating_add(count);
        Ok(count)
    }
}

struct FailedSource;
impl AudioSource for FailedSource {
    fn format(&self) -> AudioFormat {
        AudioFormat::CD_QUALITY
    }
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("intentional source failure"))
    }
}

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
    let coefficient = 2.0 * (frequency * std::f64::consts::TAU / 44_100.0).cos();
    let (mut s1, mut s2) = (0.0, 0.0);
    let mut count = 0;
    for frame in samples.chunks_exact(2).skip(100) {
        let s0 = f64::from(frame[channel]) + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
        count += 1;
    }
    (s1 * s1 + s2 * s2 - coefficient * s1 * s2).max(0.0) / (count as f64 * count as f64)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn owned_source_service_survives_blocking_reads_and_reports_eof() {
    let timeout = tokio::time::timeout(Duration::from_secs(10), async {
        let mut receiver = AirPlayReceiver::new(ReceiverConfig { port: 0, ..Default::default() });
        let mut events = receiver.subscribe();
        receiver.start().await?;
        let port = loop {
            if let ReceiverEvent::Started { port, .. } = events.recv().await? {
                break port;
            }
        };
        let mut client = RaopSessionImpl::new_unencrypted_pcm("127.0.0.1", port);
        AirPlaySession::connect(&mut client).await?;
        let transport = client.negotiated_transport().expect("SETUP transport").clone();
        let timing = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        timing.connect(("127.0.0.1", transport.timing_port)).await?;

        let mut request = RaopTimingRequest::new().encode(73);
        request[24..32].copy_from_slice(&NtpTimestamp::now().encode());

        let entered_read = Arc::new(AtomicBool::new(false));
        let mut pcm = Vec::new();
        for frame in 0..35 {
            pcm.extend_from_slice(&tone_packet(frame));
        }
        pcm.extend_from_slice(&[0, 0, 0]);
        let source_bytes = pcm.len();
        let source = FragmentedTone { entered_read: Arc::clone(&entered_read), remaining: pcm, at: 0 };
        let mut pending = tokio::spawn(async move {
            let stats = client.stream_audio_source(source).await?;
            AirPlaySession::disconnect(&mut client).await?;
            Ok::<_, airplay2::AirPlayError>(stats)
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !entered_read.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        timing.send(&request).await?;
        let mut timing_buf = [0u8; 128];
        let mut timing_answers = 0;
        let mut frequencies = Vec::new();
        let stats = loop {
            tokio::select! {
                result = &mut pending => break result??,
                n = timing.recv(&mut timing_buf) => {
                    let response = RaopTimingResponse::decode(&timing_buf[..n?])?;
                    assert_ne!(response.reference_time.encode(), [0u8; 8]);
                    timing_answers += 1;
                }
                event = events.recv() => if let airplay2::receiver::ReceiverEvent::AudioData { samples, channels, .. } = event? {
                    assert_eq!(channels, 2);
                    frequencies.extend(samples);
                }
            }
        };
        assert!(entered_read.load(Ordering::Acquire));
        assert_eq!(timing_answers, 1);
        assert!(stats.eof);
        assert_eq!(stats.packets_sent, 36);
        assert_eq!(stats.bytes_read, source_bytes);
        assert!(tone_power(&frequencies, 0, 440.0) > 1_000_000.0, "decoded {:?}", &frequencies[..frequencies.len().min(16)]);
        assert!(tone_power(&frequencies, 1, 880.0) > 1_000_000.0);
        receiver.stop().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    }).await;
    timeout.expect("owned source integration timeout").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_error_propagates_without_endless_worker() {
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        port: 0,
        ..Default::default()
    });
    let mut events = receiver.subscribe();
    receiver.start().await.unwrap();
    let port = loop {
        if let ReceiverEvent::Started { port, .. } = events.recv().await.unwrap() {
            break port;
        }
    };
    let mut client = RaopSessionImpl::new_unencrypted_pcm("127.0.0.1", port);
    AirPlaySession::connect(&mut client).await.unwrap();
    let error = client.stream_audio_source(FailedSource).await.unwrap_err();
    assert!(error.to_string().contains("intentional source failure"));
    AirPlaySession::disconnect(&mut client).await.unwrap();
    receiver.stop().await.unwrap();
}

/// Sleeping a packet's length after each packet ran about 10% slow, which a
/// gen 1 `AirPort` Express played as bursts of sound with gaps between.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_source_is_sent_in_real_time() -> Result<(), Box<dyn std::error::Error>> {
    let mut receiver = AirPlayReceiver::new(ReceiverConfig {
        port: 0,
        ..Default::default()
    });
    let mut events = receiver.subscribe();
    receiver.start().await?;
    let port = loop {
        if let ReceiverEvent::Started { port, .. } = events.recv().await? {
            break port;
        }
    };
    let mut client = RaopSessionImpl::new_unencrypted_pcm("127.0.0.1", port);
    AirPlaySession::connect(&mut client).await?;
    let packets = 500;
    let source = FragmentedTone {
        entered_read: Arc::new(AtomicBool::new(true)),
        remaining: (0..packets).flat_map(tone_packet).collect(),
        at: 0,
    };
    let stats = client.stream_audio_source(source).await?;
    let audio = Duration::from_secs_f64(packets as f64 * 352.0 / 44_100.0);
    assert!(
        stats.elapsed > audio.mul_f64(0.95) && stats.elapsed < audio.mul_f64(1.05),
        "{audio:?} of audio took {:?}",
        stats.elapsed
    );
    AirPlaySession::disconnect(&mut client).await?;
    receiver.stop().await?;
    Ok(())
}
