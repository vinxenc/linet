# 1. Use `memchr` in `linet-h1`

Date: 2026-12-24. Status: accepted.

**Context.** The parser must find the end of every header line and check every byte of its value.
The standard library can search with SIMD-like speed only for "is it there" (`contains`), not for
"where" (`position` goes byte by byte).

**Decision.** `linet-h1` depends on `memchr` to find the line feed. The bytes before it are then
checked in one loop without an early exit, which the compiler vectorizes.

**Measured** on an Apple silicon laptop, best of 60 rounds, both variants with the token table:

| Request head | byte by byte | std, chunks of 16 | `memchr` | `httparse` |
| --- | --- | --- | --- | --- |
| 40 bytes, 1 header | 26 ns | 31 ns | 25 ns | 13 ns |
| 581 bytes, as sent by a browser | 372 ns | 301 ns | 154 ns | 158 ns |

**Consequences.** One more dependency in a core crate; it has none of its own and uses `unsafe`
inside. A control character in a header value is refused when the line ends, not at once.
