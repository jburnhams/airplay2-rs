use crate::protocol::rtp::packet::RtpDecodeError;
use crate::protocol::rtp::raop_timing::{RaopTimingRequest, RaopTimingResponse, TimingSync};
use crate::protocol::rtp::timing::NtpTimestamp;

fn ntp_from_micros(micros: u64) -> NtpTimestamp {
    let seconds = u32::try_from(micros / 1_000_000).unwrap();
    let micros_rem = micros % 1_000_000;
    let fraction = u32::try_from((micros_rem * (1_u64 << 32)) / 1_000_000).unwrap();
    NtpTimestamp { seconds, fraction }
}

#[test]
fn test_timing_request_encode() {
    let mut request = RaopTimingRequest::new();
    // Fix reference time for deterministic output
    request.reference_time = NtpTimestamp {
        seconds: 0x1234_5678,
        fraction: 0x9ABC_DEF0,
    };

    let encoded = request.encode(12345);

    assert_eq!(encoded.len(), 32);
    // RTP Header: 80 D2
    assert_eq!(encoded[0], 0x80);
    assert_eq!(encoded[1], 0xD2);
    // Sequence: 12345 = 0x3039
    assert_eq!(encoded[2], 0x30);
    assert_eq!(encoded[3], 0x39);
    // Timestamp: 0
    assert_eq!(encoded[4..8], [0, 0, 0, 0]);
    // Reference time
    let ref_bytes = request.reference_time.encode();
    assert_eq!(encoded[8..16], ref_bytes);
    // Receive time (0)
    assert_eq!(encoded[16..24], [0; 8]);
    // Send time (same as reference)
    assert_eq!(encoded[24..32], ref_bytes);
}

#[test]
fn test_timing_response_decode() {
    // Construct a mock response
    let ref_time = NtpTimestamp {
        seconds: 100,
        fraction: 0,
    };
    let recv_time = NtpTimestamp {
        seconds: 100,
        fraction: 0x8000_0000,
    }; // +0.5s
    let send_time = NtpTimestamp {
        seconds: 101,
        fraction: 0,
    }; // +1.0s

    let mut buf = Vec::new();
    // Response header (RTP v2, timing response, sequence 7)
    buf.extend_from_slice(&[0x80, 0xd3, 0, 7, 0, 0, 0, 0]);
    buf.extend_from_slice(&ref_time.encode());
    buf.extend_from_slice(&recv_time.encode());
    buf.extend_from_slice(&send_time.encode());

    let response = RaopTimingResponse::decode(&buf).expect("Decode failed");

    assert_eq!(response.reference_time.seconds, 100);
    assert_eq!(response.receive_time.fraction, 0x8000_0000);
    assert_eq!(response.send_time.seconds, 101);
}

#[test]
fn test_offset_calculation() {
    let t1 = NtpTimestamp {
        seconds: 100,
        fraction: 0,
    }; // 100.0
    let t2 = NtpTimestamp {
        seconds: 105,
        fraction: 0,
    }; // 105.0 (Client 100 -> Server 105, offset +5)
    let t3 = NtpTimestamp {
        seconds: 105,
        fraction: 0x8000_0000,
    }; // 105.5 (Server processing 0.5s)
    let t4 = NtpTimestamp {
        seconds: 101,
        fraction: 0,
    }; // 101.0 (RTT 1.0s total, 0.5s network)

    // Offset = ((t2 - t1) + (t3 - t4)) / 2
    // t2 - t1 = 5.0
    // t3 - t4 = 4.5
    // (5.0 + 4.5) / 2 = 4.75s = 4,750,000 us

    let response = RaopTimingResponse {
        reference_time: t1,
        receive_time: t2,
        send_time: t3,
    };

    let offset = response.calculate_offset(t4);
    assert_eq!(offset, 4_750_000);
}

#[test]
fn test_timing_sync_flow() {
    let mut sync = TimingSync::new();

    // 1. Create request
    let req_data = sync.create_request();
    // Extract sequence number from request to mock response
    let _seq = u16::from_be_bytes([req_data[2], req_data[3]]);

    // 2. Mock response. The request's on-wire reference is zero, but the
    // client uses the local departure timestamp taken immediately before the send.
    let offset_us = 1_000_000u32; // 1 second offset
    let reference = NtpTimestamp::decode(&req_data[8..16]);
    let local_departure = ntp_from_micros(100_000_000);
    assert_eq!(reference.encode(), [0u8; 8]);

    let server_recv = ntp_from_micros(local_departure.to_micros() + u64::from(offset_us));
    let server_send = server_recv; // Instant processing

    // Response construction
    let mut resp_data = Vec::new();
    // Header (RTP) - copy from request but change packet type/marker?
    // Actually decode skips header (8 bytes).
    resp_data.extend_from_slice(&[0x80, 0xD3, 0, 0, 0, 0, 0, 0]); // 8 bytes header (dummy)
    resp_data.extend_from_slice(&reference.encode());
    resp_data.extend_from_slice(&server_recv.encode());
    resp_data.extend_from_slice(&server_send.encode());

    // 3. Process response
    sync.process_response_with_timestamps(&resp_data, local_departure, local_departure)
        .expect("Process response");

    let calculated = sync.offset();
    // See comments in previous version for logic
    assert_eq!(calculated, i64::from(offset_us));
}

#[test]
fn test_timing_response_roles_and_payload_types() {
    let request = RaopTimingRequest {
        reference_time: NtpTimestamp {
            seconds: 42,
            fraction: 0,
        },
    }
    .encode(7);
    let receive = NtpTimestamp {
        seconds: 100,
        fraction: 0,
    };
    let send = NtpTimestamp {
        seconds: 101,
        fraction: 0,
    };
    let response = RaopTimingResponse::respond_to(&request, receive, send)
        .expect("request must have a valid response");

    assert_eq!(response[1], 0xd3);
    assert_eq!(&response[8..16], &request[24..32]);
    assert_eq!(&response[16..24], &receive.encode());
    assert_eq!(&response[24..32], &send.encode());
    let decoded = RaopTimingResponse::decode(&response).expect("valid reply");
    assert_eq!(decoded.receive_time.encode(), receive.encode());
    assert_eq!(decoded.send_time.encode(), send.encode());
}

#[test]
fn test_requests_are_not_accepted_as_responses() {
    let request = RaopTimingRequest::new().encode(7);
    assert!(matches!(
        RaopTimingResponse::decode(&request),
        Err(RtpDecodeError::UnknownPayloadType(0xd2))
    ));
}

#[test]
fn test_timestamp_conversion() {
    let sync = TimingSync::new();
    // Inject offset via reflection/internal mutation? No, public API only.
    // We can simulate a response that produces a known offset.
    // But without mocking time, it's hard to get exact offset.

    // However, we can test that local_to_remote and remote_to_local are inverse (approx)
    // regardless of the offset value (initially 0).

    let local = 1000;
    let remote = sync.local_to_remote(local);
    assert_eq!(remote, 1000); // Offset 0 initially

    let back = sync.remote_to_local(remote);
    assert_eq!(back, 1000);
}
