# 1. Parse request heads with `httparse`

Date: 2026-12-24. Status: accepted. Replaces the hand-written parser of the original plan.

**Decision.** `linet-h1` parses with `httparse`, which hyper uses as well, and adds the checks that
it leaves out: a line must end with CRLF, not a bare LF, the target must be ASCII, and the headers
that say where the body ends and which host is meant must be unambiguous.

**Why.** The parser is where bugs become request smuggling, and `httparse` is widely used and
fuzzed. The hand-written one accepted the same requests and was about 400 lines to maintain, tests
included.

**Consequences.** About 6% fewer requests/s with 1 CPU without pipelining, although `httparse`
alone is faster on small heads (`benchmark/README.md`). One dependency, which has none of its own
and uses `unsafe` for SIMD. A malformed version is answered with 505 instead of 400, because
`httparse` does not tell the two apart, and HTTP/1.2 and later, which do not exist, are refused
instead of treated as HTTP/1.1.

**Chunked bodies** (added 2026-12-26). `httparse` also reads the chunk sizes and the trailers; only
the steps between them are ours. The crates that decode a whole body did not fit:
`chunked_transfer`, the common one, cannot go on after a size line that arrived in part, has no
limit for such a line, accepts `+5` as a size and refuses trailers. The others are new and hardly used.
