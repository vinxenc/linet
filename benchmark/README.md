# Benchmarks

All results are recorded in this file, one section per benchmark. For each run, write down the
machine, the versions, and the CPU and memory limits of the server.

| Benchmark | What it measures | Script |
| --- | --- | --- |
| [helloworld](#helloworld) | HTTP/1.1 overhead only: no routing, body, database or TLS | `helloworld.sh` |
| [idle-connections](#idle-connections) | Memory per silent keep-alive connection | `idle_connections.sh` |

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
- A laptop VM: macOS may move the CPUs between fast and slow cores. Compare servers within one
  table, not with numbers from other machines.

### Results: 2026-12-28 with 1 CPU, 2026-12-24 with 2 CPUs

Docker had only 4 CPUs on 2026-12-28, too few for a server with 2 and `wrk`. So the tables with 2 CPUs are
older: linet had no bodies, timeouts or async handlers yet, and there was no load with 13 headers.

What the tables show:

- **1 CPU, without pipelining:** linet is first, 5% ahead of uWebSockets and 22% ahead of hyper. Its slowest
  run was behind uWebSockets.
- **1 CPU, with pipelining:** linet is first, 44% ahead of uWebSockets and twice as fast as hyper.
- **1 CPU, 13 headers:** linet is first, 4% ahead of uWebSockets and 46% ahead of ntex, the next one.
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

- 1 CPU: date 2026-12-28, linet 1bb2786, Docker host with 4 CPUs and 8004 MiB
- 2 CPUs: date 2026-12-24, linet 4deed23, Docker host with 8 CPUs and 5992 MiB
- Linux 7.2.12-orbstack-00394-gbecdd6130068 aarch64, rustc 1.100.1 (20ddd0171 2026-11-25)
- actix-web 4.24.2
- hyper 1.13.1
- ntex 4.13.4
- uWebSockets v20.81.0
- 64 connections, median of 5 runs of 2s after 1s of warm-up, order rotated

#### 1 CPU, 2 GiB RAM, pipelining 1 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 694884 | 646014 – 702330 | 88 / 122 | 100% | 181% | 2 MiB | 0 |
| hyper | 570599 | 529418 – 576514 | 107 / 158 | 100% | 163% | 3 MiB | 0 |
| actix | 461431 | 458024 – 463033 | 134 / 169 | 100% | 141% | 4 MiB | 0 |
| ntex | 469699 | 465014 – 474212 | 128 / 448 | 100% | 130% | 6 MiB | 0 |
| uws | 662203 | 654954 – 670828 | 78 / 189 | 99% | 174% | 3 MiB | 0 |

#### 1 CPU, 2 GiB RAM, pipelining 16 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 5622180 | 5501258 – 5658055 | – | 100% | 193% | 2 MiB | 0 |
| hyper | 2757974 | 2734191 – 2781860 | – | 100% | 125% | 3 MiB | 0 |
| actix | 1855053 | 1816131 – 1863967 | – | 100% | 82% | 5 MiB | 0 |
| ntex | 2429256 | 2098059 – 2515869 | – | 100% | 87% | 6 MiB | 0 |
| uws | 3916788 | 3760038 – 4006564 | – | 99% | 171% | 3 MiB | 0 |

#### 1 CPU, 2 GiB RAM, 13 headers (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 557424 | 533729 – 560420 | 110 / 135 | 99% | 164% | 2 MiB | 0 |
| hyper | 373644 | 367730 – 385233 | 168 / 204 | 99% | 111% | 3 MiB | 0 |
| actix | 368059 | 363597 – 374075 | 170 / 204 | 100% | 109% | 5 MiB | 0 |
| ntex | 381474 | 355083 – 390656 | 158 / 214 | 100% | 102% | 6 MiB | 0 |
| uws | 534748 | 531393 – 537750 | 107 / 230 | 99% | 163% | 3 MiB | 0 |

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

### Results: 2026-12-24

linet needs about half the memory of uWebSockets per connection. hyper and actix need about 80 times
as much as linet, ntex almost 100 times. Measured before the switch to `httparse`
and before linet had timeouts, which add to it.

- Date 2026-12-24, linet 76c7664-dirty
- Linux 7.2.12-orbstack-00394-gbecdd6130068 aarch64, rustc 1.100.1 (20ddd0171 2026-11-25)
- actix-web 4.24.2
- hyper 1.13.1
- ntex 4.13.4
- uWebSockets v20.81.0
- Docker host: 8 CPUs, 5992 MiB in total
- Median of 3 runs

#### 1 CPU, 2 GiB RAM, 10000 idle connections

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 136 B | 136 – 136 |
| hyper | 10651 B | 10651 – 10651 |
| actix | 10252 B | 10252 – 10252 |
| ntex | 13081 B | 13079 – 13082 |
| uws | 255 B | 255 – 255 |

#### 1 CPU, 2 GiB RAM, 50000 idle connections

| Server | Server memory per connection | min – max |
| --- | --- | --- |
| linet | 135 B | 135 – 136 |
| hyper | 10684 B | 10649 – 10994 |
| actix | 11297 B | 11297 – 11426 |
| ntex | 13081 B | 13075 – 13498 |
| uws | 255 B | 255 – 255 |
