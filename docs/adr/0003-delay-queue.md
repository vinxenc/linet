# 3. Keep timeouts in `DelayQueue` of `tokio-util`

Date: 2026-12-26. Status: accepted.

**Context.** Every connection has a timeout that moves with each request. A tokio `Sleep` for each
would work, but `rt-tokio` has no task per connection that could wait for it.

**Decision.** Each worker has one `DelayQueue`: a timer wheel by the authors of tokio, with one entry
per connection that is moved, or removed when the connection closes. It also ends the pause after a
failed `accept` and limits how long a closing connection waits for its peer.

**Consequences.** Only the backend depends on it, so `core` has no timer wheel; a backend without
tokio needs its own. `tokio-util` brings `bytes`, `futures-core`, `futures-sink` and `slab`.
