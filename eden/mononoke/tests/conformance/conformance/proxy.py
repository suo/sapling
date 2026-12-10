# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""A fault-injecting HTTP proxy for one client.

Clients are pointed at it with their ordinary proxy setting, so TLS still
runs end to end and the server sees a normal connection that is slow, or
that dies part-way through an upload.
"""

from __future__ import annotations

import socket
import struct
import threading
import time
from urllib.parse import urlsplit

CHUNK = 16 * 1024


class FaultProxy:
    def __init__(self, *, upload_bps: int | None = None, cut_after: int | None = None):
        """`upload_bps` throttles client-to-server bytes per connection;
        `cut_after` resets a connection once it has uploaded that many."""
        self.upload_bps = upload_bps
        self.cut_after = cut_after
        self.uploaded = 0
        self.cut = threading.Event()
        self._lock = threading.Lock()
        self._closed = False
        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._listener.bind(("127.0.0.1", 0))
        self._listener.listen(64)
        self.url = "http://127.0.0.1:%d" % self._listener.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self._closed = True
        self._listener.close()

    def __enter__(self) -> "FaultProxy":
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def wait_uploaded(self, size: int, timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.uploaded >= size:
                return True
            time.sleep(0.05)
        return False

    def _accept(self) -> None:
        while not self._closed:
            try:
                client, _ = self._listener.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(client,), daemon=True).start()

    def _serve(self, client: socket.socket) -> None:
        upstream = None
        try:
            head = b""
            while b"\r\n\r\n" not in head:
                data = client.recv(CHUNK)
                if not data:
                    return
                head += data
            request, rest = head.split(b"\r\n\r\n", 1)
            method, target, _ = (
                request.split(b"\r\n")[0].decode("latin-1").split(" ", 2)
            )
            if method == "CONNECT":
                host, _, port = target.rpartition(":")
                upstream = socket.create_connection(
                    (host.strip("[]"), int(port)), timeout=30
                )
                client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
                pending = rest
            else:
                # Plain HTTP: servers accept the absolute-form request as is.
                parts = urlsplit(target)
                upstream = socket.create_connection(
                    (parts.hostname, parts.port or 80), timeout=30
                )
                pending = head
            upstream.settimeout(None)
            down = threading.Thread(
                target=self._pump_down, args=(upstream, client), daemon=True
            )
            down.start()
            if self._pump_up(client, upstream, pending):
                # The client finished sending; let the response through.
                down.join(timeout=600)
        except (OSError, ValueError):
            pass
        finally:
            for sock in (client, upstream):
                if sock is not None:
                    try:
                        sock.close()
                    except OSError:
                        pass

    def _pump_down(self, upstream: socket.socket, client: socket.socket) -> None:
        try:
            while True:
                data = upstream.recv(CHUNK)
                if not data:
                    break
                client.sendall(data)
        except OSError:
            pass
        finally:
            try:
                client.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def _pump_up(
        self, client: socket.socket, upstream: socket.socket, pending: bytes
    ) -> bool:
        """Forward the client's bytes; false when the connection was cut."""
        sent = 0
        while True:
            data = pending or client.recv(CHUNK)
            pending = b""
            if not data:
                upstream.shutdown(socket.SHUT_WR)
                return True
            if self.cut_after is not None and sent + len(data) >= self.cut_after:
                self.cut.set()
                # Reset both sides, as a dropped network path would.
                linger = struct.pack("ii", 1, 0)
                for sock in (client, upstream):
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, linger)
                return False
            upstream.sendall(data)
            sent += len(data)
            with self._lock:
                self.uploaded += len(data)
            if self.upload_bps:
                time.sleep(len(data) / self.upload_bps)
