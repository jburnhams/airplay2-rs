use std::time::Duration;

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_deadline_stops_a_peer_that_does_not_read() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let address = listener.local_addr().expect("listener address");
    let mut client = TcpStream::connect(address).await.expect("loopback connect");
    let (_unread_server, _) = listener.accept().await.expect("accepted client");
    let body = vec![0x55; 16 * 1024 * 1024];
    let timeout_result = tokio::time::timeout(Duration::from_secs(2), async {
        let error = write_all_deadline(&mut client, &body, Duration::from_millis(25))
            .await
            .expect_err("non-reading peer must cause a write deadline");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    })
    .await;
    assert!(timeout_result.is_ok(), "write timeout did not fire");
}
