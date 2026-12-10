#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
Reach the servers of a private deployment from a machine outside its network.

    kube-tunnel.py listen [-n NAMESPACE] [--pod POD] [ADDR:]PORT=HOST:PORT ...
    kube-tunnel.py relay ADDR:PORT=ADDR:PORT ...

listen: each connection to ADDR:PORT (127.0.0.1 unless given) is carried by a
`kubectl exec` of its own to POD, and from there to HOST:PORT. POD is any pod of the cluster
that has python3 and may reach the servers: one that runs the tools image, in
a namespace the chart's network policy admits. Unlike `kubectl port-forward`,
a connection that ends badly takes no other with it, no server pod is picked
when the tunnel starts, and the connection arrives as any client's does: by
the server's name, through the network policy.

relay: plain TCP relays. For a container whose network gives the deployment's
names an address of their own and port 443, when the machine itself cannot
(no root): see the operator README, "Test from outside the network".

It carries bytes: TLS runs between the client and the server.
"""

import argparse
import asyncio
import sys

# Runs in the pod: joins stdin and stdout to one TCP connection.
IN_POD = """
import os, socket, sys, threading
s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=30)
s.settimeout(None)
def up():
    try:
        while data := os.read(0, 65536):
            s.sendall(data)
        s.shutdown(socket.SHUT_WR)
    except OSError:
        pass
threading.Thread(target=up, daemon=True).start()
try:
    while data := s.recv(65536):
        view = memoryview(data)
        while view:
            view = view[os.write(1, view):]
except OSError:
    pass
"""


async def copy(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except (ConnectionError, OSError):
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass


async def through_exec(args, target, reader, writer):
    host, port = target
    proc = await asyncio.create_subprocess_exec(
        args.kubectl, "-n", args.namespace, "exec", "-i", args.pod, "--",
        "python3", "-c", IN_POD, host, port,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )  # fmt: skip

    async def errors():
        text = (await proc.stderr.read()).decode(errors="replace").strip()
        if text and args.verbose:
            print(f"{host}:{port}: {text[-300:]}", file=sys.stderr, flush=True)

    up = asyncio.create_task(copy(reader, proc.stdin))
    await asyncio.gather(copy(proc.stdout, writer), errors())
    up.cancel()
    if proc.returncode is None:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
    await proc.wait()


async def direct(target, reader, writer):
    try:
        up_reader, up_writer = await asyncio.open_connection(*target)
    except OSError:
        writer.close()
        return
    await asyncio.gather(copy(reader, up_writer), copy(up_reader, writer))


async def serve(args):
    servers = []
    for spec in args.map:
        listen, _, target = spec.partition("=")
        host, _, port = target.rpartition(":")
        if not host or not port.isdigit():
            sys.exit(f"{spec}: expected LISTEN=HOST:PORT")
        address, _, listen_port = listen.rpartition(":")
        address = address or "127.0.0.1"
        if args.command == "listen":
            handler = lambda r, w, t=(host, port): through_exec(args, t, r, w)  # noqa: E731
        else:
            handler = lambda r, w, t=(host, int(port)): direct(t, r, w)  # noqa: E731
        servers.append(await asyncio.start_server(handler, address, int(listen_port)))
        print(f"{address}:{listen_port} -> {target}", flush=True)
    await asyncio.gather(*(s.serve_forever() for s in servers))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    listen = sub.add_parser("listen", help="local ports, each connection through its own kubectl exec")
    listen.add_argument("-n", "--namespace", default="default")
    listen.add_argument("--pod", default="tunnel", help="a pod with python3 that may reach the servers")
    listen.add_argument("--kubectl", default="kubectl")
    listen.add_argument("-v", "--verbose", action="store_true", help="print what kubectl says")
    listen.add_argument("map", nargs="+", metavar="[ADDR:]PORT=HOST:PORT")
    relay = sub.add_parser("relay", help="plain TCP relays")
    relay.add_argument("map", nargs="+", metavar="ADDR:PORT=ADDR:PORT")
    try:
        asyncio.run(serve(parser.parse_args()))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
