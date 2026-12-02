//! Live differential oracle & stateful fuzzer: sends identical RTSP / HTTP / plist
//! probes and seeded random command sequences to BOTH a physical Apple
//! `AirPort10,115` (`bedroom`, e.g. `192.168.0.130:7000`) and our in-process
//! `AirPlay2Receiver` running in `DeviceProfile::AirPortExpressGen2` mode,
//! reporting any wire divergence.
//!
//! Usage:
//!   cargo run --example diff_bedroom -- 192.168.0.130:7000
//!   cargo run --example diff_bedroom -- 192.168.0.130:7000 --fuzz 40 --seed 42

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use airplay2::net::secure::HapSecureSession;
use airplay2::protocol::pairing::setup::PairSetup;
use airplay2::protocol::plist::{PlistValue, decode as plist_decode, encode as plist_encode};
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type ProbeStep<'a> = (
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Vec<(&'a str, &'a str)>,
    Vec<u8>,
);

type FuzzStep<'a> = (
    String,
    &'a str,
    &'a str,
    Option<&'a str>,
    Vec<(&'a str, &'a str)>,
    Vec<u8>,
);

#[derive(Debug)]
struct ProbeResponse {
    status_line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// Simple deterministic PRNG for reproducible stateful differential fuzzing.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Bounded by small upper limit"
        )]
        let idx = (self.next_u64() as usize) % upper;
        idx
    }
}

async fn send_probe(
    addr: &str,
    raw_req: &[u8],
) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw_req).await?;
    read_plain_response(&mut stream).await
}

fn plist_type_tag(v: &PlistValue) -> &'static str {
    match v {
        PlistValue::Boolean(_) => "bool",
        PlistValue::Integer(_) | PlistValue::UnsignedInteger(_) => "int",
        PlistValue::Real(_) => "real",
        PlistValue::String(_) => "str",
        PlistValue::Data(_) => "data",
        PlistValue::Array(_) => "array",
        PlistValue::Dictionary(_) => "dict",
        PlistValue::Date(_) => "date",
        PlistValue::Uid(_) => "uid",
    }
}

fn compare_responses(
    name: &str,
    real: &ProbeResponse,
    emu: &ProbeResponse,
    check_headers: &[&str],
    verbose_plist: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut ok = true;
    if real.status_line != emu.status_line {
        println!(
            "DIFF [{name}] status: real={:?} vs emu={:?}",
            real.status_line, emu.status_line
        );
        ok = false;
    }
    for hdr in check_headers {
        if real.headers.get(*hdr) != emu.headers.get(*hdr) {
            println!(
                "DIFF [{name}] header {hdr}: real={:?} vs emu={:?}",
                real.headers.get(*hdr),
                emu.headers.get(*hdr)
            );
            ok = false;
        }
    }
    if real.body.starts_with(b"bplist00") {
        let rp = plist_decode(&real.body)?;
        if verbose_plist {
            println!("  [real {name} full plist]: {rp:?}");
        }
        if emu.body.starts_with(b"bplist00") {
            let ep = plist_decode(&emu.body)?;
            if let (Some(rd), Some(ed)) = (rp.as_dict(), ep.as_dict()) {
                let rk: BTreeSet<&String> = rd.keys().collect();
                let ek: BTreeSet<&String> = ed.keys().collect();
                if rk != ek {
                    println!(
                        "DIFF [{name}] plist keys: real-emu={:?}, emu-real={:?}",
                        &rk - &ek,
                        &ek - &rk
                    );
                    ok = false;
                }
                for k in &rk {
                    if let (Some(rv), Some(ev)) = (rd.get(*k), ed.get(*k)) {
                        if plist_type_tag(rv) != plist_type_tag(ev) {
                            println!(
                                "DIFF [{name}] plist key {k} type: real={} vs emu={}",
                                plist_type_tag(rv),
                                plist_type_tag(ev)
                            );
                            ok = false;
                        }
                    }
                }
            }
        } else {
            println!(
                "DIFF [{name}] real returned bplist ({} bytes): {rp:?}, emu returned {} bytes",
                real.body.len(),
                emu.body.len()
            );
            ok = false;
        }
    } else if emu.body.starts_with(b"bplist00") {
        println!(
            "DIFF [{name}] real returned non-bplist ({} bytes), emu returned bplist ({} bytes)",
            real.body.len(),
            emu.body.len()
        );
        ok = false;
    } else if real.body != emu.body {
        println!(
            "DIFF [{name}] body: real={:?} vs emu={:?}",
            String::from_utf8_lossy(&real.body),
            String::from_utf8_lossy(&emu.body)
        );
        ok = false;
    }

    if ok {
        println!("MATCH [{name}]: {}", emu.status_line);
    }
    Ok(ok)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut real_addr = "192.168.0.130:7000".to_string();
    let mut fuzz_steps: usize = 0;
    let mut seed: u64 = 0x5EED_CAFE_1234_5678;
    let mut seed_count: usize = 1;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fuzz" => {
                fuzz_steps = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(30);
                i += 2;
            }
            "--seed" => {
                seed = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(seed);
                i += 2;
            }
            "--seeds" => {
                seed_count = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(3);
                i += 2;
            }
            other if !other.starts_with("--") => {
                real_addr = other.to_string();
                i += 1;
            }
            _ => i += 1,
        }
    }

    // 1. Unauthenticated probes
    let mut receiver = start_emu().await?;
    let emu_addr = format!("127.0.0.1:{}", receiver.local_port());

    let probes: &[(&str, &[u8])] = &[
        (
            "OPTIONS *",
            b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "GET /info",
            b"GET /info RTSP/1.0\r\nCSeq: 2\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "GET /unknown",
            b"GET /unknown RTSP/1.0\r\nCSeq: 3\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "POST /feedback (unauth)",
            b"POST /feedback RTSP/1.0\r\nCSeq: 4\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "SETUP (unauth)",
            b"SETUP rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 5\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "RECORD (unauth)",
            b"RECORD rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 6\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "FLUSH (unauth)",
            b"FLUSH rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 7\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "SETRATEANCHORTIME (unauth)",
            b"SETRATEANCHORTIME rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 8\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "PAUSE (unauth)",
            b"PAUSE rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 9\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "TEARDOWN (unauth)",
            b"TEARDOWN rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 10\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "GET_PARAMETER (unauth)",
            b"GET_PARAMETER rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 11\r\nUser-Agent: AirPlay/540.31\r\nContent-Type: text/parameters\r\nContent-Length: 8\r\n\r\nvolume\r\n",
        ),
        (
            "SET_PARAMETER (unauth)",
            b"SET_PARAMETER rtsp://127.0.0.1/123 RTSP/1.0\r\nCSeq: 12\r\nUser-Agent: AirPlay/540.31\r\nContent-Type: text/parameters\r\nContent-Length: 20\r\n\r\nvolume: -15.000000\r\n",
        ),
        (
            "POST /pair-setup (no HKP)",
            b"POST /pair-setup HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: 0\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
        (
            "POST /pair-verify (unauth)",
            b"POST /pair-verify HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Apple-HKP: 4\r\nContent-Type: application/octet-stream\r\nContent-Length: 0\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
        ),
    ];

    let mut total_divs = 0usize;
    println!("--- Unauthenticated Differential Probes ---");
    for (name, req) in probes {
        let real = send_probe(&real_addr, req).await?;
        let emu = send_probe(&emu_addr, req).await?;
        if !compare_responses(
            name,
            &real,
            &emu,
            &["server", "public", "content-type"],
            false,
        )? {
            total_divs += 1;
        }
    }
    receiver.stop().await?;

    // 2. Authenticated PTP + Buffered (type=103) + Metadata/Artwork/Control/Error probes
    let mut receiver2 = start_emu().await?;
    let emu_addr2 = format!("127.0.0.1:{}", receiver2.local_port());
    println!("\n--- Authenticated HAP-Encrypted PTP/Buffered + Stateful Probes ---");
    total_divs += run_authenticated_ptp_diff(&real_addr, &emu_addr2).await?;
    receiver2.stop().await?;

    // 3. Authenticated NTP + Realtime UDP (type=96) + Stream-only TEARDOWN probes
    let mut receiver3 = start_emu().await?;
    let emu_addr3 = format!("127.0.0.1:{}", receiver3.local_port());
    println!("\n--- Authenticated HAP-Encrypted NTP/Realtime (type=96) Probes ---");
    total_divs += run_authenticated_ntp_diff(&real_addr, &emu_addr3).await?;
    receiver3.stop().await?;

    // 4. Optional seeded stateful differential fuzzing (supports --seeds N)
    if fuzz_steps > 0 {
        for s_idx in 0..seed_count {
            let cur_seed = seed.wrapping_add((s_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut receiver4 = start_emu().await?;
            let emu_addr4 = format!("127.0.0.1:{}", receiver4.local_port());
            println!(
                "\n--- Seeded Stateful Differential Fuzzing [run {}/{seed_count}] ({fuzz_steps} \
                 steps, seed={cur_seed}) ---",
                s_idx + 1
            );
            total_divs += run_stateful_fuzz(&real_addr, &emu_addr4, fuzz_steps, cur_seed).await?;
            receiver4.stop().await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    println!("\nTotal divergences: {total_divs}");
    if total_divs > 0 {
        std::process::exit(1);
    }
    Ok(())
}

async fn start_emu() -> Result<AirPlay2Receiver, Box<dyn std::error::Error>> {
    let rx_cfg = Ap2Config::airport_express_gen2("bedroom")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    receiver.start().await?;
    Ok(receiver)
}

struct EncryptedPeer {
    label: String,
    stream: TcpStream,
    hap: HapSecureSession,
    raw_buf: Vec<u8>,
    plain_buf: Vec<u8>,
}

impl EncryptedPeer {
    async fn connect_and_pair(addr: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        let mut pairing = PairSetup::new();
        pairing.set_transient(true);
        pairing.set_pin("3939");

        let m1 = pairing.start()?;
        let req1 = format!(
            "POST /pair-setup HTTP/1.1\r\nHost: {addr}\r\nX-Apple-HKP: 4\r\nContent-Type: \
             application/octet-stream\r\nContent-Length: {}\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
            m1.len()
        );
        stream.write_all(req1.as_bytes()).await?;
        stream.write_all(&m1).await?;
        let m2_resp = read_plain_response(&mut stream).await?;
        if !m2_resp.status_line.contains("200") {
            return Err(format!("M2 failed on {addr}: {}", m2_resp.status_line).into());
        }

        let airplay2::protocol::pairing::PairingStepResult::SendData(m3) =
            pairing.process_m2(&m2_resp.body)?
        else {
            return Err("Expected SendData(m3)".into());
        };
        let req3 = format!(
            "POST /pair-setup HTTP/1.1\r\nHost: {addr}\r\nX-Apple-HKP: 4\r\nContent-Type: \
             application/octet-stream\r\nContent-Length: {}\r\nUser-Agent: AirPlay/540.31\r\n\r\n",
            m3.len()
        );
        stream.write_all(req3.as_bytes()).await?;
        stream.write_all(&m3).await?;
        let m4_resp = read_plain_response(&mut stream).await?;
        if !m4_resp.status_line.contains("200") {
            return Err(format!("M4 failed on {addr}: {}", m4_resp.status_line).into());
        }

        let airplay2::protocol::pairing::PairingStepResult::Complete(keys) =
            pairing.process_m4(&m4_resp.body)?
        else {
            return Err("Expected Complete(keys)".into());
        };
        let hap = HapSecureSession::new(&keys.encrypt_key, &keys.decrypt_key);
        Ok(Self {
            label: addr.to_string(),
            stream,
            hap,
            raw_buf: Vec::new(),
            plain_buf: Vec::new(),
        })
    }

    async fn send_rtsp(
        &mut self,
        method: &str,
        uri: &str,
        cseq: u32,
        content_type: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: \
             AirPlay/540.31\r\nX-Apple-Session-ID: 1111222233334444\r\n"
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        req.push_str("\r\n");
        let mut plain = req.into_bytes();
        plain.extend_from_slice(body);
        let enc = self.hap.encrypt(&plain)?;
        self.stream.write_all(&enc).await?;

        let mut tmp = [0u8; 4096];
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some((resp, consumed)) = try_parse_response(&self.plain_buf) {
                    self.plain_buf.drain(..consumed);
                    return Ok(resp);
                }
                let n = self.stream.read(&mut tmp).await?;
                if n == 0 {
                    return Err("EOF reading encrypted response".into());
                }
                self.raw_buf.extend_from_slice(&tmp[..n]);
                loop {
                    if self.raw_buf.len() < 2 {
                        break;
                    }
                    let blen = u16::from_le_bytes([self.raw_buf[0], self.raw_buf[1]]) as usize;
                    let total = 2 + blen + 16;
                    if self.raw_buf.len() < total {
                        break;
                    }
                    let (dec, _) = self.hap.decrypt_block(&self.raw_buf[..total])?;
                    self.plain_buf.extend_from_slice(&dec);
                    self.raw_buf.drain(..total);
                }
            }
        })
        .await
        .map_err(|_| -> Box<dyn std::error::Error> {
            format!(
                "Timed out reading encrypted response from {} for {method} {uri}",
                self.label
            )
            .into()
        })?
    }
}

async fn read_plain_response(
    stream: &mut TcpStream,
) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err("EOF reading plain response".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some((resp, _)) = try_parse_response(&buf) {
                return Ok(resp);
            }
        }
    })
    .await
    .map_err(|_| -> Box<dyn std::error::Error> { "Timed out reading plain response".into() })?
}

fn try_parse_response(buf: &[u8]) -> Option<(ProbeResponse, usize)> {
    let hdr_end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let total = hdr_end + 4 + content_len;
    if buf.len() < total {
        return None;
    }
    Some((
        ProbeResponse {
            status_line,
            headers,
            body: buf[hdr_end + 4..total].to_vec(),
        },
        total,
    ))
}

fn build_setup1_body(
    timing_protocol: &str,
    ntp_timing_port: Option<u16>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut d = HashMap::new();
    d.insert(
        "timingProtocol".to_string(),
        PlistValue::String(timing_protocol.to_string()),
    );
    if let Some(port) = ntp_timing_port {
        d.insert(
            "timingPort".to_string(),
            PlistValue::Integer(i64::from(port)),
        );
    }
    d.insert(
        "groupUUID".to_string(),
        PlistValue::String("D67B1696-8D3A-A6CF-9ACF-03C837DC68FD".to_string()),
    );
    d.insert(
        "deviceID".to_string(),
        PlistValue::String("AA:BB:CC:DD:EE:FF".into()),
    );
    d.insert(
        "macAddress".to_string(),
        PlistValue::String("AA:BB:CC:DD:EE:FF".into()),
    );
    d.insert("isAudioReceiver".to_string(), PlistValue::Boolean(false));
    d.insert("ekey".to_string(), PlistValue::Data(vec![0x42u8; 32]));
    d.insert("eiv".to_string(), PlistValue::Data(vec![0x11u8; 16]));
    d.insert("et".to_string(), PlistValue::Integer(4));
    d.insert("name".to_string(), PlistValue::String("diff-probe".into()));
    Ok(plist_encode(&PlistValue::Dictionary(d))?)
}

fn build_setup2_body(stream_type: i64) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut s = HashMap::new();
    s.insert("type".to_string(), PlistValue::Integer(stream_type));
    s.insert("ct".to_string(), PlistValue::Integer(2));
    s.insert("audioFormat".to_string(), PlistValue::Integer(1 << 18));
    s.insert(
        "audioMode".to_string(),
        PlistValue::String("default".into()),
    );
    s.insert(
        "controlPort".to_string(),
        PlistValue::Integer(if stream_type == 96 { 5001 } else { 0 }),
    );
    s.insert("isMedia".to_string(), PlistValue::Boolean(true));
    s.insert("spf".to_string(), PlistValue::Integer(352));
    s.insert("sr".to_string(), PlistValue::Integer(44100));
    s.insert("shk".to_string(), PlistValue::Data(vec![0x42u8; 32]));
    s.insert(
        "supportsDynamicStreamID".to_string(),
        PlistValue::Boolean(false),
    );
    s.insert("streamConnectionID".to_string(), PlistValue::Integer(12345));
    if stream_type == 96 {
        s.insert("latencyMin".to_string(), PlistValue::Integer(11025));
        s.insert("latencyMax".to_string(), PlistValue::Integer(88200));
    }
    let mut d = HashMap::new();
    d.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(s)]),
    );
    Ok(plist_encode(&PlistValue::Dictionary(d))?)
}

fn build_dmap_metadata(title: &str, artist: &str) -> Vec<u8> {
    let mut inner = Vec::new();
    for (tag, val) in [(b"minm", title.as_bytes()), (b"asar", artist.as_bytes())] {
        inner.extend_from_slice(tag);
        #[allow(clippy::cast_possible_truncation, reason = "Short test string")]
        let len = val.len() as u32;
        inner.extend_from_slice(&len.to_be_bytes());
        inner.extend_from_slice(val);
    }
    let mut out = Vec::with_capacity(8 + inner.len());
    out.extend_from_slice(b"mlit");
    #[allow(clippy::cast_possible_truncation, reason = "Short DMAP payload")]
    let total_len = inner.len() as u32;
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&inner);
    out
}

async fn maybe_connect_event_port(
    peer_addr: &str,
    resp: &ProbeResponse,
    event_conns: &mut Vec<TcpStream>,
) {
    if let Ok(PlistValue::Dictionary(d)) = plist_decode(&resp.body) {
        if let Some(ep) = d.get("eventPort").and_then(|v| match v {
            PlistValue::Integer(i) => u16::try_from(*i).ok(),
            PlistValue::UnsignedInteger(u) => u16::try_from(*u).ok(),
            _ => None,
        }) {
            if ep > 0 {
                let host = peer_addr.split(':').next().unwrap_or("127.0.0.1");
                if let Ok(s) = TcpStream::connect(format!("{host}:{ep}")).await {
                    event_conns.push(s);
                }
            }
        }
    }
}

async fn run_authenticated_ptp_diff(
    real_addr: &str,
    emu_addr: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut real = EncryptedPeer::connect_and_pair(real_addr).await?;
    let mut emu = EncryptedPeer::connect_and_pair(emu_addr).await?;
    println!("Paired both physical {real_addr} and emulated {emu_addr} via SRP-6a + HAP!");

    let setup1_body = build_setup1_body("PTP", None)?;
    let setup2_body = build_setup2_body(103)?;

    let mut srat_float = HashMap::new();
    srat_float.insert("rate".to_string(), PlistValue::Real(0.0));
    let srat_float_body = plist_encode(&PlistValue::Dictionary(srat_float))?;

    let mut srat_int = HashMap::new();
    srat_int.insert("rate".to_string(), PlistValue::Integer(0));
    srat_int.insert("rtpTime".to_string(), PlistValue::Integer(0));
    srat_int.insert("networkTimeSecs".to_string(), PlistValue::Integer(0));
    srat_int.insert("networkTimeFrac".to_string(), PlistValue::Integer(0));
    srat_int.insert("networkTimeFlags".to_string(), PlistValue::Integer(0));
    srat_int.insert("networkTimeTimelineID".to_string(), PlistValue::Integer(1));
    let srat_int_body = plist_encode(&PlistValue::Dictionary(srat_int))?;

    let mut flush_buf = HashMap::new();
    flush_buf.insert("flushFromSeq".to_string(), PlistValue::Integer(0));
    flush_buf.insert("flushFromTS".to_string(), PlistValue::Integer(0));
    flush_buf.insert("flushUntilSeq".to_string(), PlistValue::Integer(10));
    flush_buf.insert("flushUntilTS".to_string(), PlistValue::Integer(3520));
    let flush_buf_body = plist_encode(&PlistValue::Dictionary(flush_buf))?;

    let dmap_body = build_dmap_metadata("Diff Track", "AirPlay2-RS");
    let jpeg_body = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];

    let mut cmd_pause = HashMap::new();
    cmd_pause.insert("type".to_string(), PlistValue::String("pause".into()));
    let cmd_pause_body = plist_encode(&PlistValue::Dictionary(cmd_pause))?;

    let empty_dict_body = plist_encode(&PlistValue::Dictionary(HashMap::new()))?;

    let mut empty_streams = HashMap::new();
    empty_streams.insert("streams".to_string(), PlistValue::Array(vec![]));
    let empty_streams_body = plist_encode(&PlistValue::Dictionary(empty_streams))?;

    let mut bad_type_stream = HashMap::new();
    bad_type_stream.insert("type".to_string(), PlistValue::Integer(999));
    let mut bad_type_dict = HashMap::new();
    bad_type_dict.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(bad_type_stream)]),
    );
    let bad_type_body = plist_encode(&PlistValue::Dictionary(bad_type_dict))?;

    let steps: Vec<ProbeStep<'_>> = vec![
        (
            "GET /info (encrypted)",
            "GET",
            "/info",
            None,
            vec![],
            vec![],
        ),
        (
            "OPTIONS * (encrypted)",
            "OPTIONS",
            "*",
            None,
            vec![],
            vec![],
        ),
        (
            "GET /unknown (encrypted)",
            "GET",
            "/unknown",
            None,
            vec![],
            vec![],
        ),
        (
            "POST /feedback (encrypted)",
            "POST",
            "/feedback",
            None,
            vec![],
            vec![],
        ),
        (
            "PAUSE (pre-SETUP)",
            "PAUSE",
            "/1111222233334444",
            None,
            vec![],
            vec![],
        ),
        (
            "FLUSH (pre-SETUP, with RTP-Info)",
            "FLUSH",
            "/1111222233334444",
            None,
            vec![("RTP-Info", "seq=1;rtptime=0")],
            vec![],
        ),
        (
            "SETRATEANCHORTIME (pre-SETUP)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            srat_float_body.clone(),
        ),
        (
            "GET_PARAMETER volume (pre-SETUP)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER volume (pre-SETUP)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: -15.000000\r\n".to_vec(),
        ),
        (
            "SETUP Step 1 (corrupt plist)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            b"not-a-bplist".to_vec(),
        ),
        (
            "SETUP Step 1 (PTP)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            setup1_body,
        ),
        (
            "GET_PARAMETER volume (initial post-Step1)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume\r\n".to_vec(),
        ),
        (
            "GET_PARAMETER unknown key",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"unknown_key\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER invalid volume",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: notanumber\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER unknown key",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"unknown_key: 123\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER volume +10 (clamp test)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: 10.000000\r\n".to_vec(),
        ),
        (
            "GET_PARAMETER volume (after +10)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER volume -144 (mute)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: -144.000000\r\n".to_vec(),
        ),
        (
            "GET_PARAMETER volume (after -144)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER volume (post-SETUP)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: -15.000000\r\n".to_vec(),
        ),
        (
            "GET_PARAMETER volume (post-SETUP)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume\r\n".to_vec(),
        ),
        (
            "SETUP Step 2 (empty streams)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            empty_streams_body,
        ),
        (
            "SETUP Step 2 (invalid type=999)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            bad_type_body,
        ),
        (
            "FLUSH (post-Step1, pre-RECORD)",
            "FLUSH",
            "/1111222233334444",
            None,
            vec![("RTP-Info", "seq=1;rtptime=0")],
            vec![],
        ),
        (
            "SET_PARAMETER progress (post-SETUP)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"progress: 0/44100/88200\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER DMAP metadata (no RTP-Info)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("application/x-dmap-tagged"),
            vec![],
            dmap_body.clone(),
        ),
        (
            "SET_PARAMETER DMAP metadata (with RTP-Info)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("application/x-dmap-tagged"),
            vec![("RTP-Info", "rtptime=0")],
            dmap_body,
        ),
        (
            "SET_PARAMETER JPEG artwork (no RTP-Info)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("image/jpeg"),
            vec![],
            jpeg_body.clone(),
        ),
        (
            "SET_PARAMETER JPEG artwork (with RTP-Info)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("image/jpeg"),
            vec![("RTP-Info", "rtptime=0")],
            jpeg_body,
        ),
        (
            "SET_PARAMETER image/none clear",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("image/none"),
            vec![],
            vec![],
        ),
        (
            "RECORD (pre-Step2)",
            "RECORD",
            "/1111222233334444",
            None,
            vec![],
            vec![],
        ),
        (
            "SETUP Step 2 (type=103 ALAC)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            setup2_body,
        ),
        (
            "POST /feedback (active stream)",
            "POST",
            "/feedback",
            None,
            vec![],
            vec![],
        ),
        (
            "SETRATEANCHORTIME (float rate)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            srat_float_body,
        ),
        (
            "SETRATEANCHORTIME (int rate=0)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            srat_int_body,
        ),
        (
            "SETRATEANCHORTIME (corrupt plist)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            b"corrupt".to_vec(),
        ),
        (
            "FLUSH (with RTP-Info)",
            "FLUSH",
            "/1111222233334444",
            None,
            vec![("RTP-Info", "seq=10;rtptime=3520")],
            vec![],
        ),
        (
            "FLUSH (no RTP-Info)",
            "FLUSH",
            "/1111222233334444",
            None,
            vec![],
            vec![],
        ),
        (
            "FLUSHBUFFERED (valid)",
            "FLUSHBUFFERED",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            flush_buf_body,
        ),
        (
            "FLUSHBUFFERED (empty dict)",
            "FLUSHBUFFERED",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            vec![],
            empty_dict_body,
        ),
        (
            "PAUSE (active stream)",
            "PAUSE",
            "/1111222233334444",
            None,
            vec![],
            vec![],
        ),
        (
            "POST /command (pause)",
            "POST",
            "/command",
            Some("application/x-apple-binary-plist"),
            vec![],
            cmd_pause_body,
        ),
        (
            "SET_PARAMETER volume 0 (reset)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            vec![],
            b"volume: 0.000000\r\n".to_vec(),
        ),
        (
            "TEARDOWN",
            "TEARDOWN",
            "/1111222233334444",
            None,
            vec![],
            vec![],
        ),
    ];

    let mut divs = 0usize;
    let mut event_conns: Vec<TcpStream> = Vec::new();
    for (idx, (name, method, uri, ct, extra_hdrs, body)) in steps.into_iter().enumerate() {
        #[allow(clippy::cast_possible_truncation, reason = "Small step index")]
        let cseq = (idx + 10) as u32;
        let r = real
            .send_rtsp(method, uri, cseq, ct, &extra_hdrs, &body)
            .await?;
        let e = emu
            .send_rtsp(method, uri, cseq, ct, &extra_hdrs, &body)
            .await?;

        if name == "SETUP Step 1 (PTP)" {
            maybe_connect_event_port(real_addr, &r, &mut event_conns).await;
            maybe_connect_event_port(emu_addr, &e, &mut event_conns).await;
        }

        let verbose = name.contains("feedback (active") || name.contains("Step 2");
        if !compare_responses(name, &r, &e, &["server", "content-type", "cseq"], verbose)? {
            divs += 1;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Ok(divs)
}

async fn run_authenticated_ntp_diff(
    real_addr: &str,
    emu_addr: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut real = EncryptedPeer::connect_and_pair(real_addr).await?;
    let mut emu = EncryptedPeer::connect_and_pair(emu_addr).await?;

    // Bind a real UDP NTP timing responder so physical AirPort10,115 completes NTP sync
    // before SETUP Step 2 (type=96) instead of waiting for timing responses.
    let ntp_sock = std::sync::Arc::new(tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
    let ntp_port = ntp_sock.local_addr()?.port();
    let ntp_sock_send = std::sync::Arc::clone(&ntp_sock);
    let ntp_task = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((n, src)) = ntp_sock.recv_from(&mut buf).await {
            if n >= 32 && (buf[1] & 0x7F) == 0x52 {
                let now = airplay2::protocol::rtp::NtpTimestamp::now();
                let mut resp = [0u8; 32];
                resp[0] = 0x80;
                resp[1] = 0xD3;
                resp[3] = 0x07;
                resp[8..16].copy_from_slice(&buf[24..32]);
                resp[16..20].copy_from_slice(&now.seconds.to_be_bytes());
                resp[20..24].copy_from_slice(&now.fraction.to_be_bytes());
                resp[24..28].copy_from_slice(&now.seconds.to_be_bytes());
                resp[28..32].copy_from_slice(&now.fraction.to_be_bytes());
                let _ = ntp_sock.send_to(&resp, src).await;
            }
        }
    });

    let setup1_ntp = build_setup1_body("NTP", Some(ntp_port))?;
    let setup2_rt = build_setup2_body(96)?;

    let mut stream_td = HashMap::new();
    stream_td.insert("type".to_string(), PlistValue::Integer(96));
    let mut td_dict = HashMap::new();
    td_dict.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(stream_td)]),
    );
    let stream_td_body = plist_encode(&PlistValue::Dictionary(td_dict))?;

    let steps: Vec<ProbeStep<'_>> = vec![
        (
            "SETUP Step 1 (NTP)",
            "SETUP",
            "/2222333344445555",
            Some("application/x-apple-binary-plist"),
            vec![],
            setup1_ntp,
        ),
        (
            "SETUP Step 2 (type=96 UDP)",
            "SETUP",
            "/2222333344445555",
            Some("application/x-apple-binary-plist"),
            vec![],
            setup2_rt,
        ),
        (
            "RECORD (NTP+type96)",
            "RECORD",
            "/2222333344445555",
            None,
            vec![],
            vec![],
        ),
        (
            "POST /feedback (NTP active)",
            "POST",
            "/feedback",
            None,
            vec![],
            vec![],
        ),
        (
            "TEARDOWN (stream-only type=96)",
            "TEARDOWN",
            "/2222333344445555",
            Some("application/x-apple-binary-plist"),
            vec![],
            stream_td_body,
        ),
        (
            "TEARDOWN (full session)",
            "TEARDOWN",
            "/2222333344445555",
            None,
            vec![],
            vec![],
        ),
    ];

    let mut divs = 0usize;
    let mut event_conns: Vec<TcpStream> = Vec::new();
    for (idx, (name, method, uri, ct, extra_hdrs, body)) in steps.into_iter().enumerate() {
        #[allow(clippy::cast_possible_truncation, reason = "Small step index")]
        let cseq = (idx + 100) as u32;
        let r = real
            .send_rtsp(method, uri, cseq, ct, &extra_hdrs, &body)
            .await?;
        let e = emu
            .send_rtsp(method, uri, cseq, ct, &extra_hdrs, &body)
            .await?;

        if name == "SETUP Step 1 (NTP)" {
            maybe_connect_event_port(real_addr, &r, &mut event_conns).await;
            maybe_connect_event_port(emu_addr, &e, &mut event_conns).await;
            // Send an initial NTP timing request to real's timingPort so AirPort10,115
            // completes clock sync before SETUP Step 2 (type=96).
            if let Ok(PlistValue::Dictionary(d)) = plist_decode(&r.body) {
                if let Some(tp) = d.get("timingPort").and_then(|v| match v {
                    PlistValue::Integer(i) => u16::try_from(*i).ok(),
                    PlistValue::UnsignedInteger(u) => u16::try_from(*u).ok(),
                    _ => None,
                }) {
                    if tp > 0 {
                        let host = real_addr.split(':').next().unwrap_or("127.0.0.1");
                        let now = airplay2::protocol::rtp::NtpTimestamp::now();
                        let mut pkt = [0u8; 32];
                        pkt[0] = 0x80;
                        pkt[1] = 0xD2;
                        pkt[3] = 0x07;
                        pkt[24..28].copy_from_slice(&now.seconds.to_be_bytes());
                        pkt[28..32].copy_from_slice(&now.fraction.to_be_bytes());
                        let _ = ntp_sock_send.send_to(&pkt, format!("{host}:{tp}")).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }

        let verbose = name.contains("feedback") || name.contains("Step 2");
        if !compare_responses(name, &r, &e, &["server", "content-type", "cseq"], verbose)? {
            divs += 1;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    ntp_task.abort();
    Ok(divs)
}

async fn run_stateful_fuzz(
    real_addr: &str,
    emu_addr: &str,
    steps: usize,
    seed: u64,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut rng = XorShift64::new(seed);
    let mut real = EncryptedPeer::connect_and_pair(real_addr).await?;
    let mut emu = EncryptedPeer::connect_and_pair(emu_addr).await?;
    let mut event_conns: Vec<TcpStream> = Vec::new();

    // Establish SETUP Step 1 (PTP) + eventPort + SETUP Step 2 (type=103)
    let setup1 = build_setup1_body("PTP", None)?;
    let setup2 = build_setup2_body(103)?;
    let r1 = real
        .send_rtsp(
            "SETUP",
            "/fuzz-session",
            1,
            Some("application/x-apple-binary-plist"),
            &[],
            &setup1,
        )
        .await?;
    let e1 = emu
        .send_rtsp(
            "SETUP",
            "/fuzz-session",
            1,
            Some("application/x-apple-binary-plist"),
            &[],
            &setup1,
        )
        .await?;
    maybe_connect_event_port(real_addr, &r1, &mut event_conns).await;
    maybe_connect_event_port(emu_addr, &e1, &mut event_conns).await;

    let r2 = real
        .send_rtsp(
            "SETUP",
            "/fuzz-session",
            2,
            Some("application/x-apple-binary-plist"),
            &[],
            &setup2,
        )
        .await?;
    let e2 = emu
        .send_rtsp(
            "SETUP",
            "/fuzz-session",
            2,
            Some("application/x-apple-binary-plist"),
            &[],
            &setup2,
        )
        .await?;
    // Connect dataPort TCP on both peers so type=103 stream is active
    for (peer_addr, resp) in [(real_addr, &r2), (emu_addr, &e2)] {
        if let Ok(PlistValue::Dictionary(d)) = plist_decode(&resp.body) {
            if let Some(PlistValue::Array(streams)) = d.get("streams") {
                if let Some(PlistValue::Dictionary(s0)) = streams.first() {
                    if let Some(dp) = s0.get("dataPort").and_then(|v| match v {
                        PlistValue::Integer(i) => u16::try_from(*i).ok(),
                        PlistValue::UnsignedInteger(u) => u16::try_from(*u).ok(),
                        _ => None,
                    }) {
                        if dp > 0 {
                            let host = peer_addr.split(':').next().unwrap_or("127.0.0.1");
                            if let Ok(s) = TcpStream::connect(format!("{host}:{dp}")).await {
                                event_conns.push(s);
                            }
                        }
                    }
                }
            }
        }
    }

    let mut divs = 0usize;
    for step in 0..steps {
        #[allow(clippy::cast_possible_truncation, reason = "Small fuzz step count")]
        let cseq = (step + 10) as u32;
        let choice = rng.gen_range(15);
        let (label, method, uri, ct, extra, body): FuzzStep<'_> = match choice {
            0 => (
                format!("fuzz[{step}] GET /info"),
                "GET",
                "/info",
                None,
                vec![],
                vec![],
            ),
            1 => (
                format!("fuzz[{step}] POST /feedback"),
                "POST",
                "/feedback",
                None,
                vec![],
                vec![],
            ),
            2 => {
                let vols = ["-30.000000", "-20.000000", "-15.000000", "-144.000000"];
                let v = vols[rng.gen_range(vols.len())];
                (
                    format!("fuzz[{step}] SET_PARAMETER volume={v}"),
                    "SET_PARAMETER",
                    "/fuzz-session",
                    Some("text/parameters"),
                    vec![],
                    format!("volume: {v}\r\n").into_bytes(),
                )
            }
            3 => (
                format!("fuzz[{step}] GET_PARAMETER volume"),
                "GET_PARAMETER",
                "/fuzz-session",
                Some("text/parameters"),
                vec![],
                b"volume\r\n".to_vec(),
            ),
            4 => (
                format!("fuzz[{step}] SET_PARAMETER DMAP"),
                "SET_PARAMETER",
                "/fuzz-session",
                Some("application/x-dmap-tagged"),
                vec![],
                build_dmap_metadata(&format!("Track {step}"), "Fuzzer"),
            ),
            5 => (
                format!("fuzz[{step}] SET_PARAMETER progress"),
                "SET_PARAMETER",
                "/fuzz-session",
                Some("text/parameters"),
                vec![],
                format!("progress: 0/{}/441000\r\n", step * 352).into_bytes(),
            ),
            6 => (
                format!("fuzz[{step}] SET_PARAMETER JPEG"),
                "SET_PARAMETER",
                "/fuzz-session",
                Some("image/jpeg"),
                vec![],
                vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9],
            ),
            7 => (
                format!("fuzz[{step}] FLUSH"),
                "FLUSH",
                "/fuzz-session",
                None,
                vec![("RTP-Info", "seq=10;rtptime=3520")],
                vec![],
            ),
            8 => {
                let mut fb = HashMap::new();
                fb.insert("flushFromSeq".to_string(), PlistValue::Integer(0));
                fb.insert("flushFromTS".to_string(), PlistValue::Integer(0));
                fb.insert("flushUntilSeq".to_string(), PlistValue::Integer(10));
                fb.insert("flushUntilTS".to_string(), PlistValue::Integer(3520));
                (
                    format!("fuzz[{step}] FLUSHBUFFERED"),
                    "FLUSHBUFFERED",
                    "/fuzz-session",
                    Some("application/x-apple-binary-plist"),
                    vec![],
                    plist_encode(&PlistValue::Dictionary(fb))?,
                )
            }
            9 => {
                let mut sr = HashMap::new();
                sr.insert("rate".to_string(), PlistValue::Real(0.0));
                (
                    format!("fuzz[{step}] SETRATEANCHORTIME rate=0"),
                    "SETRATEANCHORTIME",
                    "/fuzz-session",
                    Some("application/x-apple-binary-plist"),
                    vec![],
                    plist_encode(&PlistValue::Dictionary(sr))?,
                )
            }
            10 => (
                format!("fuzz[{step}] RECORD"),
                "RECORD",
                "/fuzz-session",
                None,
                vec![],
                vec![],
            ),
            11 => (
                format!("fuzz[{step}] PAUSE"),
                "PAUSE",
                "/fuzz-session",
                None,
                vec![],
                vec![],
            ),
            12 => (
                format!("fuzz[{step}] GET_PARAMETER unknown"),
                "GET_PARAMETER",
                "/fuzz-session",
                Some("text/parameters"),
                vec![],
                b"bogus_param\r\n".to_vec(),
            ),
            13 => (
                format!("fuzz[{step}] SETRATEANCHORTIME corrupt"),
                "SETRATEANCHORTIME",
                "/fuzz-session",
                Some("application/x-apple-binary-plist"),
                vec![],
                b"bad-bplist".to_vec(),
            ),
            _ => (
                format!("fuzz[{step}] OPTIONS *"),
                "OPTIONS",
                "*",
                None,
                vec![],
                vec![],
            ),
        };

        let r = real.send_rtsp(method, uri, cseq, ct, &extra, &body).await?;
        let e = emu.send_rtsp(method, uri, cseq, ct, &extra, &body).await?;
        if !compare_responses(&label, &r, &e, &["server", "content-type", "cseq"], false)? {
            divs += 1;
        }
        // Gentle pacing so embedded AirPort Express firmware isn't overwhelmed
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Reset volume to 0.0 and cleanly TEARDOWN both peers
    let _ = real
        .send_rtsp(
            "SET_PARAMETER",
            "/fuzz-session",
            9998,
            Some("text/parameters"),
            &[],
            b"volume: 0.000000\r\n",
        )
        .await;
    let _ = real
        .send_rtsp("TEARDOWN", "/fuzz-session", 9999, None, &[], &[])
        .await;
    let _ = emu
        .send_rtsp("TEARDOWN", "/fuzz-session", 9999, None, &[], &[])
        .await;

    Ok(divs)
}
