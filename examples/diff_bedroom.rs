//! Live differential oracle: sends identical RTSP / HTTP / plist probes to
//! BOTH a physical Apple `AirPort10,115` (`bedroom`, e.g. `192.168.0.130:7000`)
//! and our in-process `AirPlay2Receiver` running in
//! `DeviceProfile::AirPortExpressGen2` mode, reporting any wire divergence.
//!
//! Usage:
//!   cargo run --example diff_bedroom -- 192.168.0.130:7000

use std::collections::{BTreeMap, BTreeSet, HashMap};

use airplay2::net::secure::HapSecureSession;
use airplay2::protocol::pairing::setup::PairSetup;
use airplay2::protocol::plist::{PlistValue, decode as plist_decode, encode as plist_encode};
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug)]
struct ProbeResponse {
    status_line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn send_probe(
    addr: &str,
    raw_req: &[u8],
) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw_req).await?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err("EOF before headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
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
    while buf.len() < total {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(ProbeResponse {
        status_line,
        headers,
        body: buf[hdr_end + 4..total.min(buf.len())].to_vec(),
    })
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let real_addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "192.168.0.130:7000".to_string());

    let rx_cfg = Ap2Config::airport_express_gen2("bedroom")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let mut receiver = AirPlay2Receiver::new(rx_cfg);
    receiver.start().await?;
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
    ];

    let mut divergences = 0usize;
    for (name, req) in probes {
        let real = send_probe(&real_addr, req).await?;
        let emu = send_probe(&emu_addr, req).await?;

        let mut ok = true;
        if real.status_line != emu.status_line {
            println!(
                "DIFF [{name}] status: real={:?} vs emu={:?}",
                real.status_line, emu.status_line
            );
            ok = false;
        }
        for hdr in ["server", "public", "content-type"] {
            if real.headers.get(hdr) != emu.headers.get(hdr) {
                println!(
                    "DIFF [{name}] header {hdr}: real={:?} vs emu={:?}",
                    real.headers.get(hdr),
                    emu.headers.get(hdr)
                );
                ok = false;
            }
        }
        if real.body.starts_with(b"bplist00") && emu.body.starts_with(b"bplist00") {
            let rp = plist_decode(&real.body)?;
            let ep = plist_decode(&emu.body)?;
            if let (Some(rd), Some(ed)) = (rp.as_dict(), ep.as_dict()) {
                let rkeys: BTreeSet<&String> = rd.keys().collect();
                let ekeys: BTreeSet<&String> = ed.keys().collect();
                if rkeys != ekeys {
                    println!(
                        "DIFF [{name}] plist keys: real-emu={:?}, emu-real={:?}",
                        &rkeys - &ekeys,
                        &ekeys - &rkeys
                    );
                    ok = false;
                }
                for k in &rkeys {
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
        }

        if ok {
            println!(
                "MATCH [{name}]: {} (Server: {})",
                emu.status_line,
                emu.headers.get("server").map_or("", String::as_str)
            );
        } else {
            divergences += 1;
        }
    }

    receiver.stop().await?;
    println!(
        "\nUnauthenticated differential check: {divergences} divergence(s) across {} probes.",
        probes.len()
    );

    let rx_cfg2 = Ap2Config::airport_express_gen2("bedroom")
        .with_bind_addr("127.0.0.1")
        .with_port(0)
        .without_mdns();
    let mut receiver2 = AirPlay2Receiver::new(rx_cfg2);
    receiver2.start().await?;
    let emu_addr2 = format!("127.0.0.1:{}", receiver2.local_port());

    println!("\n--- Authenticated HAP-Encrypted Differential Session ---");
    let enc_divs = run_authenticated_diff(&real_addr, &emu_addr2).await?;
    receiver2.stop().await?;

    let total_divs = divergences + enc_divs;
    println!("\nTotal divergences: {total_divs}");
    if total_divs > 0 {
        std::process::exit(1);
    }
    Ok(())
}

struct EncryptedPeer {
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

        // M1 -> M2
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

        // M3 -> M4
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
        body: &[u8],
    ) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: \
             AirPlay/540.31\r\nX-Apple-Session-ID: 1111222233334444\r\n"
        );
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
            if let Some(ct) = content_type {
                req.push_str(&format!("Content-Type: {ct}\r\n"));
            }
        }
        req.push_str("\r\n");
        let mut plain = req.into_bytes();
        plain.extend_from_slice(body);
        let enc = self.hap.encrypt(&plain)?;
        self.stream.write_all(&enc).await?;

        let mut tmp = [0u8; 4096];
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
    }
}

async fn read_plain_response(
    stream: &mut TcpStream,
) -> Result<ProbeResponse, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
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

async fn run_authenticated_diff(
    real_addr: &str,
    emu_addr: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut real = EncryptedPeer::connect_and_pair(real_addr).await?;
    let mut emu = EncryptedPeer::connect_and_pair(emu_addr).await?;
    println!("Paired both physical {real_addr} and emulated {emu_addr} via SRP-6a + HAP!");

    let mut setup1_dict = HashMap::new();
    setup1_dict.insert(
        "timingProtocol".to_string(),
        PlistValue::String("PTP".to_string()),
    );
    setup1_dict.insert(
        "groupUUID".to_string(),
        PlistValue::String("D67B1696-8D3A-A6CF-9ACF-03C837DC68FD".to_string()),
    );
    setup1_dict.insert(
        "deviceID".to_string(),
        PlistValue::String("AA:BB:CC:DD:EE:FF".into()),
    );
    setup1_dict.insert("name".to_string(), PlistValue::String("diff-probe".into()));
    let setup1_body = plist_encode(&PlistValue::Dictionary(setup1_dict))?;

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

    let mut stream2 = HashMap::new();
    stream2.insert("type".to_string(), PlistValue::Integer(103));
    stream2.insert("ct".to_string(), PlistValue::Integer(2));
    stream2.insert("audioFormat".to_string(), PlistValue::Integer(1 << 18));
    stream2.insert(
        "audioMode".to_string(),
        PlistValue::String("default".into()),
    );
    stream2.insert("controlPort".to_string(), PlistValue::Integer(0));
    stream2.insert("isMedia".to_string(), PlistValue::Boolean(true));
    stream2.insert("spf".to_string(), PlistValue::Integer(352));
    stream2.insert("sr".to_string(), PlistValue::Integer(44100));
    stream2.insert("shk".to_string(), PlistValue::Data(vec![0x42u8; 32]));
    stream2.insert(
        "supportsDynamicStreamID".to_string(),
        PlistValue::Boolean(false),
    );
    stream2.insert("streamConnectionID".to_string(), PlistValue::Integer(12345));
    let mut setup2_dict = HashMap::new();
    setup2_dict.insert(
        "streams".to_string(),
        PlistValue::Array(vec![PlistValue::Dictionary(stream2)]),
    );
    let setup2_body = plist_encode(&PlistValue::Dictionary(setup2_dict))?;

    let mut flush_buf = HashMap::new();
    flush_buf.insert("flushFromSeq".to_string(), PlistValue::Integer(0));
    flush_buf.insert("flushFromTS".to_string(), PlistValue::Integer(0));
    flush_buf.insert("flushUntilSeq".to_string(), PlistValue::Integer(10));
    flush_buf.insert("flushUntilTS".to_string(), PlistValue::Integer(3520));
    let flush_buf_body = plist_encode(&PlistValue::Dictionary(flush_buf))?;

    let steps: Vec<(&str, &str, &str, Option<&str>, Vec<u8>)> = vec![
        ("GET /info (encrypted)", "GET", "/info", None, vec![]),
        (
            "POST /feedback (encrypted)",
            "POST",
            "/feedback",
            None,
            vec![],
        ),
        (
            "GET_PARAMETER volume (pre-SETUP)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            b"volume\r\n".to_vec(),
        ),
        (
            "SET_PARAMETER volume (pre-SETUP)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            b"volume: -15.000000\r\n".to_vec(),
        ),
        (
            "SETUP Step 1 (PTP)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            setup1_body,
        ),
        (
            "SET_PARAMETER volume (post-SETUP)",
            "SET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            b"volume: -15.000000\r\n".to_vec(),
        ),
        (
            "GET_PARAMETER volume (post-SETUP)",
            "GET_PARAMETER",
            "/1111222233334444",
            Some("text/parameters"),
            b"volume\r\n".to_vec(),
        ),
        (
            "RECORD (pre-Step2)",
            "RECORD",
            "/1111222233334444",
            None,
            vec![],
        ),
        (
            "SETUP Step 2 (type=103 ALAC)",
            "SETUP",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            setup2_body,
        ),
        (
            "POST /feedback (active stream)",
            "POST",
            "/feedback",
            None,
            vec![],
        ),
        (
            "SETRATEANCHORTIME (float rate)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            srat_float_body,
        ),
        (
            "SETRATEANCHORTIME (int rate=0)",
            "SETRATEANCHORTIME",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            srat_int_body,
        ),
        (
            "FLUSHBUFFERED",
            "FLUSHBUFFERED",
            "/1111222233334444",
            Some("application/x-apple-binary-plist"),
            flush_buf_body,
        ),
        ("TEARDOWN", "TEARDOWN", "/1111222233334444", None, vec![]),
    ];

    let mut divs = 0usize;
    let mut _event_conns: Vec<TcpStream> = Vec::new();
    for (idx, (name, method, uri, ct, body)) in steps.into_iter().enumerate() {
        #[allow(clippy::cast_possible_truncation, reason = "Small step index")]
        let cseq = (idx + 10) as u32;
        let r = real.send_rtsp(method, uri, cseq, ct, &body).await?;
        let e = emu.send_rtsp(method, uri, cseq, ct, &body).await?;

        // Connect eventPort TCP on both peers right after SETUP Step 1
        if name.contains("Step 1") {
            for (peer_addr, resp) in [(real_addr, &r), (emu_addr, &e)] {
                if let Ok(PlistValue::Dictionary(d)) = plist_decode(&resp.body) {
                    if let Some(ep) = d.get("eventPort").and_then(|v| match v {
                        PlistValue::Integer(i) => u16::try_from(*i).ok(),
                        PlistValue::UnsignedInteger(u) => u16::try_from(*u).ok(),
                        _ => None,
                    }) {
                        if ep > 0 {
                            let host = peer_addr.split(':').next().unwrap_or("127.0.0.1");
                            if let Ok(s) = TcpStream::connect(format!("{host}:{ep}")).await {
                                _event_conns.push(s);
                            }
                        }
                    }
                }
            }
        }

        let mut ok = true;
        if r.status_line != e.status_line {
            println!(
                "DIFF [{name}] status: real={:?} vs emu={:?}",
                r.status_line, e.status_line
            );
            ok = false;
        }
        if r.body.starts_with(b"bplist00") {
            let rp = plist_decode(&r.body)?;
            if name.contains("feedback") || name.contains("Step 2") {
                println!("  [real {name} full plist]: {rp:?}");
            } else {
                println!(
                    "  [real {name} plist keys]: {:?}",
                    rp.as_dict().map(|d| d.keys().collect::<BTreeSet<_>>())
                );
            }
            if e.body.starts_with(b"bplist00") {
                let ep = plist_decode(&e.body)?;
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
                }
            } else {
                println!(
                    "DIFF [{name}] real returned bplist ({} bytes), emu returned {} bytes",
                    r.body.len(),
                    e.body.len()
                );
                ok = false;
            }
        } else if !r.body.is_empty() {
            println!(
                "  [real {name} text]: {:?}",
                String::from_utf8_lossy(&r.body)
            );
        }

        if ok {
            println!("MATCH [{name}]: {}", e.status_line);
        } else {
            divs += 1;
        }
    }
    Ok(divs)
}
