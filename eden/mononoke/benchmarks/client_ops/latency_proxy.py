#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""TCP proxy that adds latency to every request and counts round trips.

    latency_proxy.py --listen PORT --upstream HOST:PORT --delay-ms 1
    latency_proxy.py --listen PORT --upstream HOST:PORT --delay-ms 20-50 --control PORT

Stands between a server and its database or object store to model a network
between them. A "request" is a run of bytes from the client that follows
bytes from the upstream (or opens the connection): one query in the MySQL
protocol, one request on an HTTP/1.1 connection. Each request is held for
the delay (a range picks uniformly per request) and then forwarded in
order; responses are not delayed, so the delay is the added round-trip
time. Connection set-up is not delayed.

With --control, `GET /stats` on that loopback port returns the counters as
JSON, `GET /reset` zeroes them, and `GET /reset-peak` restarts the peak of
open connections from the current number. With --log, every request is appended to
a file with its arrival time.
"""

import argparse
import asyncio
import json
import random
import re
import time

HTTP_METHOD = re.compile(rb"^(GET|PUT|POST|HEAD|DELETE|PATCH) ([^ ]+)")
REQUEST_LOG = None


class Stats:
    def __init__(self):
        self.reset()
        self.open_connections = 0
        self.peak_open_connections = 0

    def reset(self):
        self.connections = 0
        self.requests = 0
        self.bytes_up = 0
        self.bytes_down = 0
        self.methods = {}
        self.delay_s = 0.0

    def as_dict(self):
        return {
            "connections": self.connections,
            "open_connections": self.open_connections,
            "peak_open_connections": self.peak_open_connections,
            "requests": self.requests,
            "bytes_up": self.bytes_up,
            "bytes_down": self.bytes_down,
            "methods": dict(self.methods),
            "injected_delay_s": round(self.delay_s, 3),
        }


STATS = Stats()


class Link:
    """One proxied connection."""

    def __init__(self, delay_range):
        self.delay_range = delay_range
        self.upstream_spoke = True
        self.shift = 0.0

    def request_delay(self):
        low, high = self.delay_range
        return low if low == high else random.uniform(low, high)


async def forward(queue, writer):
    loop = asyncio.get_running_loop()
    try:
        while True:
            item = await queue.get()
            if item is None:
                break
            due, data = item
            wait = due - loop.time()
            if wait > 0:
                await asyncio.sleep(wait)
            writer.write(data)
            await writer.drain()
    except (ConnectionError, OSError):
        pass
    finally:
        try:
            if writer.can_write_eof():
                writer.write_eof()
        except (ConnectionError, OSError):
            pass


async def upstream_leg(link, reader, writer):
    """client -> upstream, delayed per request."""
    loop = asyncio.get_running_loop()
    queue = asyncio.Queue()
    sender = asyncio.create_task(forward(queue, writer))
    try:
        while True:
            data = await reader.read(1 << 16)
            if not data:
                break
            if link.upstream_spoke:
                link.upstream_spoke = False
                link.shift = link.request_delay()
                STATS.requests += 1
                STATS.delay_s += link.shift
                match = HTTP_METHOD.match(data)
                if match:
                    method = match.group(1).decode()
                    STATS.methods[method] = STATS.methods.get(method, 0) + 1
                    if REQUEST_LOG:
                        target = match.group(2).decode(errors="replace")
                        REQUEST_LOG.write(f"{time.time():.4f} {method} {target}\n")
                elif REQUEST_LOG:
                    REQUEST_LOG.write(f"{time.time():.4f} - {len(data)}\n")
            STATS.bytes_up += len(data)
            queue.put_nowait((loop.time() + link.shift, data))
    except (ConnectionError, OSError):
        pass
    finally:
        queue.put_nowait(None)
        await sender


async def client_leg(link, reader, writer):
    """upstream -> client, not delayed."""
    try:
        while True:
            data = await reader.read(1 << 16)
            if not data:
                break
            link.upstream_spoke = True
            STATS.bytes_down += len(data)
            writer.write(data)
            await writer.drain()
    except (ConnectionError, OSError):
        pass
    finally:
        try:
            if writer.can_write_eof():
                writer.write_eof()
        except (ConnectionError, OSError):
            pass


async def handle(client_reader, client_writer, upstream, delay_range):
    STATS.connections += 1
    STATS.open_connections += 1
    STATS.peak_open_connections = max(STATS.peak_open_connections, STATS.open_connections)
    try:
        up_reader, up_writer = await asyncio.open_connection(*upstream)
    except OSError:
        STATS.open_connections -= 1
        client_writer.close()
        return
    link = Link(delay_range)
    try:
        await asyncio.gather(
            upstream_leg(link, client_reader, up_writer),
            client_leg(link, up_reader, client_writer),
        )
    finally:
        STATS.open_connections -= 1
        for writer in (client_writer, up_writer):
            try:
                writer.close()
            except (ConnectionError, OSError):
                pass


async def control(reader, writer):
    try:
        line = await reader.readline()
        while (await reader.readline()).strip():
            pass
        path = line.split()[1].decode() if len(line.split()) > 1 else ""
        if path.startswith("/reset-peak"):
            STATS.peak_open_connections = STATS.open_connections
        elif path.startswith("/reset"):
            STATS.reset()
        body = json.dumps(STATS.as_dict()).encode()
        writer.write(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
            + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
            + body
        )
        await writer.drain()
    except (ConnectionError, OSError):
        pass
    finally:
        writer.close()


def parse_delay(text):
    low, _, high = text.partition("-")
    low = float(low) / 1000
    return (low, float(high) / 1000 if high else low)


async def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--listen", type=int, required=True)
    parser.add_argument("--listen-host", default="127.0.0.1")
    parser.add_argument("--upstream", required=True, help="HOST:PORT")
    parser.add_argument("--delay-ms", default="0", help="N, or LOW-HIGH")
    parser.add_argument("--control", type=int, help="loopback port for /stats and /reset")
    parser.add_argument("--log", help="append a line per request: time, method, target")
    args = parser.parse_args()
    if args.log:
        global REQUEST_LOG
        REQUEST_LOG = open(args.log, "a", buffering=1)
    host, _, port = args.upstream.rpartition(":")
    delay_range = parse_delay(args.delay_ms)
    server = await asyncio.start_server(
        lambda r, w: handle(r, w, (host, int(port)), delay_range),
        args.listen_host,
        args.listen,
        backlog=1024,
    )
    servers = [server]
    if args.control:
        servers.append(await asyncio.start_server(control, "127.0.0.1", args.control))
    await asyncio.gather(*(s.serve_forever() for s in servers))


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
