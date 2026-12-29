# 8. Read queries, parameters and forms with `serde_urlencoded`

Date: 2026-12-29. Status: accepted.

**Decision.** `Req::query_as`, `Req::params_as` and `Req::form_as` read any `serde::Deserialize` with
`serde_urlencoded`.

**Why.** `serde` alone cannot do it: every value of a query is a text, and somebody has to turn it into the
number or `Option` that the type asks for. The crate does only that, on top of `form_urlencoded`, which
we have already.

**Consequences.** Two more dependencies, itself and `ryu`. A query stays flat, without lists as `a[]=1`:
`serde_qs` could read them. `params_as` first writes the parameters as a query, so it costs more than
`param`: a deserializer of our own would avoid that.
