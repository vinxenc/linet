#!/usr/bin/env python3
"""Instructions per request, which are much steadier than times, also on a shared machine.

    cargo build --release --manifest-path benchmark/Cargo.toml --bin routes
    python3 benchmark/instructions.py benchmark/target/release/routes

    # Before and after a change. `hello` answers every path the same way, without an `App`.
    python3 benchmark/instructions.py --only / old/hello new/hello

macOS counts the whole process with the kernel (`/usr/bin/time -l`), Linux only the process itself, with
valgrind. So compare numbers of the same system only. Prints Markdown: the median, and the spread
from the lowest to the highest. A run without requests is subtracted. Port 8080 must be free.
"""

import argparse
import os
import re
import signal
import socket
import statistics
import subprocess
import sys
import time

MAC = sys.platform == "darwin"
COUNTER = ["/usr/bin/time", "-l"] if MAC else ["valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null"]
RESULT = r"(\d+)\s+instructions retired" if MAC else r"Collected : (\d+)"
JSON = b'{"title":"a","tags":[1,2,3]}'
GET = "GET {} HTTP/1.1\r\nHost: a\r\n\r\n"
# Name, request, requests sent together, and whether each has a connection of its own.
LOADS = [
    ("/", GET.format("/"), 1, False),
    ("/ pipelined", GET.format("/"), 16, False),
    ("/ new connection", GET.format("/").replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n"), 1, True),
    ("/wait", GET.format("/wait"), 1, False),
    ("/param", GET.format("/param/42"), 1, False),
    ("/json", "POST /json HTTP/1.1\r\nHost: a\r\nContent-Type: application/json\r\n"
              f"Content-Length: {len(JSON)}\r\n\r\n{JSON.decode()}", 1, False),
    ("/stream", GET.format("/stream"), 1, False),
]


def connect():
    for _ in range(3000):
        try:
            client = socket.create_connection(("127.0.0.1", 8080), timeout=30)
            client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            return client
        except ConnectionRefusedError:
            time.sleep(0.01)
    raise SystemExit("the server does not start")


def read(client, size):
    while size > 0:
        data = client.recv(size)
        if not data:
            raise SystemExit("the server closed the connection")
        size -= len(data)


def first_answer(client, request):
    """Its length, which all others have too."""
    client.sendall(request)
    answer = b""
    while True:
        data = client.recv(65536)
        if not data:
            raise SystemExit("the server closed the connection")
        answer += data
        head, end, body = answer.partition(b"\r\n\r\n")
        length = re.search(rb"(?i)\r\ncontent-length: (\d+)", head)
        if end and (len(body) >= int(length[1]) if length else body.endswith(b"0\r\n\r\n")):
            break
    if not answer.startswith(b"HTTP/1.1 200 "):
        raise SystemExit(f"not a 200: {answer!r}")
    return len(answer)


def instructions(binary, request, together, new, count):
    server = subprocess.Popen(COUNTER + [binary], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    child = None
    try:
        with connect() as client:
            # With `time`, the server is its child. valgrind is the server.
            child = int(subprocess.check_output(["pgrep", "-P", str(server.pid)])) if MAC else server.pid
            size = first_answer(client, request)
            for _ in range(count // together):
                if new:
                    with connect() as other:
                        other.sendall(request)
                        read(other, size)
                        other.recv(1)
                else:
                    client.sendall(request * together)
                    read(client, size * together)
        os.kill(child, signal.SIGTERM if MAC else signal.SIGINT)
        errors = server.communicate(timeout=60)[1]
    finally:
        if server.poll() is None:
            if child:
                os.kill(child, signal.SIGKILL)
            server.kill()
            server.wait()
    return int(re.search(RESULT, errors)[1])


def positive(text):
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return number


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("servers", nargs="+")
    args.add_argument("--only", help="loads that start with this path")
    args.add_argument("--runs", type=positive, default=3 if MAC else 1)
    args.add_argument("--count", type=positive, default=16_000 if MAC else 1_600)
    args = args.parse_args()
    print("| Load |" + "".join(f" {server} |" for server in args.servers))
    print("| --- |" + " --- |" * len(args.servers))
    for name, request, together, new in LOADS:
        if args.only and name.split()[0] != args.only:
            continue
        count = args.count // 8 if new else args.count
        count = max(1, count // together) * together  # only whole batches are sent
        results = {server: [] for server in args.servers}
        for _ in range(args.runs):
            for server, values in results.items():  # in turns, so that a drift hits all
                run = lambda n: instructions(server, request.encode(), together, new, n)
                values.append((run(count) - run(0)) / count)
        cells = (f" {statistics.median(v):,.0f} (± {(max(v) - min(v)) / 2:,.0f}) |" for v in results.values())
        print(f"| {name} |" + "".join(cells), flush=True)


main()
