# Benchmarks

All results are recorded in this file, one section per benchmark. For each run, write down the
machine, the versions, and the CPU and memory limits of the server.

| Benchmark | What it measures | Script |
| --- | --- | --- |
| [Instructions](#instructions-per-request) | Instructions per request, for each layer | `instructions.py` |
| [Large bodies](#large-bodies-streams-and-middleware) | CPU time of what the others do not send | – |
| [helloworld](#helloworld) | HTTP/1.1 overhead only: no routing, body or database. Also [with TLS](#with-and-without-tls) | `helloworld.sh` |
| [idle-connections](#idle-connections) | Memory per silent keep-alive connection, also [with TLS](#idle-connections-with-and-without-tls) | `idle_connections.sh` |
| [feed-api](#feed-api) | A small API with routes, JSON, JWT and Postgres | `feed_api.sh` |

## Instructions per request

`benchmark/instructions.py` counts instructions instead of time, so it finds small changes also on a laptop or in CI. Each load
is a layer: `/wait` has a handler that is woken once, `/param` a decoded parameter, `/json` a body that is parsed and sent back, and
`/stream` a chunked body. The server is `src/bin/routes.rs` with one worker. 2026-12-31, arm64:

| Load | Linux, callgrind: without the kernel | macOS on an M2: with the kernel |
| --- | --- | --- |
| `/` | 5,458 | 56,721 |
| `/`, 16 at a time | 2,557 | 6,784 |
| `/`, a new connection each | 10,867 | 129,269 |
| `/wait` | 6,217 | 67,019 |
| `/param` | 6,839 | 58,143 |
| `/json` | 12,935 | 66,994 |
| `/stream` | 7,134 | 59,448 |

On macOS the runs differ by less than 0.5%. Most of the work without pipelining is in the kernel. Compare only numbers of the same
system and compiler.

## Large bodies, streams and middleware

CPU time of the server per request, before (95adfe0) and after the changes of 2027-01-01: see the end of
the list of optimizations in `ROADMAP.md`. One worker, and a load client of our own; median of 7 runs in turns (9 for uploads, 3 on macOS).
Linux is a container in OrbStack on an M2, with the server on a CPU of its own.

| Request | Linux, before | after | macOS, before | after |
| --- | --- | --- | --- | --- |
| 16 KiB answer | 6.6 µs | 6.8 µs | – | – |
| 32 KiB answer | 8.1 µs | 7.3 µs | 14.6 µs | 13.8 µs |
| 100 KiB answer | 12.1 µs | 8.1 µs (-33%) | 23.4 µs | 20.8 µs (-11%) |
| 1 MiB answer | 70 µs | 50 µs (-28%) | 114 µs | 92 µs (-19%) |
| 64 MiB stream | 21.3 ms | 18.2 ms (-15%) | 56.9 ms | 42.2 ms (-26%) |
| 1 MiB upload | 100 µs | 90 µs (-10%) | 182 µs | 164 µs (-10%) |
| 1 MiB upload, 3 connections | 116 µs | 110 µs (-5%) | – | – |
| `cors` and two async middleware, without sockets | 380 ns | 305 ns (-20%) | 596 ns | 447 ns (-25%) |

The ranges of the runs overlap for 16 and 32 KiB, and for the upload with 3 connections. `/` takes 0.1 to
0.2% more instructions than before, also with new connections, and less than 1% more with pipelining. But with 64
connections of `wrk`, pipelined ones take 3 to 4% more CPU time: see [what made linet slower](#what-made-linet-slower).
With TLS, large answers take the same time within 3%: encryption is most of it. A handler that adds headers itself, without middleware, takes 1 to 4% longer (without sockets).

## helloworld

`GET /` answered with the 13 bytes `Hello, World!` as plain text, by linet, hyper, actix-web,
ntex (tokio backend) and uWebSockets. Three loads: requests with only `Host`, with and without HTTP
pipelining, and requests with the 13 headers of a browser, without pipelining.

### Environment

| | |
| --- | --- |
| Machine | MacBook with Apple M2 (4 performance + 4 efficiency cores), 16 GB RAM, macOS 27.2.1 |
| Docker | OrbStack, one Linux VM (arm64) |
| Server limits | **1 CPU, 2 GiB RAM** and **2 CPUs, 4 GiB RAM**: `--cpuset-cpus`, `--memory`, no swap |
| Server workers | One per CPU |
| Load | `wrk` in its own container on the other CPUs, two threads per server CPU, over loopback |

### How to read the tables

- Requests/s is the limit of a server only if **Server CPU** is near 100% per CPU. If **wrk CPU** is
  near its maximum (100% per thread) instead, the server could do more.
- Peak RSS is the memory of the server process, without the socket buffers of the kernel.
- No latency with pipelining: `wrk` drops samples there and reports wrong percentiles.
- `linet` is `examples/http1.rs`, the HTTP layer alone. An `App` with one route and no plugins takes 1659 ns of CPU time per
  request instead of 1522, and 315 instead of 197 with pipelining (2027-01-02, median of 6 runs of 1s in turns).
- A laptop VM: macOS may move the CPUs between fast and slow cores. Compare servers within one
  table, not with numbers from other machines.

### Results: 2027-01-02 with 1 CPU, 2026-12-24 with 2 CPUs

Docker had only 4 CPUs on 2027-01-02, too few for a server with 2 and `wrk`. So the tables with 2 CPUs are
older: linet had no bodies, timeouts or async handlers yet, and there was no load with 13 headers.

What the tables show:

- **1 CPU, without pipelining:** linet and uWebSockets are equally fast, and 15% ahead of hyper, the next one.
- **1 CPU, with pipelining:** linet is first, 27% ahead of uWebSockets and 79% ahead of hyper.
- **1 CPU, 13 headers:** linet is first, 6% ahead of uWebSockets and 46% ahead of actix-web, the next one.
- **2 CPUs:** linet is first in both, but only 3% ahead of uWebSockets without pipelining. With pipelining it
  used only 173% of its 200%, so its number is a lower bound.
- With 2 CPUs every server had runs far slower than its others. The cause is not known.

linet over time, requests/s. Between the runs the other servers moved by less than 4% with 1 CPU,
and by up to 7% with 2 CPUs:

| Change | 1 CPU | 1 CPU, pipelining 16 | 2 CPUs | 2 CPUs, pipelining 16 |
| --- | --- | --- | --- | --- |
| First version of M1 | 595372 | 6406686 | 971764 | 7660251 |
| No second read per request, input not copied | 772052 (+30%) | 6491208 (+1%) | 1084479 (+12%) | 7773093 (+1%) |
| `httparse` instead of our own parser | 705771 (-9%) | 6542409 (+1%) | 1088279 (0%) | 7704354 (-1%) |
| Bodies, timeouts, async handlers, owned `Request`, `App` (8c93d31) | 593645 (-16%) | 3365058 (-49%) | – | – |
| Three optimizations (40abfe0) | 679659 (+14%) | 4905924 (+46%) | – | – |
| Vectorized search for a bare LF (1bb2786) | 694884 (+2%) | 5622180 (+15%) | – | – |
| The address of the client, TLS and more (d11f21e, 2027-01-01) | 634708 (-9%) | 5119111 (-9%) | – | – |
| Plugins (2027-01-02) | 647113 (+2%) | 5049552 (-1%) | – | – |

The row of `httparse` also changed how linet is built (the `hello` example). Built in the same way and run in
turns, `httparse` costs about 6% with 1 CPU without pipelining, and nothing with it. Not filling the
header array first (`parse_with_uninit_headers`) would win back 2 to 3%; linet does that since
2026-12-28.

The optimizations one by one (2026-12-28). CPU time of the server per request, median and range of 5
runs of 1s in turns, 1 CPU, 64 connections, `wrk` with 2 threads on the other 3 CPUs:

| linet | No pipelining | Pipelining 16 |
| --- | --- | --- |
| c128bc9, 2026-12-24, without bodies and timeouts | 1374 ns (1364 – 1404) | 154 ns (152 – 161) |
| 14ddfd6, before the optimizations | 1668 ns (1660 – 1729) | 298 ns (294 – 307) |
| 1. Look up the bytes of `Host` in a table | 1576 ns (1566 – 1590) | 224 ns (222 – 224) |
| 2. Let a timer fire early instead of moving it | 1531 ns (1505 – 1543) | 263 ns (260 – 264) |
| 3. `Content-Length` without `write!` | 1456 ns (1448 – 1471) | 201 ns (199 – 205) |
| Tried, not kept: one allocation for the head and the places of its headers | 1450 ns (1447 – 1469) | 193 ns (191 – 197) |

Row 2 is slower with pipelining only because of `write!`, which row 3 removes: in some builds it takes 37 ns
more, whatever the change was. The same made the first optimization look better than it is.

The search for a bare LF, a `&&` in `has_bare_lf` that kept the compiler from vectorizing it, costs most with
many headers, which no benchmark sent before. Measured in the same way, but with runs of 2s:

| linet | No pipelining | Pipelining 16 | 13 headers |
| --- | --- | --- | --- |
| ac59391, before | 1458 ns (1456 – 1473) | 206 ns (203 – 207) | 2352 ns (2336 – 2368) |
| 1bb2786, `&` instead of `&&` | 1427 ns (1410 – 1445) | 177 ns (175 – 195) | 1790 ns (1767 – 1815) |

#### What made linet slower

Old versions, built again with the same compiler (2027-01-01). CPU time of the server per request, median and range of 6 runs of 1s
in turns, in two rounds of their own, 1 CPU, 64 connections:

| linet | No pipelining | Pipelining 16 |
| --- | --- | --- |
| Round 1: 1bb2786, 2026-12-28 | 1486 ns (1454 – 1496) | 175 ns (168 – 182) |
| 95adfe0 | 1541 ns (1521 – 1617) | 191 ns (190 – 196) |
| d11f21e, large bodies and shared headers | 1567 ns (1546 – 1585) | 197 ns (195 – 198) |
| Round 2: 9e34455 | 1479 ns (1464 – 1505) | 175 ns (169 – 183) |
| 2b8d2f4, `req.ip`, `accept_policy`, IPv6, check of headers | 1549 ns (1537 – 1581) | 191 ns (184 – 199) |
| 95adfe0 | 1546 ns (1540 – 1557) | 190 ns (186 – 192) |
| d11f21e | 1556 ns (1538 – 1574) | 197 ns (192 – 202) |

- 1bb2786 got 662225 requests/s that day, not 694884: so about half of the 9% in the table above is the machine.
- 2b8d2f4 costs most, 5% and 9%, and d11f21e 3 to 4% more with pipelining. Which lines do that is not known.
- Since `req.ip` is a plugin and not in use here, it is 1522 ns instead of 1561 without pipelining, and 197 instead of 201
  with it, where the ranges overlap (2027-01-02, 6 runs in turns). For an `App` nothing changed: 1657 and 1659 ns.

The same servers on macOS itself, without Docker (2026-12-27): older versions of linet were built again,
so that this table compares them under the same conditions. Not comparable with the tables from
Docker. One worker each, at 97 to 100% of its CPU; a load client of our own (3 threads, 66
connections), because `wrk` was not installed; on battery. Requests/s, median of 5 runs of 1s in turns:

| Server | No pipelining | Pipelining 16 |
| --- | --- | --- |
| linet 1548523, our own parser | 193523 | 2599928 |
| linet 4deed23, `httparse` | 194783 | 2508649 (-4%) |
| linet 6a59509, with M2 and the router | 196210 | 2267086 (-10%) |
| linet, `Request` owns its bytes | 196103 | 2102085 (-7%) |
| uWebSockets v20.81.0 | 195005 | 1835291 |
| hyper 1.13.1 | 192129 | 1581028 |
| actix-web 4.24.2 | 182342 | 1162069 |
| ntex 4.13.4 | 193681 | 1702739 |

uWebSockets was measured right after the others, in turns with three of them, which came out within 1%
of the table. It ran one app instead of one per CPU, because `uws.cpp` counts the CPUs with a function
of Linux.

Without pipelining the system calls of macOS take almost all of the time, so the servers hardly differ.

CPU time of the server per request, before and after `Request` owns its bytes (2026-12-27, 6a59509
and the change on top of it). Not comparable with the other tables: the VM had only 2 CPUs, one for the
server and one for `wrk` with one thread, so `wrk` was the limit in the first two rows. Median and
range of 5 runs of 2s in turns, 64 connections:

| Request | Before | After |
| --- | --- | --- |
| `Host` only | 1790 ns (1764 – 1821) | 1806 ns (1781 – 1817), +1%, within the spread |
| `Host` only, pipelining 16 | 251 ns (246 – 255) | 264 ns (260 – 265), +5% |
| 13 headers | 1868 ns (1839 – 1930) | 1891 ns (1879 – 1903), +1%, within the spread |

- 1 CPU: date 2027-01-02, linet d11f21e with the plugins of the next commit, none of them in use. Docker host with 4 CPUs
  and 8034 MiB, Linux 7.3.7-orbstack aarch64, on battery
- 2 CPUs: date 2026-12-24, linet 4deed23, Docker host with 8 CPUs and 5992 MiB, Linux
  7.2.12-orbstack-00394-gbecdd6130068 aarch64
- rustc 1.100.1 (20ddd0171 2026-11-25)
- actix-web 4.24.2
- hyper 1.13.1
- ntex 4.13.4
- uWebSockets v20.81.0
- 64 connections, median of 5 runs of 2s after 1s of warm-up, order rotated

#### 1 CPU, 2 GiB RAM, pipelining 1 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 647113 | 638441 – 654889 | 94 / 629 | 98% | 168% | 2 MiB | 0 |
| hyper | 564398 | 560539 – 564746 | 108 / 1380 | 97% | 148% | 3 MiB | 0 |
| actix | 468168 | 454602 – 473874 | 134 / 1330 | 97% | 128% | 4 MiB | 0 |
| ntex | 477676 | 466469 – 479408 | 129 / 175 | 98% | 121% | 6 MiB | 0 |
| uws | 645674 | 630618 – 653348 | 88 / 190 | 97% | 167% | 3 MiB | 0 |

#### 1 CPU, 2 GiB RAM, pipelining 16 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 5049552 | 4970833 – 5072837 | – | 99% | 182% | 2 MiB | 0 |
| hyper | 2816939 | 2797882 – 2848271 | – | 99% | 117% | 3 MiB | 0 |
| actix | 1928449 | 1832145 – 1930607 | – | 97% | 73% | 5 MiB | 0 |
| ntex | 2474464 | 2434652 – 2491461 | – | 100% | 85% | 6 MiB | 0 |
| uws | 3983291 | 3932249 – 4101536 | – | 99% | 170% | 3 MiB | 0 |

#### 1 CPU, 2 GiB RAM, 13 headers (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 547037 | 534226 – 549641 | 112 / 950 | 97% | 151% | 2 MiB | 0 |
| hyper | 373160 | 365082 – 383418 | 170 / 198 | 98% | 104% | 3 MiB | 0 |
| actix | 374801 | 362773 – 383030 | 169 / 202 | 99% | 102% | 5 MiB | 0 |
| ntex | 374285 | 368747 – 377907 | 162 / 231 | 99% | 99% | 6 MiB | 0 |
| uws | 515372 | 509669 – 518819 | 113 / 241 | 97% | 155% | 3 MiB | 0 |

#### 2 CPUs, 4 GiB RAM, pipelining 1 (wrk: 4 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 1088279 | 852518 – 1101789 | 41 / 153 | 197% | 386% | 2 MiB | 0 |
| hyper | 976339 | 943391 – 987521 | 48 / 1090 | 197% | 351% | 3 MiB | 0 |
| actix | 810546 | 326590 – 857907 | 66 / 407 | 198% | 321% | 4 MiB | 0 |
| ntex | 834185 | 430698 – 869292 | 56 / 722 | 198% | 303% | 6 MiB | 0 |
| uws | 1052301 | 644819 – 1074267 | 42 / 485 | 193% | 364% | 3 MiB | 0 |

#### 2 CPUs, 4 GiB RAM, pipelining 16 (wrk: 4 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 7704354 | 7572565 – 7892617 | – | 173% | 341% | 2 MiB | 0 |
| hyper | 5626662 | 3857594 – 6210937 | – | 192% | 297% | 3 MiB | 0 |
| actix | 3767280 | 1600926 – 3950860 | – | 194% | 163% | 5 MiB | 0 |
| ntex | 4721257 | 3542842 – 4775274 | – | 199% | 186% | 6 MiB | 0 |
| uws | 7261267 | 3460106 – 7444129 | – | 191% | 372% | 3 MiB | 0 |

### With and without TLS

`linet` is `examples/http1.rs`, `linet-tls` is `examples/http1_tls.rs` (until 2026-12-31 `hello.rs` and `https.rs`): the same handler and build, behind `Tls`.

```sh
SERVERS="linet linet-tls" LIMITS=1:2 benchmark/helloworld.sh
```

Results of 2026-12-31, 1 CPU. The CPU time per request is the server CPU divided by the requests/s:

| Load | Requests/s with TLS | CPU time per request |
| --- | --- | --- |
| `Host` only | -17% | 1.50 → 1.83 µs |
| `Host` only, pipelining 16 | -29% | 0.19 → 0.26 µs |
| 13 headers | -23% | 1.80 → 2.37 µs |

- This is the cost of the records only. The 64 connections stay open, so handshakes, which cost far more
  than a request, are not measured.
- `wrk` encrypts too, with OpenSSL. It had CPU left (185% of 200% at most), so the server was the limit.
- The p99 is not reliable here: that of `linet` was 122 and 135 µs on 2026-12-28, and now 320 and 1710 µs.
  Nothing else in this section depends on it.

- linet e4b0f62, with the scripts and `examples/https.rs` of the next commit
- Linux 7.3.7-orbstack aarch64, rustc 1.100.1 (20ddd0171 2026-11-25), rustls 0.23.49, aws-lc-rs 1.20.0
- TLS 1.3 with `TLS_AES_256_GCM_SHA384`, as `openssl s_client` in the same image negotiates it
- Docker host: 4 CPUs, 8034 MiB in total; on battery; a Postgres of another project, almost idle, ran beside it
- 64 connections, median of 5 runs of 2s after 1s of warm-up, order rotated

#### 1 CPU, 2 GiB RAM, pipelining 1, TLS (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 645157 | 643466 – 656290 | 94 / 320 | 97% | 168% | 2 MiB | 0 |
| linet-tls | 535389 | 520410 – 554056 | 113 / 713 | 98% | 185% | 4 MiB | 0 |

#### 1 CPU, 2 GiB RAM, pipelining 16, TLS (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 5261341 | 5085859 – 5383188 | – | 99% | 186% | 2 MiB | 0 |
| linet-tls | 3723854 | 3685557 – 3796690 | – | 98% | 178% | 4 MiB | 0 |

#### 1 CPU, 2 GiB RAM, 13 headers, TLS (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 534191 | 512493 – 544856 | 114 / 1710 | 96% | 147% | 2 MiB | 0 |
| linet-tls | 413205 | 393384 – 423299 | 148 / 243 | 98% | 168% | 4 MiB | 0 |

## idle-connections

A client opens 10 000, then 50 000 connections, sends one `GET /` on each, and leaves them open.
The growth of the server process (RSS), divided by the number of connections, is the result. At the
end every connection is used again, to prove that the server kept them all.

### Environment

The machine and Docker are those of [helloworld](#helloworld).

| | |
| --- | --- |
| Server limits | **1 CPU, 2 GiB RAM**: `--cpuset-cpus`, `--memory`, no swap |
| Client | `idle_client` in its own container on the other CPUs, over loopback |
| Changed settings | Longer keep-alive timeouts for linet (since it has one), actix, ntex and uWebSockets, and higher connection limits for actix and ntex: by default they close these connections |

Kernel memory (socket buffers) is not included: OrbStack does not count it per container. It is
needed by every server, and was about 4 KB per socket in the M0 prototype.

### Results: 2027-01-02, the other servers 2027-01-01

linet needs 18% less memory than uWebSockets per connection. hyper and actix need about 50 times as much as linet, ntex
63 times. Until 2026-12-24 linet needed 135 B: since then it got bodies, timeouts and async handlers. With the
plugin `ClientIp` it is 16 B more: 225 B instead of 209 with 30 000 connections.

- linet d11f21e with the plugins of the next commit, none of them in use
- Linux 7.3.7-orbstack aarch64, rustc 1.100.1 (20ddd0171 2026-11-25)
- actix-web 4.24.2
- hyper 1.13.1
- ntex 4.13.4
- uWebSockets v20.81.0
- Docker host: 4 CPUs, 8034 MiB in total
- Median of 3 runs

#### 1 CPU, 2 GiB RAM, 10000 idle connections

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 208 B | 207 – 208 |
| hyper | 10651 B | 10651 – 10651 |
| actix | 10252 B | 10252 – 10252 |
| ntex | 13083 B | 13080 – 13083 |
| uws | 255 B | 255 – 255 |

#### 1 CPU, 2 GiB RAM, 50000 idle connections

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 208 B | 207 – 208 |
| hyper | 10649 B | 10649 – 10649 |
| actix | 11297 B | 11297 – 11297 |
| ntex | 13079 B | 13077 – 13080 |
| uws | 255 B | 255 – 255 |

### Idle connections with and without TLS

```sh
SERVERS="linet linet-tls" benchmark/idle_connections.sh
```

Results of 2026-12-31. A connection with TLS needs 3.9 KB, 3.7 KB more than one without. What takes them is
not measured.

- linet b0cb4a1, with the client of the next commit
- Linux 7.3.7-orbstack aarch64, rustc 1.100.1 (20ddd0171 2026-11-25), rustls 0.23.49, aws-lc-rs 1.20.0
- Docker host: 4 CPUs, 8034 MiB in total
- TLS 1.3, a full handshake for every connection
- Median of 3 runs. The client then used one address for all connections, and Linux needed 2 ms for each
  after about 32000. It uses several now; one run with that gave the same numbers in a fraction of the time.

#### 1 CPU, 2 GiB RAM, 10000 idle connections, TLS

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 208 B | 208 – 208 |
| linet-tls | 3929 B | 3929 – 3930 |

#### 1 CPU, 2 GiB RAM, 50000 idle connections, TLS

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 207 B | 207 – 208 |
| linet-tls | 3919 B | 3919 – 3920 |

## feed-api

`examples/feed-api` against other servers of the same API, the one of the
[million-users-challenge](https://github.com/arjaythedev/million-users-challenge): five routes, JSON, JWT and
Postgres. All of them pass its 42 tests, which the script runs first.

| Server | What it is |
| --- | --- |
| linet | `examples/feed-api`: `App`, tokio-postgres |
| axum | `examples/rust` of the challenge: axum, SQLx |
| gin | `examples/go`: Gin, pgx |
| fastify | `examples/node`: Fastify, node-postgres |
| aspnet | `examples/csharp`: ASP.NET Core, Npgsql |
| tokio-by-hand | `submissions/rust-tokio-unorig-username`: no framework, HTTP by hand on tokio, tokio-postgres |
| c-epoll | `submissions/c-epoll-unorig-username`: no framework, HTTP and Postgres protocol by hand; shares first place in the challenge |

### Environment

The machine and Docker are those of [helloworld](#helloworld); on battery.

| | |
| --- | --- |
| Server limits | **1 CPU, 2 GiB RAM**, no swap |
| Postgres | 18, on 2 other CPUs, with the settings of the challenge but less memory; a new copy of the seed for each run |
| Load | On the fourth CPU, over loopback. First `mload` of the challenge: 10 000 users with a connection each, who think half as long as by default. Then `wrk` |
| Connections to Postgres | 8 for linet and the frameworks; tokio-by-hand always has 128, c-epoll 64 |
| Compression | Not asked for, because linet has none |
| Compiler flags | `target-cpu=native` for all servers in Rust and C, as in the challenge |

### How to read the tables

- With the users, every server gets the same load, which all of them can hold. So compare the CPU time per
  request, but only at the same load: all servers need much less per request when there is more to do at once (see the
  table with 20 000 users). The CPUs are mostly idle here, so probably much of it is the cost of waking up.
- With `wrk`, requests/s is the limit of a server only if its CPU is near 100%. If Postgres is near 200% instead, the
  server could do more. If neither is, something else holds the server back, probably waiting for its connections to
  Postgres: tokio-by-hand for `/posts/:id`, and axum. Then the number does not say how fast the server itself is.
- "Failed requests" is a number of requests, from `mload`. "Failed runs" is the number of `wrk` runs with any error; their
  requests/s would count the errors too, so only trust it if this is 0.
- tokio-by-hand and c-epoll sleep up to 2 ms to collect queries. That costs latency and saves CPU time.
- CPU time is of the whole container, from its cgroup, with the kernel. Memory is without the kernel and files, while
  the users are connected.
- This is not the score of the challenge: that is the most users on 4 to 16 cores of x86, with Postgres on another machine.

### Results: 2026-12-30

- **Users:** linet takes less CPU time per request than all four frameworks. Than axum, the next one, it takes 22% less
  with 10 000 users and 15% less with 20 000, or 37% less with 10 000 if it sends the same SQL (see below). c-epoll takes
  about 60% less than linet, and tokio-by-hand about 40% less.
- **Memory:** 5 MiB with 20 000 connections; c-epoll 3, tokio-by-hand 21, the frameworks 203 to 761.
- **`GET /posts/:id`:** linet answers 42% more requests than gin, the best of the other frameworks, and 87% more than axum. It is
  limited by Postgres and uses 67% of its CPU. c-epoll answers 20% more than linet, with 14%.
- **`GET /feed`:** most of the lead over the frameworks is the SQL, not the server. They send `LIMIT $1`, which
  Postgres plans again for each request; linet and the two by hand send `LIMIT 20`, as in the SPEC. `pgbench` alone
  gets 28 000 queries/s with `LIMIT 20` and 14 700 with `LIMIT $1`.
- **p99:** with Postgres at its limit, linet has 44 ms for `GET /posts/:id`; c-epoll, also with Postgres near its limit, has 11. It
  depends on how many connections share the CPUs of Postgres: see [below](#where-the-p99-comes-from). With the users the p99 varies too much between runs to
  rank the servers.

linet with `LIMIT $1` too, to compare it with the frameworks (same day, 3 runs of linet alone; the unchanged linet, run again
after that, was within 4% of the tables):

| linet | Users: CPU per request | `GET /posts/:id` | `GET /feed` | Postgres CPU per `/feed` |
| --- | --- | --- | --- | --- |
| `LIMIT 20` | 94.7 µs | 70393/s | 34052/s | 58 µs |
| `LIMIT $1` | 76.1 µs | 72991/s | 14939/s | 133 µs |

So with the same SQL linet answers 17% more `/feed` than gin, 20% more than aspnet, 30% more than axum and 46% more than fastify, limited
by Postgres. Why its CPU time with the users is lower with the slower query is not known; it was so in all runs.

- Date 2026-12-30, linet 8937ba8, challenge b1f40be2833b550813f8a382715fbbcc86c2ed34
- Linux 7.3.7-orbstack aarch64, rustc 1.100.1 (20ddd0171 2026-11-25), go1.27.5, node v22.24.0, .NET 10.0.405
- postgres (PostgreSQL) 18.6, Docker host: 4 CPUs, 8034 MiB in total
- Median of 3 runs, order rotated. Users: CPU time over 15 s after the ramp, latency of the whole run. `wrk`: 4 s after 2 s of warm-up

#### 10000 users who scroll the feed

| Server | Requests/s | Server CPU per request | min – max | Postgres CPU per request | p50 / p99 ms | Server CPU | Postgres CPU (of 200%) | Load CPU | Failed requests |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 2114 | 94.7 µs | 91.4 – 98.2 | 300 µs | 0.74 / 5.28 | 20% | 63% | 14% | 0 |
| axum | 2115 | 121.3 µs | 119.6 – 122.4 | 319 µs | 0.81 / 3.88 | 26% | 68% | 10% | 0 |
| tokio-by-hand | 2112 | 57.9 µs | 57.8 – 60.1 | 253 µs | 6.26 / 12.68 | 12% | 54% | 13% | 0 |
| c-epoll | 2111 | 36.9 µs | 36.9 – 39.0 | 241 µs | 4.24 / 9.13 | 8% | 51% | 13% | 0 |
| gin | 2115 | 131.7 µs | 131.6 – 134.8 | 300 µs | 0.76 / 4.55 | 28% | 64% | 11% | 0 |
| fastify | 2108 | 185.5 µs | 181.8 – 191.4 | 260 µs | 0.81 / 11.03 | 39% | 55% | 9% | 0 |
| aspnet | 2120 | 247.9 µs | 246.0 – 250.6 | 181 µs | 0.93 / 25.45 | 53% | 38% | 6% | 0 |

#### `GET /posts/:id`, as many as possible (wrk: 512 connections)

| Server | Requests/s | Server CPU per request | min – max | Postgres CPU per request | p50 / p99 ms | Server CPU | Postgres CPU (of 200%) | Load CPU | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 70393 | 9.4 µs | 9.4 – 9.7 | 28 µs | 5.72 / 43.59 | 67% | 199% | 32% | 0 |
| axum | 37629 | 22.9 µs | 22.4 – 22.9 | 45 µs | 13.40 / 18.57 | 85% | 171% | 24% | 0 |
| tokio-by-hand | 20780 | 6.8 µs | 6.8 – 6.9 | 46 µs | 24.59 / 33.59 | 14% | 96% | 9% | 0 |
| c-epoll | 84509 | 1.7 µs | 1.6 – 2.3 | 23 µs | 6.23 / 10.73 | 14% | 191% | 18% | 0 |
| gin | 49420 | 19.5 µs | 19.2 – 21.5 | 33 µs | 9.10 / 16.41 | 96% | 162% | 27% | 0 |
| fastify | 19573 | 49.5 µs | 46.2 – 52.2 | 45 µs | 24.82 / 116.34 | 97% | 90% | 17% | 0 |
| aspnet | 25752 | 38.7 µs | 34.5 – 39.5 | 39 µs | 18.77 / 33.28 | 100% | 100% | 11% | 0 |

#### `GET /feed`, as many as possible (wrk: 512 connections)

| Server | Requests/s | Server CPU per request | min – max | Postgres CPU per request | p50 / p99 ms | Server CPU | Postgres CPU (of 200%) | Load CPU | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 34052 | 22.9 µs | 22.6 – 23.1 | 58 µs | 14.70 / 41.64 | 78% | 199% | 23% | 0 |
| axum | 11524 | 50.2 µs | 49.9 – 50.6 | 159 µs | 43.76 / 55.30 | 58% | 183% | 10% | 0 |
| tokio-by-hand | 29911 | 10.6 µs | 10.5 – 10.8 | 53 µs | 17.57 / 24.86 | 32% | 157% | 14% | 0 |
| c-epoll | 40248 | 3.5 µs | 3.4 – 4.9 | 50 µs | 10.66 / 38.90 | 14% | 200% | 12% | 0 |
| gin | 12818 | 47.4 µs | 46.8 – 49.0 | 149 µs | 39.45 / 46.24 | 61% | 191% | 11% | 0 |
| fastify | 10213 | 95.7 µs | 89.4 – 96.6 | 152 µs | 46.50 / 65.83 | 98% | 157% | 10% | 0 |
| aspnet | 12480 | 71.2 µs | 66.3 – 71.2 | 144 µs | 37.01 / 87.90 | 89% | 180% | 10% | 0 |

#### Two loads (1 run each, after the others)

| Server | CPU per request, 10 000 users | 20 000 users | Server CPU, 20 000 users | Memory, 10 000 users | 20 000 users |
| --- | --- | --- | --- | --- | --- |
| linet | 90.7 µs | 57.2 µs | 24% | 3 MiB | 5 MiB |
| axum | 126.1 µs | 67.6 µs | 29% | 213 MiB | 454 MiB |
| tokio-by-hand | 57.0 µs | 31.5 µs | 13% | 12 MiB | 21 MiB |
| c-epoll | 38.6 µs | 20.5 µs | 9% | 2 MiB | 3 MiB |
| gin | 129.6 µs | 72.8 µs | 31% | 385 MiB | 761 MiB |
| fastify | 182.4 µs | 99.6 µs | 42% | 99 MiB | 203 MiB |
| aspnet | 253.5 µs | 100.1 µs | 42% | 147 MiB | 273 MiB |

### Again: 2027-01-02, linet and axum

linet without plugins. All CPU times and requests/s are within 6% of 2026-12-30. The p99 of linet for `GET /posts/:id` is
still longer than that of axum, which does not bring Postgres to its limit.

| Load | Server | Requests/s | Server CPU per request | p50 / p99 ms | Postgres CPU (of 200%) |
| --- | --- | --- | --- | --- | --- |
| 10 000 users | linet | 2127 | 91.1 µs (89.3 – 91.8) | 0.66 / 4.37 | 57% |
| 10 000 users | axum | 2115 | 116.0 µs (115.4 – 118.5) | 0.79 / 3.58 | 65% |
| `GET /posts/:id` | linet | 73410 | 9.2 µs (9.2 – 9.3) | 5.88 / 39.00 | 200% |
| `GET /posts/:id` | axum | 39665 | 21.7 µs (21.5 – 22.0) | 12.72 / 17.09 | 171% |
| `GET /feed` | linet | 35422 | 22.4 µs (22.1 – 22.5) | 11.48 / 61.54 | 200% |
| `GET /feed` | axum | 11653 | 49.3 µs (49.0 – 49.5) | 43.11 / 63.12 | 184% |

- As on 2026-12-30, but linet d11f21e with the plugins of the next commit, and rustc 1.101.0 (4fe83d837 2026-12-22)
- Both passed the 42 tests. Median of 3 runs, no failed requests

### Where the p99 comes from

2026-12-30, with a copy of `examples/feed-api` that can choose the connection for a query in another way. `GET /posts/:id` with `wrk` as above, 2 CPUs for
Postgres. "In turns" is how `db.rs` chooses the connection for a query; "least busy" is the one with the fewest queries on their way.
One to five runs each, so read it as a rough picture:

| Connections to Postgres | p50 / p99 ms, 512 clients | 64 clients |
| --- | --- | --- |
| 8, in turns | 5.9 – 7.4 / 16 – 42 | 0.9 / 3.1 |
| 8, least busy | 10.8 / 13 – 14 | 0.3 / 9.3 |
| 32, in turns | 7.0 / 24 – 25 | |
| 32, least busy | 8.8 / 48 | |
| 4, in turns | 6.7 – 7.2 / 12 – 14 | 0.9 / 2.6 |
| 2, in turns | 7.0 – 7.2 / 9 – 13 | 0.9 / 1.7 |

- With only the number of connections changed, and the same requests/s, the p99 changes a lot. With 1 CPU for Postgres it is clearest:
  28 700 requests/s with a p99 of 19 ms over 1 connection, 28 500 with 47 ms over 8 (1 run each).
- That fits how Postgres works: each connection is a process. If more of them have work than there are CPUs, the kernel lets
  them take turns, and all queries on a connection wait for its turn. The turns themselves were not measured.
- How much of the time is spent in linet was not measured either. A timer around the query says little: it includes the time until
  the event loop runs the handler again.
- To choose the least busy connection is not better: it helps with 512 clients, but makes the p99 three times as long with 64, and
  twice as long with 32 connections. So `db.rs` stays as it is.
- Fewer connections help only at the limit of Postgres. With 20 000 users, who also write, the p99 was 3.7 ms with 8 connections, 4.6
  with 4 and 6.3 with 2 (1 run each).
