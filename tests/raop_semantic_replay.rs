//! Offline controls for the executable gen 1 semantic replay runner.
//!
//! `strict_options_probe_from_runner` is invoked directly by the Python runner
//! against a fresh local receiver. It is ignored during ordinary test discovery
//! because it requires explicit loopback target/public-key environment values.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::protocol::raop::{RaopRtspSession, decode_challenge, generate_response_unprefixed};
use airplay2::protocol::rtsp::{Method, RtspCodec, RtspResponse};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const LOCAL_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 1];

async fn receive_response(
    stream: &mut TcpStream,
    codec: &mut RtspCodec,
) -> Result<RtspResponse, Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(response) = codec.decode()? {
                return Ok::<RtspResponse, Box<dyn std::error::Error>>(response);
            }
            let mut bytes = [0u8; 4096];
            let count = stream.read(&mut bytes).await?;
            if count == 0 {
                return Err("OPTIONS peer closed before a complete response".into());
            }
            codec.feed(&bytes[..count])?;
        }
    })
    .await?
}

async fn options_round_trip(
    session: &mut RaopRtspSession,
    target: SocketAddr,
) -> Result<RtspResponse, Box<dyn std::error::Error>> {
    let mut stream =
        tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(target)).await??;
    let request = session.options_request();
    stream.write_all(&request.encode()).await?;
    let response = receive_response(&mut stream, &mut RtspCodec::new()).await?;
    stream.shutdown().await?;
    Ok(response)
}

#[tokio::test]
#[ignore = "the replay runner supplies an ephemeral loopback receiver and public key"]
async fn strict_options_probe_from_runner() {
    let target: SocketAddr = std::env::var("AIRPLAY2_REPLAY_STRICT_TARGET")
        .expect("runner supplies a loopback target")
        .parse()
        .expect("valid loopback socket address");
    assert!(target.ip().is_loopback(), "strict replay is loopback only");
    assert_eq!(
        std::env::var("AIRPLAY2_REPLAY_EXPECTED_MAC").as_deref(),
        Ok("02:00:00:00:00:01")
    );
    let public_key_path = std::env::var("AIRPLAY2_REPLAY_PUBLIC_KEY")
        .expect("runner supplies only the fresh matching public key");
    let pem = std::fs::read_to_string(public_key_path).expect("readable receiver public key");
    let public_key = <rsa::RsaPublicKey as rsa::pkcs8::DecodePublicKey>::from_public_key_pem(&pem)
        .expect("valid receiver public key");
    let mut session = RaopRtspSession::new(&target.ip().to_string(), target.port())
        .with_rsa_public_key(public_key)
        .with_expected_server_mac(LOCAL_MAC);
    let response = options_round_trip(&mut session, target)
        .await
        .expect("real local OPTIONS exchange");
    assert_eq!(response.status.as_u16(), 200);
    session
        .process_response(Method::Options, &response)
        .expect("matching local Apple-Response must verify; no fallback is permitted");
    println!("strict_options_probe=verified");
}

#[derive(Clone, Copy)]
enum ResponseBehavior {
    Correct,
    Missing,
    WrongKey,
}

fn request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .split("\r\n")
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

async fn read_options_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut request = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).await?;
            if count == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "client closed before OPTIONS headers",
                ));
            }
            request.extend_from_slice(&buffer[..count]);
            if request.len() > 16_384 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "OPTIONS headers exceeded test bound",
                ));
            }
        }
        Ok(())
    })
    .await??;
    String::from_utf8(request)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

async fn response_peer(
    listener: TcpListener,
    receiver_key: RaopRsaPrivateKey,
    wrong_key: RaopRsaPrivateKey,
    behavior: ResponseBehavior,
) {
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
        .await
        .expect("accepted OPTIONS before timeout")
        .expect("loopback accept");
    let request = read_options_request(&mut stream)
        .await
        .expect("bounded OPTIONS request");
    let challenge_header = request_header(&request, "Apple-Challenge").expect("sent challenge");
    let challenge = decode_challenge(challenge_header).expect("valid challenge");
    let cseq = request_header(&request, "CSeq").expect("request CSeq");
    let apple_response = match behavior {
        ResponseBehavior::Correct => Some(
            generate_response_unprefixed(
                &receiver_key,
                &challenge,
                &IpAddr::V4(Ipv4Addr::LOCALHOST),
                &LOCAL_MAC,
            )
            .expect("fresh correct signature"),
        ),
        ResponseBehavior::WrongKey => Some(
            generate_response_unprefixed(
                &wrong_key,
                &challenge,
                &IpAddr::V4(Ipv4Addr::LOCALHOST),
                &LOCAL_MAC,
            )
            .expect("fresh wrong signature"),
        ),
        ResponseBehavior::Missing => None,
    };
    let mut response = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n");
    if let Some(signature) = apple_response {
        response.push_str(&format!("Apple-Response: {signature}\r\n"));
    }
    response.push_str("\r\n");
    stream
        .write_all(response.as_bytes())
        .await
        .expect("write OPTIONS response");
}

#[tokio::test]
async fn strict_options_rejects_missing_and_wrong_apple_response() {
    for behavior in [
        ResponseBehavior::Correct,
        ResponseBehavior::Missing,
        ResponseBehavior::WrongKey,
    ] {
        let receiver_key = RaopRsaPrivateKey::generate().expect("fresh receiver key");
        let wrong_key = RaopRsaPrivateKey::generate().expect("fresh wrong key");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback OPTIONS peer");
        let target = listener.local_addr().expect("local OPTIONS address");
        let server = tokio::spawn(response_peer(
            listener,
            receiver_key.clone(),
            wrong_key,
            behavior,
        ));
        let mut session = RaopRtspSession::new("127.0.0.1", target.port())
            .with_rsa_public_key(receiver_key.public_key())
            .with_expected_server_mac(LOCAL_MAC);
        let response = options_round_trip(&mut session, target)
            .await
            .expect("simulated peer OPTIONS exchange");
        let result = session.process_response(Method::Options, &response);
        match behavior {
            ResponseBehavior::Correct => result.expect("correct signature verifies"),
            ResponseBehavior::Missing => {
                let error = result.expect_err("missing signature must not fall back");
                assert!(error.contains("required Apple-Response"), "{error}");
            }
            ResponseBehavior::WrongKey => {
                let error = result.expect_err("wrong signature must not fall back");
                assert!(error.contains("verification failed"), "{error}");
            }
        }
        server.await.expect("response peer task completed");
    }
}

#[test]
fn python_runner_offline_self_test_and_help() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("tools/raop_semantic_replay.py");
    for arguments in [vec!["--help"], vec!["--self-test"]] {
        let output = std::process::Command::new("python3")
            .arg(&script)
            .args(arguments)
            .current_dir(&root)
            .env("RAOP_TRACE_RTSP", "0")
            .output()
            .expect("execute Python replay control");
        assert!(
            output.status.success(),
            "Python control failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
