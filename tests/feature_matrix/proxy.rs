//! An AirPlay 1 path that loses audio packets: it relays the control
//! connection, points the sender's audio at itself and drops some of it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// Listen on the returned port, relaying to `receiver`. The counter says how
/// many audio packets were dropped.
pub async fn lossy(receiver: u16) -> std::io::Result<(u16, Arc<AtomicUsize>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let audio = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let dropped = Arc::new(AtomicUsize::new(0));
    let count = dropped.clone();
    tokio::spawn(async move {
        let Ok((client, _)) = listener.accept().await else {
            return;
        };
        let Ok(server) = TcpStream::connect(("127.0.0.1", receiver)).await else {
            return;
        };
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        tokio::spawn(async move {
            tokio::io::copy(&mut from_client, &mut to_server).await.ok();
        });
        // A read need not be a whole message, so only rewrite complete lines.
        let mut pending = Vec::new();
        let mut buffer = vec![0u8; 8192];
        while let Ok(length @ 1..) = from_server.read(&mut buffer).await {
            pending.extend_from_slice(&buffer[..length]);
            let Some(end) = pending.iter().rposition(|&byte| byte == b'\n') else {
                continue;
            };
            let rest = pending.split_off(end + 1);
            let mut reply = String::from_utf8_lossy(&pending).into_owned();
            pending = rest;
            let mut from = 0;
            while let Some(found) = reply[from..].find(";server_port=") {
                let start = from + found + ";server_port=".len();
                let digits = reply[start..]
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(reply.len() - start);
                let real: u16 = reply[start..start + digits].parse().unwrap_or_default();
                let proxied = audio.local_addr().map_or(0, |a| a.port()).to_string();
                reply.replace_range(start..start + digits, &proxied);
                tokio::spawn(relay(audio.clone(), real, count.clone()));
                from = start + proxied.len();
            }
            if to_client.write_all(reply.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    Ok((port, dropped))
}

/// Lose every twentieth packet, and two in a row now and then.
async fn relay(audio: Arc<UdpSocket>, real: u16, dropped: Arc<AtomicUsize>) {
    let mut buffer = [0u8; 4096];
    let mut index = 0usize;
    while let Ok((length, _)) = audio.recv_from(&mut buffer).await {
        index += 1;
        if index % 20 == 7 || index % 50 == 8 {
            dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        audio
            .send_to(&buffer[..length], ("127.0.0.1", real))
            .await
            .ok();
    }
}
