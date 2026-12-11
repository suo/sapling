#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""TCP proxy that adds latency to every round trip and counts them.

    latency_proxy.py --listen PORT --upstream HOST:PORT --delay-ms 1 --response-delay-ms 1
    latency_proxy.py --listen PORT --upstream HOST:PORT --delay-ms 10-20 \
        --method-delay-ms PUT=20-40 --method-delay-ms POST=20-40 --control PORT

Stands between a server and its database or object store to model a network
between them. A "request" is a run of bytes from the client that follows
bytes from the upstream (or opens the connection): one query in the MySQL
protocol, one request on an HTTP/1.1 connection. Each request is held for
--delay-ms (a range picks uniformly per request) and then forwarded in
order; an HTTP request whose method has a --method-delay-ms is held for
that instead. What the upstream sends is held for --response-delay-ms. A
new connection is held for one delay each way before anything is relayed,
as its TCP handshake would be.

With --control, `GET /stats` on that loopback port returns the counters as
JSON, `GET /reset` zeroes them, and `GET /reset-peak` restarts the peak of
open connections from the current number. With --log, every request is
appended to a file with its arrival time.
"""

import argparse
import asyncio
import heapq
import json
import random
import re
import threading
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


class Timers:
    """Wakes futures at their due time. The event loop's own timers are
    rounded up to a millisecond, which is the size of the delays here."""

    def __init__(self, loop):
        self.loop = loop
        self.heap = []
        self.count = 0
        self.changed = threading.Condition()
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        while True:
            with self.changed:
                while not self.heap:
                    self.changed.wait()
                due, _, future = self.heap[0]
                wait = due - time.monotonic()
                if wait > 0:
                    self.changed.wait(wait)
                    continue
                heapq.heappop(self.heap)
            self.loop.call_soon_threadsafe(self.wake, future)

    @staticmethod
    def wake(future):
        if not future.done():
            future.set_result(None)

    async def until(self, due):
        if due <= time.monotonic():
            return
        future = self.loop.create_future()
        with self.changed:
            self.count += 1
            heapq.heappush(self.heap, (due, self.count, future))
            if self.heap[0][2] is future:
                self.changed.notify()
        await future


class Delays:
    def __init__(self, request, response, by_method):
        self.request = request
        self.response = response
        self.by_method = by_method

    @staticmethod
    def pick(delay_range):
        low, high = delay_range
        return low if low == high else random.uniform(low, high)

    def for_request(self, method):
        return self.pick(self.by_method.get(method, self.request))


async def forward(timers, queue, writer):
    try:
        while True:
            item = await queue.get()
            if item is None:
                break
            due, data = item
            await timers.until(due)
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


class Link:
    """One proxied connection."""

    def __init__(self, timers, delays):
        self.timers = timers
        self.delays = delays
        self.upstream_spoke = True

    async def upstream_leg(self, reader, writer):
        """client -> upstream, delayed per request."""
        queue = asyncio.Queue()
        sender = asyncio.create_task(forward(self.timers, queue, writer))
        shift = 0.0
        try:
            while True:
                data = await reader.read(1 << 16)
                if not data:
                    break
                if self.upstream_spoke:
                    self.upstream_spoke = False
                    match = HTTP_METHOD.match(data)
                    method = match.group(1).decode() if match else None
                    shift = self.delays.for_request(method)
                    STATS.requests += 1
                    STATS.delay_s += shift
                    if method:
                        STATS.methods[method] = STATS.methods.get(method, 0) + 1
                        if REQUEST_LOG:
                            target = match.group(2).decode(errors="replace")
                            REQUEST_LOG.write(f"{time.time():.4f} {method} {target}\n")
                    elif REQUEST_LOG:
                        REQUEST_LOG.write(f"{time.time():.4f} - {len(data)}\n")
                STATS.bytes_up += len(data)
                queue.put_nowait((time.monotonic() + shift, data))
        except (ConnectionError, OSError):
            pass
        finally:
            queue.put_nowait(None)
            await sender

    async def client_leg(self, reader, writer):
        """upstream -> client, delayed by the response delay."""
        queue = asyncio.Queue()
        sender = asyncio.create_task(forward(self.timers, queue, writer))
        shift = 0.0
        try:
            while True:
                data = await reader.read(1 << 16)
                if not data:
                    break
                if not self.upstream_spoke:
                    self.upstream_spoke = True
                    shift = Delays.pick(self.delays.response)
                    STATS.delay_s += shift
                STATS.bytes_down += len(data)
                queue.put_nowait((time.monotonic() + shift, data))
        except (ConnectionError, OSError):
            pass
        finally:
            queue.put_nowait(None)
            await sender


async def handle(client_reader, client_writer, upstream, timers, delays):
    STATS.connections += 1
    STATS.open_connections += 1
    STATS.peak_open_connections = max(STATS.peak_open_connections, STATS.open_connections)
    try:
        up_reader, up_writer = await asyncio.open_connection(*upstream)
    except OSError:
        STATS.open_connections -= 1
        client_writer.close()
        return
    link = Link(timers, delays)
    try:
        handshake = Delays.pick(delays.request) + Delays.pick(delays.response)
        STATS.delay_s += handshake
        await timers.until(time.monotonic() + handshake)
        await asyncio.gather(
            link.upstream_leg(client_reader, up_writer),
            link.client_leg(up_reader, client_writer),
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
    parser.add_argument("--delay-ms", default="0", help="per request: N, or LOW-HIGH")
    parser.add_argument("--response-delay-ms", default="0", help="per response: N, or LOW-HIGH")
    parser.add_argument(
        "--method-delay-ms",
        action="append",
        default=[],
        metavar="METHOD=DELAY",
        help="for HTTP requests with this method, instead of --delay-ms",
    )
    parser.add_argument("--control", type=int, help="loopback port for /stats and /reset")
    parser.add_argument("--log", help="append a line per request: time, method, target")
    args = parser.parse_args()
    if args.log:
        global REQUEST_LOG
        REQUEST_LOG = open(args.log, "a", buffering=1)
    host, _, port = args.upstream.rpartition(":")
    by_method = {}
    for spec in args.method_delay_ms:
        method, _, delay = spec.partition("=")
        by_method[method.upper()] = parse_delay(delay)
    delays = Delays(parse_delay(args.delay_ms), parse_delay(args.response_delay_ms), by_method)
    timers = Timers(asyncio.get_running_loop())
    server = await asyncio.start_server(
        lambda r, w: handle(r, w, (host, int(port)), timers, delays),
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
