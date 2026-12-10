# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Just enough of git's pkt-line framing to speak smart HTTP by hand."""

from __future__ import annotations

FLUSH = b"0000"
ZERO_OID = "0" * 40


def pkt(payload: bytes) -> bytes:
    return b"%04x" % (len(payload) + 4) + payload


def parse(data: bytes) -> list[bytes]:
    """Payloads of the pkt-lines in `data`; flush packets are dropped.

    Stops at the first byte sequence that is not a pkt-line, so a body that
    is not pkt-line framed yields an empty list.
    """
    out = []
    pos = 0
    while pos + 4 <= len(data):
        try:
            size = int(data[pos : pos + 4], 16)
        except ValueError:
            break
        if size < 4:
            pos += 4
            continue
        if pos + size > len(data):
            break
        out.append(data[pos + 4 : pos + size])
        pos += size
    return out


def receive_pack_request(old: str, new: str, ref: str) -> bytes:
    """The command section of a single-ref push; the pack follows it."""
    line = f"{old} {new} {ref}\0 report-status agent=conformance-harness\n"
    return pkt(line.encode()) + FLUSH


def report_status(body: bytes) -> dict[str, str]:
    """A report-status response as {"unpack": ..., ref: "ok" | "ng <why>"}."""
    out = {}
    for line in parse(body):
        text = line.decode("utf-8", "replace").strip()
        if text.startswith("unpack "):
            out["unpack"] = text[len("unpack ") :]
        elif text.startswith("ok "):
            out[text[3:]] = "ok"
        elif text.startswith("ng "):
            ref, _, why = text[3:].partition(" ")
            out[ref] = f"ng {why}"
    return out


def capabilities(advertisement: bytes) -> dict[str, str]:
    """Capabilities of a v0/v1 or v2 smart-HTTP advertisement."""
    caps: dict[str, str] = {}
    for line in parse(advertisement):
        if b"\0" in line:
            # v0/v1: space-separated capabilities after the first ref.
            words = line.split(b"\0", 1)[1].split()
        elif line.startswith((b"#", b"version ")) or _is_ref_line(line):
            continue
        else:
            # v2: one capability per line; its value may hold spaces.
            words = [line.strip()]
        for word in words:
            key, _, value = word.decode("utf-8", "replace").partition("=")
            caps.setdefault(key, value)
    return caps


def _is_ref_line(line: bytes) -> bool:
    head = line[:41]
    return (
        len(head) == 41
        and head[40:] == b" "
        and all(c in b"0123456789abcdef" for c in head[:40])
    )
