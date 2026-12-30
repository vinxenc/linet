"""Instructions per request of the Feed API, compared with the same routes written by hand (`by_hand`).

    cargo build --release -p feed-api
    DATABASE_URL=... python3 examples/feed-api/cpu.py

Only on macOS, whose `/usr/bin/time -l` counts the instructions of a process. One worker, 16 requests
at a time on one connection, median of 3 runs. A run without requests is subtracted. Takes a minute.
"""

import base64
import contextlib
import hashlib
import hmac
import json
import os
import re
import signal
import socket
import statistics
import subprocess
import time

TARGET = os.path.join(
    os.environ.get("CARGO_TARGET_DIR") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../target"),
    "release",
)
SECRET = "million-users-challenge"
PORT = 3930
PIPELINE = 16
ENV = {**os.environ, "JWT_SECRET": SECRET, "PORT": str(PORT), "EXTRA_PORT": str(PORT + 1), "WORKERS": "1", "DB_POOL": "1"}


def token():
    b64 = lambda data: base64.urlsafe_b64encode(data).rstrip(b"=")
    claims = {"sub": "1", "username": "golden_ember_1", "exp": int(time.time()) + 3600}
    text = b64(b'{"alg":"HS256","typ":"JWT"}') + b"." + b64(json.dumps(claims).encode())
    return (text + b"." + b64(hmac.new(SECRET.encode(), text, hashlib.sha256).digest())).decode()


def connect():
    for _ in range(500):
        try:
            return socket.create_connection(("127.0.0.1", PORT), timeout=10)
        except ConnectionRefusedError:
            time.sleep(0.01)
    raise SystemExit("the server does not start")


def read(stream, size):
    data = stream.read(size)
    if len(data) < size:
        raise SystemExit("the server closed the connection")
    return data


def read_answer(stream):
    head = b""
    while not head.endswith(b"\r\n\r\n"):
        head += read(stream, 1)
    return head + read(stream, int(re.search(rb"(?i)\r\ncontent-length: (\d+)", head)[1]))


def instructions(binary, request, count):
    server = subprocess.Popen(
        ["/usr/bin/time", "-l", os.path.join(TARGET, binary)],
        env=ENV, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
        start_new_session=True,  # a group of its own, to end all of it
    )
    try:
        with connect() as client, client.makefile("rb") as stream:
            time.sleep(0.4)  # for the connection to Postgres
            client.sendall(request)
            answer = read_answer(stream)
            for _ in range(count // PIPELINE):
                client.sendall(request * PIPELINE)
                read(stream, len(answer) * PIPELINE)  # all have the same length
            child = int(subprocess.check_output(["pgrep", "-P", str(server.pid)]))
            os.kill(child, signal.SIGTERM)
            errors = server.communicate()[1]
    finally:
        if server.poll() is None:
            with contextlib.suppress(PermissionError):  # macOS, if it has just ended by itself
                os.killpg(server.pid, signal.SIGKILL)
            server.wait()
    return int(re.search(r"(\d+)\s+instructions retired", errors)[1]), answer[9:12].decode()


def main():
    auth = f"Content-Length: 0\r\nAuthorization: Bearer {token()}\r\n"
    for line, headers, count in [
        ("GET /posts/1", "", 32_000),
        ("GET /nope", "", 80_000),
        ("POST /posts/1/like", "Content-Length: 0\r\n", 80_000),
        ("GET /posts/abc", "", 80_000),
        ("POST /posts/abc/like", auth, 80_000),
    ]:
        request = f"{line} HTTP/1.1\r\nHost: a\r\n{headers}\r\n".encode()
        runs = {"by_hand": [], "feed-api": []}
        for _ in range(3):
            for binary, results in runs.items():
                (all_, status), (start, _) = (instructions(binary, request, n) for n in (count, 0))
                results.append((all_ - start) / count)
        hand, app = (statistics.median(r) for r in runs.values())
        spread = max((max(r) - min(r)) / statistics.median(r) for r in runs.values())
        print(f"{status} {line}: by hand {hand:.0f}, App {app:.0f}, {app / hand - 1:+.1%} (spread {spread:.1%})", flush=True)


main()
