//! Separate, loopback-only recovery controls for the replay runner. These do
//! not replace the sibling calibration fixture or contact physical hardware.
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;

use airplay2::receiver::control_receiver::{ControlEvent, ControlReceiver};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::timeout;

struct UdpControl {
    socket: UdpSocket,
    peer: SocketAddr,
    events: mpsc::Receiver<(ControlEvent, SocketAddr)>,
    task: tokio::task::JoinHandle<()>,
}

impl UdpControl {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let receiver = StdUdpSocket::bind("127.0.0.1:0")?;
        receiver.set_nonblocking(true)?;
        let peer = receiver.local_addr()?;
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        socket.connect(peer).await?;
        let (sender, events) = mpsc::channel(16);
        let task = tokio::spawn(async move {
            let socket = UdpSocket::from_std(receiver).expect("bounded test UDP socket");
            let server = ControlReceiver::new(Arc::new(socket), sender);
            let _ = server.run().await;
        });
        Ok(Self {
            socket,
            peer,
            events,
            task,
        })
    }

    async fn send(&mut self, request: &[u8]) -> Option<ControlEvent> {
        self.socket.send(request).await.expect("bounded UDP send");
        timeout(Duration::from_millis(150), self.events.recv())
            .await
            .ok()
            .flatten()
            .map(|(event, peer)| {
                assert_eq!(peer, self.socket.local_addr().expect("local peer"));
                event
            })
    }
}

impl Drop for UdpControl {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn request(event: Option<ControlEvent>, first: u16, count: u16) {
    match event {
        Some(ControlEvent::RetransmitRequest(value)) => {
            assert_eq!(value.first_seq, first);
            assert_eq!(value.count, count);
        }
        other => panic!("unexpected local request event: {other:?}"),
    }
}

#[tokio::test]
async fn exact_offsets_optional_16_and_rejected_old_12() -> Result<(), Box<dyn std::error::Error>> {
    let mut control = UdpControl::start().await?;
    request(
        control.send(&[0x80, 0xd5, 0, 1, 0x12, 0x34, 0, 16]).await,
        0x1234,
        16,
    );
    // Count is read from offset 6 for both allowed request lengths.
    request(control.send(&[0x80, 0xd5, 0, 2, 0, 51, 0, 1]).await, 51, 1);
    request(control.send(&[0x80, 0xd5, 0, 0, 0, 51, 0, 0]).await, 51, 0);
    assert!(
        control
            .send(&[0x80, 0xd5, 0, 2, 0, 0, 0, 0, 0, 51, 0, 1])
            .await
            .is_none()
    );
    let mut optional = [0x80, 0xd5, 0, 4, 0x12, 0x34, 0, 7, 0, 0, 0, 0, 0, 0, 0, 1];
    request(control.send(&optional).await, 0x1234, 7);
    optional[6..8].copy_from_slice(&0_u16.to_be_bytes());
    request(control.send(&optional).await, 0x1234, 0);
    optional[3] = 1;
    assert!(control.send(&optional).await.is_none());
    optional[3] = 4;
    optional[0] = 0;
    assert!(control.send(&optional).await.is_none());
    assert_eq!(control.peer.ip().to_string(), "127.0.0.1");
    Ok(())
}

#[tokio::test]
async fn full_original_only_and_failed_queries_are_not_promoted()
-> Result<(), Box<dyn std::error::Error>> {
    let mut control = UdpControl::start().await?;
    assert!(control.send(&[]).await.is_none());
    let mut original = vec![0x80, 0xe0, 0, 51, 0, 0, 1, 52, 0, 0, 0, 1];
    original.extend_from_slice(&[0x42; 64]);
    let mut full = vec![0x80, 0xd6, 0, 51];
    full.extend_from_slice(&original);
    match control.send(&full).await {
        Some(ControlEvent::RetransmitResponse(packet)) => assert_eq!(packet, original),
        other => panic!("full original was rejected: {other:?}"),
    }
    let suffix = [&full[..4], &full[8..]].concat();
    assert!(control.send(&suffix).await.is_none());
    let mut wrong_sequence = full.clone();
    wrong_sequence[3] = 52;
    assert!(control.send(&wrong_sequence).await.is_none());
    assert!(control.send(&suffix).await.is_none());
    Ok(())
}

#[test]
fn physical_input_is_separate_and_metrics_remain_unqualified() {
    let input: serde_json::Value = serde_json::from_str(include_str!(
        "captures/airport-express-gen1/airtunes-105.1/recovery-semantic-comparison.json"
    ))
    .expect("bounded sanitized comparison");
    assert_eq!(input["section"], "recovery-calibration");
    assert_eq!(input["qualification"]["qualified_surrogate"], false);
    assert_eq!(input["qualification"]["minimum_marker_correlation"], 0.95);
    let cases = input["cases"].as_array().expect("nine bounded cases");
    assert_eq!(cases.len(), 9);
    for case in cases {
        assert_eq!(case["input"]["audio_seconds"], 3);
        assert_eq!(case["physical"]["control"]["record_status"], 200);
        assert!(
            case["physical"]["control"]["timing_requests"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(
            case["physical"]["control"]["timing_requests"],
            case["physical"]["control"]["timing_responses"]
        );
        assert!(
            case["physical"]["audio"]["baseline_tone_pass"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(case["physical"]["audio"]["marker_observed"], false);
        assert_eq!(case["physical"]["audio"]["audio_success"], false);
        for channel in ["left_marker_correlation", "right_marker_correlation"] {
            assert!(case["physical"]["audio"][channel].as_f64().unwrap() < 0.95);
        }
        for value in case["physical"]["requests"].as_array().unwrap() {
            assert_eq!(value["datagram_len"], 8);
        }
    }
    let special = |name: &str| cases.iter().find(|case| case["case_id"] == name).unwrap();
    assert_eq!(
        special("recovery_gap_4_observe")["physical"]["requests"]
            .as_array()
            .unwrap()
            .len(),
        20
    );
    assert_eq!(
        special("recovery_gap_16_observe")["physical"]["requests"]
            .as_array()
            .unwrap()
            .len(),
        79
    );
    assert_eq!(
        special("recovery_gap_16_suffix_original")["physical"]["requests"]
            .as_array()
            .unwrap()
            .len(),
        16
    );
}
