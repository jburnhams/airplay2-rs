use super::*;
use crate::protocol::rtsp::StatusCode;
use crate::protocol::rtsp::server_codec::ResponseBuilder;

fn run(input: &[u8]) -> Decoded {
    decode(&mut input.to_vec())
}

fn request(input: &[u8]) -> RtspRequest {
    match run(input) {
        Decoded::Request(request) => request,
        other => panic!("not a request: {other:?}"),
    }
}

#[test]
fn accepts_what_the_device_accepts() {
    for input in [
        &b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n"[..],
        b"OPTIONS * RTSP/1.0\nCSeq: 1\n\n",
        b"options *\r\nCSeq:1\r\n\r\n",
        b"OPTIONS * FOO/9\r\ngarbage\r\nCSeq: 1\r\nCSeq: 2\r\n\r\n",
        b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: abc\r\n\r\n",
    ] {
        let request = request(input);
        assert_eq!(request.method, Method::Options);
        assert_eq!(request.headers.get("CSeq"), Some("1"));
    }
    assert!(matches!(
        run(b"FOO * RTSP/1.0\r\n\r\n"),
        Decoded::UnknownMethod(_)
    ));
}

#[test]
fn closes_or_waits_as_the_device_does() {
    for input in [
        &b"OPTIONS\r\n\r\n"[..],
        b"\r\n\r\n",
        b"OPTIONS * RTSP/1.0\r\nContent-Length: -1\r\n\r\n",
    ] {
        assert!(matches!(run(input), Decoded::Close), "{input:?}");
    }
    for input in [
        &b"OPTIONS * RTSP/1.0\rCSeq: 1\r\r"[..],
        b"OPTIONS * RTSP/1.0\r\nX: a\0b\r\n\r\n",
        b"OPTIONS * RTSP/1.0\r\nContent-Length: 99999999\r\n\r\n",
    ] {
        assert!(matches!(run(input), Decoded::Incomplete), "{input:?}");
    }
    let sized = |total: usize| {
        let head = "OPTIONS * RTSP/1.0\r\nX: ";
        format!("{head}{}\r\n\r\n", "a".repeat(total - head.len() - 4)).into_bytes()
    };
    assert!(matches!(run(&sized(4090)), Decoded::Request(_)));
    assert!(matches!(run(&sized(4100)), Decoded::Close));
}

#[test]
fn replies_use_the_device_header_order_and_values() {
    let setup = request(b"SETUP rtsp://x/1 RTSP/1.0\r\nCSeq: abc\r\n\r\n");
    let response = ResponseBuilder::ok()
        .cseq(0)
        .session("ignored")
        .header("Transport", "T")
        .build();
    assert_eq!(
        String::from_utf8(encode(&setup, &response, Some("R"))).unwrap(),
        "RTSP/1.0 200 OK\r\nTransport: T\r\nSession: 1\r\nAudio-Jack-Status: connected; \
         type=analog\r\nServer: AirTunes/105.1\r\nCSeq: abc\r\nApple-Response: R\r\n\r\n"
    );
    let refused = ResponseBuilder::error(StatusCode(456)).build();
    assert_eq!(
        String::from_utf8(encode(&setup, &refused, None)).unwrap(),
        "RTSP/1.0 456 Header Field Not Valid\r\nServer: AirTunes/105.1\r\nCSeq: abc\r\n\r\n"
    );
}

#[test]
fn challenge_must_be_sixteen_bytes() {
    let with = |value: &str| {
        request(format!("OPTIONS * RTSP/1.0\r\nApple-Challenge: {value}\r\n\r\n").as_bytes())
    };
    let ip = IpAddr::from([127, 0, 0, 1]);
    assert!(apple_response(&with(&"A".repeat(22)), ip, None, None).is_ok());
    for bad in ["AAAA", "!!!!", &"A".repeat(64)] {
        assert!(apple_response(&with(bad), ip, None, None).is_err(), "{bad}");
    }
}

#[test]
fn input_that_gets_no_reply_is_still_bounded() {
    for head in [
        "OPTIONS * RTSP/1.0\r\nX: a\0b\r\n\r\n",
        "OPTIONS * RTSP/1.0\r\nContent-Length: 99999999\r\n\r\n",
    ] {
        let mut input = head.as_bytes().to_vec();
        input.resize(MAX_BODY + 1, b'x');
        assert!(matches!(run(&input), Decoded::Close), "{head:?}");
    }
}
