//! Combined RTP receiver manager
//!
//! Manages all three UDP receive loops and coordinates
//! packet flow to the audio pipeline.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::net::UdpSocket;
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;

use super::control_receiver::{ControlEvent, ControlReceiver};
use super::rtp_receiver::{AudioPacket, RtpAudioReceiver};
use super::sequence_tracker::SequenceTracker;
use crate::receiver::session::StreamParameters;

/// Receiver manager configuration
#[derive(Debug, Clone)]
pub struct ReceiverConfig {
    /// Audio packet channel buffer size
    pub audio_buffer_size: usize,
    /// Control event channel buffer size
    pub control_buffer_size: usize,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            audio_buffer_size: 512,
            control_buffer_size: 64,
        }
    }
}

/// Manages all RTP receive operations
pub struct ReceiverManager {
    #[allow(dead_code, reason = "Reserved for future use")]
    config: ReceiverConfig,
    audio_rx: mpsc::Receiver<AudioPacket>,
    control_rx: mpsc::Receiver<(ControlEvent, std::net::SocketAddr)>,
    sequence_tracker: Arc<RwLock<SequenceTracker>>,
    handles: Vec<JoinHandle<()>>,
    control_socket: Arc<UdpSocket>,
    control_sender: Option<std::net::SocketAddr>,
    recent_packets: VecDeque<Vec<u8>>,
    decryptor: Option<crate::receiver::rtp_receiver::AudioDecryptor>,
}

pub(crate) enum ReceiverPacket {
    Audio(AudioPacket),
    Control(ControlEvent),
    Recovered(AudioPacket),
}

impl ReceiverManager {
    /// Start receivers on provided sockets
    #[must_use]
    pub fn start(
        audio_socket: &Arc<UdpSocket>,
        control_socket: &Arc<UdpSocket>,
        stream_params: &StreamParameters,
        config: ReceiverConfig,
    ) -> Self {
        let (audio_tx, audio_rx) = mpsc::channel(config.audio_buffer_size);
        let (control_tx, control_rx) = mpsc::channel(config.control_buffer_size);
        let sequence_tracker = Arc::new(RwLock::new(SequenceTracker::new()));

        // Start audio receiver
        let audio_receiver =
            RtpAudioReceiver::new(audio_socket.clone(), stream_params.clone(), audio_tx);

        let audio_handle = tokio::spawn(async move {
            if let Err(e) = audio_receiver.run().await {
                tracing::error!("Audio receiver error: {}", e);
            }
        });

        // Start control receiver
        let control_receiver = ControlReceiver::new(control_socket.clone(), control_tx);

        let control_handle = tokio::spawn(async move {
            if let Err(e) = control_receiver.run().await {
                tracing::error!("Control receiver error: {}", e);
            }
        });

        Self {
            config,
            audio_rx,
            control_rx,
            sequence_tracker,
            handles: vec![audio_handle, control_handle],
            control_socket: control_socket.clone(),
            control_sender: None,
            recent_packets: VecDeque::with_capacity(64),
            decryptor: if let (Some(key), Some(iv)) = (stream_params.aes_key, stream_params.aes_iv)
            {
                Some(crate::receiver::rtp_receiver::AudioDecryptor::new(key, iv))
            } else {
                None
            },
        }
    }

    /// Receive one audio or control event without independently borrowing both channels.
    pub(crate) async fn recv(&mut self) -> Option<ReceiverPacket> {
        tokio::select! {
            packet = self.audio_rx.recv() => {
                let packet = packet?;
                self.track_sequence(packet.sequence).await;
                self.remember_packet(&packet.wire_data);
                Some(ReceiverPacket::Audio(packet))
            }
            Some((event, peer)) = self.control_rx.recv() => {
                self.control_sender = Some(peer);
                if let ControlEvent::RetransmitResponse(packet) = &event {
                    if let Some(packet) = self.recovered_packet(packet) {
                        return Some(ReceiverPacket::Recovered(packet));
                    }
                }
                if let ControlEvent::RetransmitRequest(ref request) = event {
                    self.answer_retransmission(request).await;
                }
                Some(ReceiverPacket::Control(event))
            }
        }
    }

    async fn track_sequence(&self, sequence: u16) {
        let mut tracker = self.sequence_tracker.write().await;
        if let Some(gap) = tracker.record(sequence) {
            tracing::debug!(gap.start, gap.count, "RAOP packet loss detected");
        }
    }

    fn remember_packet(&mut self, data: &[u8]) {
        if data.len() < 12 {
            return;
        }
        self.recent_packets
            .retain(|cached| cached[2..4] != data[2..4]);
        self.recent_packets.push_back(data.to_vec());
        if self.recent_packets.len() > 64 {
            self.recent_packets.pop_front();
        }
    }

    async fn send_control(&self, packet: &[u8]) -> bool {
        let Some(peer) = self.control_sender else {
            return false;
        };
        match self.control_socket.send_to(packet, peer).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, "RAOP control output failed");
                false
            }
        }
    }

    /// Send requests here until the sender is heard from on the control port.
    pub(crate) fn expect_control_peer(&mut self, peer: std::net::SocketAddr) {
        self.control_sender = Some(peer);
    }

    pub(crate) async fn request_missing(&mut self, missing: &[(u16, u16)]) {
        tracing::debug!(
            ?missing,
            control_peer_present = self.control_sender.is_some(),
            "RAOP recovery requests"
        );
        for (first, count) in missing.iter().take(4) {
            // RAOP UDP control layout: RTP header (4), first missing sequence (2), count (2).
            // The earlier 12-byte form put zeroes in the fields interrogated by standard senders.
            let mut request = vec![0x80, 0xd5, 0, 1];
            request.extend_from_slice(&first.to_be_bytes());
            request.extend_from_slice(&count.to_be_bytes());
            let _ = self.send_control(&request).await;
        }
    }

    async fn answer_retransmission(&self, request: &super::control_receiver::RetransmitRequest) {
        for offset in 0..request.count.min(64) {
            let sequence = request.first_seq.wrapping_add(offset);
            let Some(packet) = self
                .recent_packets
                .iter()
                .find(|data| u16::from_be_bytes([data[2], data[3]]) == sequence)
            else {
                continue;
            };
            let mut response = vec![0x80, 0xd6, packet[2], packet[3]];
            response.extend_from_slice(packet);
            let _ = self.send_control(&response).await;
        }
    }

    fn recovered_packet(&self, data: &[u8]) -> Option<AudioPacket> {
        if data.len() < 12 {
            return None;
        }
        let sequence = u16::from_be_bytes([data[2], data[3]]);
        let timestamp = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let ssrc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
        let payload = &data[12..];
        let audio_data = match &self.decryptor {
            Some(decryptor) => decryptor.decrypt(payload).ok()?,
            None => payload.to_vec(),
        };
        Some(AudioPacket {
            sequence,
            timestamp,
            ssrc,
            audio_data,
            wire_data: data.to_vec(),
            received_at: std::time::Instant::now(),
        })
    }

    /// Receive next audio packet
    pub async fn recv_audio(&mut self) -> Option<AudioPacket> {
        let packet = self.audio_rx.recv().await?;

        // Track sequence
        let mut tracker = self.sequence_tracker.write().await;
        if let Some(gap) = tracker.record(packet.sequence) {
            tracing::debug!(
                "Packet loss detected: {} packets starting at seq {}",
                gap.count,
                gap.start
            );
        }

        Some(packet)
    }

    /// Receive next control event
    pub async fn recv_control(&mut self) -> Option<ControlEvent> {
        self.control_rx.recv().await.map(|(event, _)| event)
    }

    /// Get sequence tracker for statistics
    #[must_use]
    pub fn sequence_tracker(&self) -> Arc<RwLock<SequenceTracker>> {
        self.sequence_tracker.clone()
    }

    /// Stop all receivers
    pub fn stop(mut self) {
        for handle in self.handles.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for ReceiverManager {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}
