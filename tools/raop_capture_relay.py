#!/usr/bin/env python3
"""Rootless, transparent RTSP relay for comparing a working RAOP sender.

The relay intentionally leaves RTP/UDP traffic going directly to the actual
receiver. It records RTSP only, redacting session AES material and opaque
non-text bodies. No private key, packet capture capability, or third-party
AirPlay implementation is needed. Use a disposable name for mDNS, then select
that receiver explicitly in the reference iOS application.
"""

import argparse
import asyncio
import json
import re
import subprocess
import sys
import time
from pathlib import Path

SENSITIVE_SDP = re.compile(rb"(?i)\b(a=(?:rsaaeskey|aesiv):)[^\r\n]+")
SECRET_HEADER = re.compile(rb"(?i)\b((?:password|authorization):)[^\r\n]+")


def sanitize(message: bytes) -> bytes:
    message = SENSITIVE_SDP.sub(rb"\1<redacted>", message)
    message = SECRET_HEADER.sub(rb"\1 <redacted>", message)
    # Metadata, artwork, FairPlay payloads, and opaque chunks are not useful
    # for handshake comparison and should not be retained as a raw capture.
    head, separator, body = message.partition(b"\r\n\r\n")
    if separator:
        content_type = b""
        for line in head.split(b"\r\n"):
            if line.lower().startswith(b"content-type:"):
                content_type = line.split(b":", 1)[1].strip().lower()
        if body and not any(
            name in content_type for name in (b"sdp", b"text/parameters", b"plist")
        ):
            body = f"<{len(body)} non-text bytes redacted>".encode()
        return head + separator + sanitize(body)
    return message


def rewrite_announce_peer(message: bytes, upstream_ip: str) -> bytes:
    """Rewrite only SDP c=IN IP4 for an explicit local diagnostic gateway."""
    head, separator, body = message.partition(b"\r\n\r\n")
    if not head.upper().startswith(b"ANNOUNCE "):
        return message
    body, replacements = re.subn(
        rb"c=IN IP4 [0-9.]+", f"c=IN IP4 {upstream_ip}".encode(), body
    )
    if replacements != 1:
        raise ValueError("diagnostic relay requires exactly one SDP c=IN IP4 connection line")
    head, count = re.subn(
        rb"(?im)^Content-Length:\s*\d+",
        f"Content-Length: {len(body)}".encode(),
        head,
    )
    if count != 1:
        raise ValueError("ANNOUNCE requires one Content-Length field")
    return head + separator + body


class MessageTap:
    def __init__(self, direction: str):
        self.direction = direction
        self.buffer = bytearray()

    def messages(self, data: bytes) -> list[bytes]:
        self.buffer.extend(data)
        result = []
        while True:
            end = self.buffer.find(b"\r\n\r\n")
            if end < 0:
                break
            head = bytes(self.buffer[:end])
            match = re.search(rb"(?i)\r\nContent-Length:\s*(\d+)", head)
            size = int(match[1]) if match else 0
            size = min(size, 16 * 1024 * 1024)
            end += 4 + size
            if len(self.buffer) < end:
                break
            result.append(bytes(self.buffer[:end]))
            del self.buffer[:end]
        return result


async def forward(source, destination, label, capture, capture_path, rewrite_peer=None):
    tap = MessageTap(label)
    try:
        while data := await source.read(65536):
            for message in tap.messages(data):
                if rewrite_peer is not None:
                    message = rewrite_announce_peer(message, rewrite_peer)
                destination.write(message)
                await destination.drain()
                capture.append({
                    "monotonic_time_ms": round(time.monotonic() * 1000),
                    "direction": label,
                    "rtsp": sanitize(message).decode("utf-8", "backslashreplace"),
                })
                capture_path.write_text(json.dumps(capture, indent=2))
    finally:
        try:
            destination.write_eof()
            await destination.drain()
        except (ConnectionError, OSError):
            pass


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bind", required=True, help="local address to listen on")
    parser.add_argument("--upstream", required=True, help="real AirPort address")
    parser.add_argument("--upstream-port", type=int, default=5000)
    parser.add_argument("--listen-port", type=int, default=6010)
    parser.add_argument("--advertise", help="unique RAOP instance name (12-hex-device-id@Name), or omit")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--rewrite-sdp-peer-to-upstream",
        action="store_true",
        help="EXPERIMENTAL source-SDP mutation, not a faithful reference capture; requires IPv4",
    )
    args = parser.parse_args()
    if args.rewrite_sdp_peer_to_upstream:
        import ipaddress
        ipaddress.IPv4Address(args.upstream)

    capture = []
    advertisement = None
    if args.advertise:
        txt = [
            "tp=TCP,UDP", "vn=65537", "vs=105.1", "am=AirPort4,107",
            "fv=78100.3", "sf=0x5", "et=0,1", "ek=1", "cn=0,1", "ch=2", "ss=16",
            "sr=44100", "pw=false", "da=true",
        ]
        advertisement = subprocess.Popen(
            ["avahi-publish", "-s", args.advertise, "_raop._tcp", str(args.listen_port), *txt],
            stdout=subprocess.DEVNULL,
            stderr=args.output.with_suffix(".mdns.log").open("w"),
        )

    async def client_handler(reader, writer):
        peer = writer.get_extra_info("peername")
        print(f"RAOP sender connected from {peer}", flush=True)
        upstream_reader, upstream_writer = await asyncio.open_connection(
            args.upstream, args.upstream_port
        )
        try:
            await asyncio.gather(
                forward(
                    reader,
                    upstream_writer,
                    "sender_to_device",
                    capture,
                    args.output,
                    args.upstream if args.rewrite_sdp_peer_to_upstream else None,
                ),
                forward(upstream_reader, writer, "device_to_sender", capture, args.output),
            )
        except (ConnectionError, OSError) as error:
            print(f"RAOP connection closed: {error}", flush=True)
        finally:
            writer.close()
            upstream_writer.close()
            await writer.wait_closed()
            await upstream_writer.wait_closed()
            args.output.write_text(json.dumps(capture, indent=2))
            print(f"Wrote redacted RTSP capture to {args.output}", flush=True)

    server = await asyncio.start_server(client_handler, args.bind, args.listen_port)
    print(f"Listening on {args.bind}:{args.listen_port}; forwarding to {args.upstream}:{args.upstream_port}", flush=True)
    try:
        async with server:
            await server.serve_forever()
    finally:
        if advertisement:
            advertisement.terminate()
            advertisement.wait()
        args.output.write_text(json.dumps(capture, indent=2))


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
