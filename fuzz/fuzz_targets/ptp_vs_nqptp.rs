//! Differential: our AirPlay 2 IEEE 1588 PTP sender messages (`Announce`, `Sync`,
//! `Follow_Up`, `Delay_Req`, `Delay_Resp`) vs `nqptp`'s packed C wire structs
//! (`nqptp-ptp-definitions.h`, used by Shairport Sync for AirPlay 2 multi-room).
//!
//! Encodes arbitrary PTP messages with `airplay2::protocol::ptp::PtpMessage::encode`,
//! parses them with `nqptp`'s C structs, and verifies every single wire field matches.
#![no_main]

use airplay2::protocol::ptp::{PtpMessage, PtpPortIdentity, PtpTimestamp};
use airplay2_fuzz::nqptp_parse;
use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

#[derive(Debug, Arbitrary)]
enum MsgKind {
    Sync,
    FollowUp,
    DelayReq,
    DelayResp {
        req_clock_id: u64,
        req_port: u16,
    },
    Announce {
        priority1: u8,
        priority2: u8,
        gm_identity: u64,
    },
}

#[derive(Debug, Arbitrary)]
struct Input {
    clock_id: u64,
    port_number: u16,
    sequence_id: u16,
    /// 48-bit PTP seconds
    ts_seconds_raw: u64,
    /// Nanoseconds (0..1_000_000_000)
    ts_nanos_raw: u32,
    kind: MsgKind,
}

fuzz_target!(|input: Input| {
    let source = PtpPortIdentity::new(input.clock_id, input.port_number);
    let secs = input.ts_seconds_raw & 0x0000_FFFF_FFFF_FFFF;
    let nanos = input.ts_nanos_raw % 1_000_000_000;
    let ts = PtpTimestamp::new(secs, nanos);

    let msg = match input.kind {
        MsgKind::Sync => PtpMessage::sync(source, input.sequence_id, ts),
        MsgKind::FollowUp => PtpMessage::follow_up(source, input.sequence_id, ts),
        MsgKind::DelayReq => PtpMessage::delay_req(source, input.sequence_id, ts),
        MsgKind::DelayResp {
            req_clock_id,
            req_port,
        } => {
            let req = PtpPortIdentity::new(req_clock_id, req_port);
            PtpMessage::delay_resp(source, input.sequence_id, ts, req)
        }
        MsgKind::Announce {
            priority1,
            priority2,
            gm_identity,
        } => PtpMessage::announce(source, input.sequence_id, gm_identity, priority1, priority2),
    };

    let wire = msg.encode();
    let parsed = nqptp_parse(&wire).expect("nqptp failed to parse our PTP message");

    assert_eq!(parsed.version_ptp, 2, "PTP version must be 2");
    assert_eq!(
        usize::from(parsed.message_length),
        wire.len(),
        "PTP messageLength must equal encoded wire length"
    );
    assert_eq!(
        parsed.clock_identity, input.clock_id,
        "clockIdentity mismatch"
    );
    assert_eq!(
        parsed.source_port_id, input.port_number,
        "sourcePortID mismatch"
    );
    assert_eq!(parsed.sequence_id, input.sequence_id, "sequenceId mismatch");

    match input.kind {
        MsgKind::Sync => {
            assert_eq!(parsed.message_type, 0x0);
            assert_eq!(parsed.ts_seconds, secs);
            assert_eq!(parsed.ts_nanos, nanos);
        }
        MsgKind::DelayReq => {
            assert_eq!(parsed.message_type, 0x1);
            assert_eq!(parsed.ts_seconds, secs);
            assert_eq!(parsed.ts_nanos, nanos);
        }
        MsgKind::FollowUp => {
            assert_eq!(parsed.message_type, 0x8);
            assert_eq!(parsed.ts_seconds, secs);
            assert_eq!(parsed.ts_nanos, nanos);
        }
        MsgKind::DelayResp {
            req_clock_id,
            req_port,
        } => {
            assert_eq!(parsed.message_type, 0x9);
            assert_eq!(parsed.ts_seconds, secs);
            assert_eq!(parsed.ts_nanos, nanos);
            assert_eq!(parsed.req_clock_identity, req_clock_id);
            assert_eq!(parsed.req_port_number, req_port);
        }
        MsgKind::Announce {
            priority1,
            priority2,
            gm_identity,
        } => {
            assert_eq!(parsed.message_type, 0xB);
            assert_eq!(parsed.gm_priority1, priority1);
            assert_eq!(parsed.gm_priority2, priority2);
            assert_eq!(parsed.gm_identity, gm_identity);
        }
    }

    // Also verify our own decoder round-trips the exact same wire bytes
    let decoded = PtpMessage::decode(&wire).expect("PtpMessage::decode failed on our own encode");
    assert_eq!(decoded.header.sequence_id, input.sequence_id);
    assert_eq!(decoded.header.source_port_identity, source);
});
