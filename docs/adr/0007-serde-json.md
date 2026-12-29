# 7. Read and write JSON with `serde_json` in `linet-http`

Date: 2026-12-28. Status: accepted.

**Decision.** `Res::json` takes any `serde::Serialize` and writes it with `serde_json`; `Req::json`
reads any `serde::Deserialize` with it. It is not behind a feature flag.

**Why.** Most applications of this kind answer with JSON, and the types of the ecosystem already
implement these traits.

**Consequences.** Two direct dependencies, `serde` without its derive macro, and the few below them.
If somebody needs the server without JSON, a feature flag can follow.
