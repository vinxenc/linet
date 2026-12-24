# Benchmarks

All results are recorded in this file, one section per benchmark. For each run, write down the
machine, the versions, and the CPU and memory limits of the server.

| Benchmark | What it measures | Script |
| --- | --- | --- |
| [helloworld](#helloworld) | HTTP/1.1 overhead only: no routing, body, database or TLS | `helloworld.sh` |
| [idle-connections](#idle-connections) | Memory per silent keep-alive connection | `idle_connections.sh` |

## helloworld

`GET /` answered with the 13 bytes `Hello, World!` as plain text, by linet, hyper, actix-web,
ntex (tokio backend) and uWebSockets, with and without HTTP pipelining.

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

### Results: 2026-12-24

What the tables show:

- **Without pipelining** linet is first: with 1 CPU 16% ahead of uWebSockets and 36% ahead of
  hyper. With 2 CPUs its lead over uWebSockets is only 4%, and `wrk` was close to its maximum
  (386% of 400%).
- **With pipelining** linet is first too, but `wrk` was at its maximum with 1 CPU, and linet used
  only 175% of its 200% with 2 CPUs: its numbers are lower bounds.
- linet was measured with its own parser, before the switch to `httparse`.
- One run of actix with 2 CPUs was far slower than the others in both tables. The cause is not known.

linet over time, requests/s. The other servers moved by less than 3% between the two runs:

| Change | 1 CPU | 1 CPU, pipelining 16 | 2 CPUs | 2 CPUs, pipelining 16 |
| --- | --- | --- | --- | --- |
| First version of M1 | 595372 | 6406686 | 971764 | 7660251 |
| No second read per request, input not copied | 772052 (+30%) | 6491208 (+1%) | 1084479 (+12%) | 7773093 (+1%) |

- Date 2026-12-24, linet 76c7664-dirty
- Linux 7.2.12-orbstack-00394-gbecdd6130068 aarch64, rustc 1.100.1 (20ddd0171 2026-11-25)
- actix-web 4.24.2
- hyper 1.13.1
- ntex 4.13.4
- uWebSockets v20.81.0
- Docker host: 8 CPUs, 5992 MiB in total
- 64 connections, median of 5 runs of 2s after 1s of warm-up, order rotated

#### 1 CPU, 2 GiB RAM, pipelining 1 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 772052 | 758173 – 782254 | 78 / 131 | 99% | 189% | 2 MiB | 0 |
| hyper | 565710 | 560879 – 575789 | 108 / 145 | 99% | 163% | 3 MiB | 0 |
| actix | 460602 | 437959 – 465176 | 134 / 471 | 100% | 142% | 4 MiB | 0 |
| ntex | 473649 | 471673 – 480703 | 128 / 611 | 100% | 129% | 6 MiB | 0 |
| uws | 667605 | 664031 – 668294 | 76 / 179 | 99% | 174% | 3 MiB | 0 |

#### 1 CPU, 2 GiB RAM, pipelining 16 (wrk: 2 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 6491208 | 6395903 – 6516325 | – | 98% | 199% | 2 MiB | 0 |
| hyper | 2792060 | 2741595 – 2805250 | – | 100% | 125% | 3 MiB | 0 |
| actix | 1836411 | 1779502 – 1892354 | – | 100% | 82% | 5 MiB | 0 |
| ntex | 2464296 | 2377497 – 2477419 | – | 100% | 88% | 6 MiB | 0 |
| uws | 4131516 | 4042940 – 4161343 | – | 99% | 174% | 3 MiB | 0 |

#### 2 CPUs, 4 GiB RAM, pipelining 1 (wrk: 4 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 1084479 | 1078624 – 1099537 | 38 / 158 | 196% | 386% | 2 MiB | 0 |
| hyper | 965043 | 945081 – 974029 | 49 / 525 | 198% | 356% | 3 MiB | 0 |
| actix | 844340 | 399090 – 849494 | 60 / 466 | 198% | 320% | 4 MiB | 0 |
| ntex | 852361 | 818061 – 856099 | 56 / 548 | 199% | 306% | 6 MiB | 0 |
| uws | 1041565 | 986210 – 1052549 | 42 / 232 | 195% | 367% | 3 MiB | 0 |

#### 2 CPUs, 4 GiB RAM, pipelining 16 (wrk: 4 threads)

| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| linet | 7773093 | 7684271 – 7896602 | – | 175% | 348% | 2 MiB | 0 |
| hyper | 6048128 | 5975647 – 6121190 | – | 198% | 309% | 3 MiB | 0 |
| actix | 3949541 | 2656832 – 3955846 | – | 199% | 166% | 5 MiB | 0 |
| ntex | 4742375 | 4626192 – 4830760 | – | 199% | 190% | 6 MiB | 0 |
| uws | 7082522 | 6864596 – 7202684 | – | 191% | 371% | 3 MiB | 0 |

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
| Changed settings | Longer keep-alive timeouts for actix, ntex and uWebSockets, and higher connection limits for actix and ntex: by default they close these connections |

Kernel memory (socket buffers) is not included: OrbStack does not count it per container. It is
needed by every server, and was about 4 KB per socket in the M0 prototype.

### Results: 2026-12-24

linet needs about half the memory of uWebSockets per connection. hyper and actix need about 80 times
as much as linet, ntex almost 100 times. linet has no timeouts yet (milestone M2); they will add to it.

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
