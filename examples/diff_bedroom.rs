//! Live differential oracle: sends identical RTSP / HTTP / plist probes to
//! BOTH a physical Apple `AirPort10,115` (`bedroom`, e.g. `192.168.0.130:7000`)
//! and our in-process `AirPlay2Receiver` running in
//! `DeviceProfile::AirPortExpressGen2` mode, reporting any wire divergence.
//!
//! Usage:
//!   cargo run --example diff_bedroom -- 192.168.0.130:7000

use std::collections::{BTreeMap, BTreeSet};

use airplay2::protocol::plist::{PlistValue, decode as plist_decode};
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
        "\nDifferential check complete: {divergences} divergence(s) across {} probes.",
        probes.len()
    );
    if divergences > 0 {
        std::process::exit(1);
    }
    Ok(())
}
