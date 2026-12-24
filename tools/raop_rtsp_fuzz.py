#!/usr/bin/env python3
"""Differential RTSP fuzzing of a gen 1 AirPort Express and the local draft receiver.

Each case opens a fresh connection, walks to a session state, sends one unusual
request and records how the target answered. Cases are deterministic for a seed.
Only explicit targets are contacted, no audio is sent, and the run stops if a
target no longer answers OPTIONS.
"""
import argparse
import json
import random
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
RECEIVER = PROJECT / "target/debug/examples/raop_decode_receiver"
STATES = ("init", "announced", "setup", "recording")
ALAC = ["a=rtpmap:96 AppleLossless", "a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100"]
PCM = ["a=rtpmap:96 L16/44100/2"]


def ntp():
    now = time.time() + 2208988800
    return struct.pack(">II", int(now), int((now % 1) * 2**32))


def answer_timing(sock):
    while True:
        try:
            data, peer = sock.recvfrom(256)
        except OSError:
            return
        if len(data) == 32 and data[1] & 0x7F == 0x52:
            try:
                sock.sendto(b"\x80\xd3\x00\x07" + bytes(4) + data[24:32] + ntp() + ntp(), peer)
            except OSError:
                return  # The case finished and closed the socket.


def sdp(client, server, attributes, media="m=audio 0 RTP/AVP 96"):
    lines = ["v=0", f"o=iTunes 1 0 IN IP4 {client}", "s=iTunes", f"c=IN IP4 {server}",
             "t=0 0", media, *attributes]
    return ("\r\n".join(lines) + "\r\n").encode()


class Session:
    def __init__(self, host, port, timeout):
        self.host, self.timeout = host, timeout
        self.sock = socket.create_connection((host, port), timeout)
        self.client = self.sock.getsockname()[0]
        self.uri = f"rtsp://{host}/1234567890"
        self.cseq = 0
        self.token = None
        self.transport_reply = ""
        self.udp = []
        for _ in range(2):
            udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            udp.bind((self.client, 0))
            self.udp.append(udp)
        threading.Thread(target=answer_timing, args=(self.udp[1],), daemon=True).start()

    def close(self):
        for sock in (self.sock, *self.udp):
            sock.close()

    def request(self, method, headers=(), body=b"", uri=None, version="RTSP/1.0"):
        self.cseq += 1
        all_headers = [("CSeq", str(self.cseq)), ("User-Agent", "iTunes/4.6 (fuzz)"),
                       ("Client-Instance", "0123456789ABCDEF")]
        if self.token:
            all_headers.append(("Session", self.token))
        for name, value in headers:
            all_headers = [h for h in all_headers if h[0].lower() != name.lower()]
            if value is not None:
                all_headers.append((name, value))
        if body and not any(n.lower() == "content-length" for n, _ in all_headers):
            all_headers.append(("Content-Length", str(len(body))))
        head = f"{method} {uri or self.uri} {version}\r\n".encode()
        head += b"".join(f"{n}: {v}\r\n".encode() for n, v in all_headers)
        return head + b"\r\n" + body

    def exchange(self, data):
        try:
            self.sock.sendall(data)
            reply = b""
            while b"\r\n\r\n" not in reply:
                part = self.sock.recv(4096)
                if not part:
                    return {"status": "closed"}
                reply += part
            head, _, body = reply.partition(b"\r\n\r\n")
            lines = head.decode("latin-1").split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if ": " in line)
            length = int(headers.get("Content-Length", 0))
            while len(body) < length:
                part = self.sock.recv(4096)
                if not part:
                    break
                body += part
            if "Transport" in headers:
                self.transport_reply = headers["Transport"]
            if "Session" in headers:
                self.token = headers["Session"]
            status = lines[0].split(" ")
            result = {"status": int(status[1]), "version": status[0]}
            names = sorted(headers.keys() - {"CSeq", "Server", "Audio-Jack-Status"})
            if names:
                result["headers"] = names
            if "CSeq" not in headers:
                result["no_cseq"] = True
            if body:
                result["body"] = body.decode("latin-1")[:200]
            return result
        except socket.timeout:
            return {"status": "timeout"}
        except OSError:
            return {"status": "reset"}

    def transport(self, kind="RTP/AVP/UDP"):
        return (f"{kind};unicast;interleaved=0-1;mode=record;"
                f"control_port={self.udp[0].getsockname()[1]};"
                f"timing_port={self.udp[1].getsockname()[1]}")

    def start_clock(self):
        """Gen 1 does not answer RECORD until the sender's clock is running."""
        ports = dict(part.split("=", 1) for part in self.transport_reply.split(";") if "=" in part)
        try:
            self.udp[0].sendto(b"\x90\xd4\x00\x07" + struct.pack(">I", 0) + ntp()
                               + struct.pack(">I", 88200), (self.host, int(ports["control_port"])))
            self.udp[1].sendto(b"\x80\xd2\x00\x07" + bytes(20) + ntp(),
                               (self.host, int(ports["timing_port"])))
        except (KeyError, ValueError, OSError):
            return
        time.sleep(0.1)

    def reach(self, state):
        steps = [
            ("announced", lambda: self.request("ANNOUNCE", [("Content-Type", "application/sdp")],
                                               sdp(self.client, self.host, ALAC))),
            ("setup", lambda: self.request("SETUP", [("Transport", self.transport())])),
            ("recording", lambda: self.request("RECORD", [("Range", "npt=0-"),
                                                          ("RTP-Info", "seq=0;rtptime=0")])),
        ]
        for name, build in steps[:STATES.index(state)]:
            if name == "recording":
                self.start_clock()
            reply = self.exchange(build())
            if reply["status"] != 200:
                return f"{name}: {reply['status']}"
        return None


def fixed_cases():
    """(name, state, builder) triples. A builder returns the bytes to send."""
    cases = []

    def add(name, states, build):
        cases.extend((f"{name}@{state}", state, build) for state in states)

    def req(method, headers=(), body=b"", **kw):
        return lambda s: s.request(method, headers, body, **kw)

    for method in ("OPTIONS", "ANNOUNCE", "SETUP", "RECORD", "PAUSE", "FLUSH", "TEARDOWN",
                   "GET_PARAMETER", "SET_PARAMETER", "POST", "GET", "DESCRIBE", "PLAY",
                   "REDIRECT", "FOO"):
        add(f"bare_{method}", STATES, req(method))
    add("lowercase_method", ["init"], req("options"))
    add("options_star", ["init", "recording"], req("OPTIONS", uri="*"))
    add("rtsp2", ["init"], req("OPTIONS", version="RTSP/2.0"))
    add("http", ["init"], req("OPTIONS", version="HTTP/1.1"))
    add("no_cseq", ["init", "recording"], req("OPTIONS", [("CSeq", None)]))
    for label, value in (("text", "abc"), ("negative", "-1"), ("huge", "99999999999")):
        add(f"cseq_{label}", ["init"], req("OPTIONS", [("CSeq", value)]))
    add("long_header", ["init"], req("OPTIONS", [("X-Long", "a" * 2000)]))
    add("many_headers", ["init"], req("OPTIONS", [(f"X-{i}", "1") for i in range(64)]))
    add("negative_length", ["init"], req("OPTIONS", [("Content-Length", "-1")]))
    add("short_body", ["init"], req("OPTIONS", [("Content-Length", "10")], b"abc"))
    add("unexpected_body", ["init"], req("OPTIONS", body=b"hello"))
    add("lf_only", ["init"], lambda s: s.request("OPTIONS").replace(b"\r\n", b"\n"))
    add("no_uri", ["init"], lambda s: b"OPTIONS RTSP/1.0\r\nCSeq: 1\r\n\r\n")
    add("challenge_short", ["init"], req("OPTIONS", [("Apple-Challenge", "AAAA")]))
    add("challenge_ok", ["init"], req("OPTIONS", [("Apple-Challenge", "A" * 22)]))
    add("challenge_invalid", ["init"], req("OPTIONS", [("Apple-Challenge", "!!!!")]))

    def announce(name, attributes, media="m=audio 0 RTP/AVP 96", content="application/sdp"):
        add(f"announce_{name}", ["init"], lambda s: s.request(
            "ANNOUNCE", [("Content-Type", content)], sdp(s.client, s.host, attributes, media)))

    announce("alac", ALAC)
    announce("pcm", PCM)
    announce("no_rtpmap", [])
    announce("aac", ["a=rtpmap:96 mpeg4-generic/44100/2"])
    announce("unknown_codec", ["a=rtpmap:96 opus/48000/2"])
    announce("pcm_48000", ["a=rtpmap:96 L16/48000/2"])
    announce("pcm_mono", ["a=rtpmap:96 L16/44100/1"])
    announce("alac_no_fmtp", ALAC[:1])
    announce("alac_short_fmtp", [ALAC[0], "a=fmtp:96 352 0 16"])
    announce("alac_24bit", [ALAC[0], "a=fmtp:96 352 0 24 40 10 14 2 255 0 0 44100"])
    announce("alac_big_frame", [ALAC[0], "a=fmtp:96 4096 0 16 40 10 14 2 255 0 0 44100"])
    announce("video", PCM, media="m=video 0 RTP/AVP 96")
    announce("other_payload", ["a=rtpmap:97 L16/44100/2"], media="m=audio 0 RTP/AVP 97")
    announce("bad_key", [*ALAC, "a=rsaaeskey:AAAA", "a=aesiv:AAAAAAAAAAAAAAAAAAAAAA"])
    announce("iv_only", [*ALAC, "a=aesiv:AAAAAAAAAAAAAAAAAAAAAA"])
    announce("wrong_type", PCM, content="text/plain")
    add("announce_garbage", ["init"],
        req("ANNOUNCE", [("Content-Type", "application/sdp")], b"not sdp"))

    for name, build_transport in {
        "tcp": lambda s: s.transport("RTP/AVP/TCP"),
        "no_ports": lambda s: "RTP/AVP/UDP;unicast;mode=record",
        "bare": lambda s: "RTP/AVP",
        "garbage": lambda s: "nonsense",
        "port_overflow": lambda s: "RTP/AVP/UDP;unicast;control_port=70000;timing_port=1",
        "multicast": lambda s: s.transport().replace("unicast", "multicast"),
        "play_mode": lambda s: s.transport().replace("mode=record", "mode=play"),
    }.items():
        add(f"setup_{name}", ["announced"],
            lambda s, t=build_transport: s.request("SETUP", [("Transport", t(s))]))

    for name, headers in {
        "no_info": [], "bad_range": [("Range", "npt=abc")],
        "bad_rtpinfo": [("RTP-Info", "seq=x;rtptime=y")],
        "seq_only": [("RTP-Info", "seq=1")], "wrong_session": [("Session", "BOGUS")],
    }.items():
        add(f"record_{name}", ["setup"], req("RECORD", headers))
        add(f"flush_{name}", ["recording"], req("FLUSH", headers))
    add("teardown_wrong_session", ["recording"], req("TEARDOWN", [("Session", "BOGUS")]))

    for name, body in {
        "volume": "volume: -15.0", "mute": "volume: -144", "zero": "volume: 0",
        "loud": "volume: 10", "below": "volume: -31", "far_below": "volume: -1000",
        "nan": "volume: nan", "text": "volume: abc", "empty_value": "volume:",
        "progress": "progress: 1/2/3", "bad_progress": "progress: x",
        "unknown": "frobnicate: 1",
    }.items():
        add(f"set_{name}", ["init", "recording"], req(
            "SET_PARAMETER", [("Content-Type", "text/parameters")], (body + "\r\n").encode()))
    for name, kind, body in (
        ("dmap", "application/x-dmap-tagged", b"mlit\0\0\0\0"),
        ("dmap_bad", "application/x-dmap-tagged", b"mlit\xff\xff\xff\xff"),
        ("jpeg", "image/jpeg", b"\xff\xd8\xff\xd9"),
        ("odd_type", "application/octet-stream", b"1234"),
    ):
        add(f"set_{name}", ["recording"], req("SET_PARAMETER", [("Content-Type", kind)], body))
    add("set_no_type", ["recording"], req("SET_PARAMETER", body=b"volume: -20\r\n"))
    for name, body in (("volume", b"volume\r\n"), ("unknown", b"frobnicate\r\n")):
        add(f"get_{name}", ["init", "recording"],
            req("GET_PARAMETER", [("Content-Type", "text/parameters")], body))
    for path in ("/auth-setup", "/pair-setup", "/fp-setup", "/nothing"):
        add(f"post{path}", ["init"], lambda s, p=path: s.request(
            "POST", [("Content-Type", "application/octet-stream")], bytes(33), uri=p))
    add("get_info", ["init"], req("GET", uri="/info"))
    return cases


def mutated_cases(count, seed):
    """Seeded byte-level damage to otherwise valid requests."""
    rng = random.Random(seed)
    cases = []
    for index in range(count):
        state = rng.choice(STATES)
        method = rng.choice(["OPTIONS", "FLUSH", "SET_PARAMETER", "GET_PARAMETER",
                             "ANNOUNCE", "SETUP", "RECORD"])

        def build(s, method=method, salt=rng.random()):
            local = random.Random(salt)
            # The damage lands at byte positions, so both targets must get the
            # same bytes: documentation addresses and fixed-width ports.
            client, server, s.uri = "192.0.2.2", "192.0.2.1", "rtsp://192.0.2.1/1234567890"
            transport = ("RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;"
                         "control_port=06001;timing_port=06002")
            headers, body = [], b""
            if method == "ANNOUNCE":
                headers = [("Content-Type", "application/sdp")]
                body = sdp(client, server, ALAC)
            elif method == "SETUP":
                headers = [("Transport", transport)]
            elif method == "SET_PARAMETER":
                headers, body = [("Content-Type", "text/parameters")], b"volume: -20\r\n"
            data = bytearray(s.request(method, headers, body))
            # Keep the framing blank line so a reply does not depend on timeouts.
            end = data.index(b"\r\n\r\n")
            for _ in range(local.randint(1, 3)):
                at = local.randrange(end)
                action = local.choice(("flip", "drop", "insert"))
                if action == "flip":
                    data[at] = local.choice(b" :;=/-\x00\xffAz09\r\n")
                elif action == "drop":
                    del data[at]
                    end -= 1
                else:
                    data.insert(at, local.choice(b" :;=/-\x00\xffAz09"))
                    end += 1
            return bytes(data)

        cases.append((f"mutated_{index}_{method}@{state}", state, build))
    return cases


def healthy(host, port, patience=150):
    """Seconds until OPTIONS answers again, or None. Gen 1 can stall for a while."""
    started = time.monotonic()
    while time.monotonic() - started < patience:
        try:
            session = Session(host, port, 3)
            try:
                if session.exchange(session.request("OPTIONS"))["status"] == 200:
                    return round(time.monotonic() - started)
            finally:
                session.close()
        except OSError:
            pass
        time.sleep(3)
    return None


def run_case(host, port, state, build, timeout):
    for _ in range(4):
        try:
            session = Session(host, port, timeout)
        except OSError:
            time.sleep(1)
            continue
        try:
            blocked = session.reach(state)
            if blocked is None:
                if state == "setup":
                    session.start_clock()
                data = build(session)
                result = session.exchange(data)
                result["sent"] = data.decode("latin-1")
                if state != "init" and result["status"] not in ("closed", "reset", "timeout"):
                    session.exchange(session.request("TEARDOWN"))
                return result
        finally:
            session.close()
        time.sleep(1)  # The previous session may not have been released yet.
    return {"status": "unreachable_state", "detail": blocked if "blocked" in locals() else None}


def comparable(result):
    return {k: v for k, v in result.items() if k != "sent"}


def start_receiver():
    process = subprocess.Popen(
        [str(RECEIVER), "0", "/dev/null", "--gen1-draft", "--serve"], cwd=PROJECT,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    for line in process.stdout:
        if line.startswith("receiver_port="):
            threading.Thread(target=process.stdout.read, daemon=True).start()
            return process, int(line.split("=", 1)[1])
    raise RuntimeError("local receiver did not start")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--physical-target", help="device IP:RTSP-port")
    parser.add_argument("--mutations", type=int, default=150)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--only", action="append",
                        help="run cases whose name contains this (repeatable)")
    parser.add_argument("--timeout", type=float, default=3.0)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    cases = fixed_cases() + mutated_cases(args.mutations, args.seed)
    if args.only:
        cases = [c for c in cases if any(part in c[0] for part in args.only)]
    receiver, local_port = start_receiver()
    targets = {"local": ("127.0.0.1", local_port)}
    if args.physical_target:
        host, port = args.physical_target.rsplit(":", 1)
        targets["device"] = (host, int(port))
    rows, stopped = [], None

    def save():
        args.output.write_text(json.dumps(
            {"seed": args.seed, "stopped": stopped, "rows": rows}, indent=1))

    try:
        for number, (name, state, build) in enumerate(cases):
            row = {"case": name}
            for label, (host, port) in targets.items():
                row[label] = run_case(host, port, state, build, args.timeout)
                if row[label]["status"] in ("closed", "reset", "timeout", "unreachable_state"):
                    waited = healthy(host, port)
                    if waited is None:
                        stopped = f"{label} stopped answering after {name}"
                        break
                    if waited > 5:
                        row[f"{label}_stalled_seconds"] = waited
            rows.append(row)
            save()  # A stalled or interrupted run keeps what it has.
            if "device" in row and "local" in row \
                    and comparable(row["local"]) != comparable(row["device"]):
                print(name, json.dumps(comparable(row["device"])), "| local",
                      json.dumps(comparable(row["local"])), flush=True)
            if number % 25 == 0:
                print(f"{number + 1}/{len(cases)}", file=sys.stderr, flush=True)
            if stopped:
                break
    finally:
        receiver.kill()
    differences = [row for row in rows
                   if "device" in row and "local" in row and comparable(row["local"]) != comparable(row["device"])]
    save()
    print(f"{len(rows)} cases, {len(differences)} differ" + (f"; STOPPED: {stopped}" if stopped else ""))


if __name__ == "__main__":
    main()
