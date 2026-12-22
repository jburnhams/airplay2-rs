#![cfg(not(windows))]

use std::time::Duration;

use super::*;

// Windows loopback autotunes buffers past any explicit size, so a bounded write
// to a non-reading peer cannot be forced to block there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_deadline_stops_a_peer_that_does_not_read() {
    // Small kernel buffers keep this deterministic: Windows and macOS autotune
    // loopback buffers large enough to swallow a 16 MiB write otherwise.
    let server_socket = tokio::net::TcpSocket::new_v4().expect("server socket");
    server_socket
        .set_recv_buffer_size(4096)
        .expect("small receive buffer");
    server_socket
        .bind("127.0.0.1:0".parse().expect("loopback address"))
        .expect("bind loopback");
    let listener = server_socket.listen(1).expect("loopback listener");
    let address = listener.local_addr().expect("listener address");
    let client_socket = tokio::net::TcpSocket::new_v4().expect("client socket");
    client_socket
        .set_send_buffer_size(4096)
        .expect("small send buffer");
    let mut client = client_socket
        .connect(address)
        .await
        .expect("loopback connect");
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
