# 1. Parse request heads with `httparse`

Date: 2026-12-24. Status: accepted. Replaces the hand-written parser of the original plan.

**Decision.** `linet-h1` parses with `httparse`, which hyper uses as well, and adds the checks that
it leaves out: a line must end with CRLF, not a bare LF, and the target must be ASCII.

**Why.** The parser is where bugs become request smuggling, and `httparse` is widely used and
fuzzed. The hand-written one accepted the same requests, was slower on small ones (25 ns against
13 ns for 40 bytes), and was about 400 lines to maintain, tests included.

**Consequences.** One dependency, which has none of its own and uses `unsafe` for SIMD. A malformed
version is answered with 505 instead of 400, because `httparse` does not tell the two apart, and
HTTP/1.2 and later, which do not exist, are refused instead of treated as HTTP/1.1.
