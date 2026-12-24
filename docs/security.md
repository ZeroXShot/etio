# Security

This page is the threat model. To report a vulnerability, see
[SECURITY.md](../SECURITY.md).

## Assets

* **Telemetry** flowing through Etio: service names, endpoints, error
  messages in logs, and whatever attributes applications attach (which can
  include personal data if applications log it).
* **Analysis results**: incidents, rankings, operator feedback.
* **Availability**: Etio is part of incident response; it must keep working
  when the systems it watches misbehave.

## Trust boundaries

| boundary | who is on the other side | controls |
|---|---|---|
| OTLP receivers | applications, Collectors | ingest token, TLS/mTLS, connection/concurrency caps, header read timeouts, request/decompression/zstd-window limits, backpressure |
| API and UI | operators, automation | read token, TLS/mTLS, connection caps, 256 KiB body limit, SSE subscriber cap, defensive HTTP security headers |
| edge ↔ core | other Etio nodes | cluster token, TLS (CA-verified), per-connection concurrency cap, bounded releaser backlog, protocol version & edge-ID checks |
| webhooks | notification receivers | HMAC-SHA256 signatures, timeouts, redirects disabled, RFC 9110 header validation, concurrency cap |
| state directory | the host | atomic `0600` file permissions, regular-file & size checks, CRC-32 + LZ4 bomb guard, full snapshot invariant validation |

## Threats and mitigations

**Unauthenticated access.** Without token files, endpoints are open, which is
only appropriate on a trusted network. Production deployments should set
`auth.ingest_token_file`, `auth.read_token_file` and
`cluster.token_file`. Tokens are compared in constant time. Secrets are only
ever read from files (Kubernetes/Docker secrets); the configuration names
files, never values, `Secret` values are redacted from debug output, and
their backing buffers are zeroised on drop (`zeroize`).

**Eavesdropping and tampering.** `[tls]` enables TLS on every listener
(rustls; TLS 1.2+; no OpenSSL). `client_ca_file` turns on mutual TLS. Edges
verify cores against `cluster.ca_file`. Both TLS and plaintext HTTP listeners
enforce a 4,096-connection cap and a 15 s HTTP/1 header read timeout to
mitigate slowloris and file-descriptor exhaustion; gRPC listeners enforce
per-connection concurrency limits and `TCP_NODELAY`. Every HTTP API and UI
response carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
`Referrer-Policy: no-referrer`, a strict `Content-Security-Policy`
(`default-src 'self'; frame-ancestors 'none'`), and `Cache-Control: no-store`
on `/api/*`.

**Resource exhaustion.** Every input is bounded:

* request size (`limits.max_request_bytes`), decompressed payload size
  (`limits.max_decompressed_bytes`), and zstd's internal back-reference
  window (`window_log_max`), defeating gzip/zstd decompression and window
  bombs (`413 Payload Too Large`);
* a bounded ingest queue with protocol-level backpressure instead of
  unbounded buffering;
* bounded span buffers per trace and in total (with periodic deadline-heap
  compaction), bounded open windows (far-future timestamps are rejected),
  bounded series, interned strings, log templates (LRU + 128-byte token
  ceiling), counter streams, graph edges, entry points, maintenance silences
  and core releaser backlogs. Every bound has a counter in `/metrics`;
* the API enforces a 256 KiB JSON request body cap, a 64-subscriber SSE cap,
  and strict validation of limits, offsets, time ranges, service names and
  feedback sizes;
* CLI commands (`etio analyze`, `etio snapshot inspect`) enforce regular-file
  checks and read size limits, and escape untrusted telemetry strings in
  Markdown reports.

A client that is allowed to ingest can still create many series (high
cardinality service names) up to the configured limits; it cannot exhaust
memory.

**Malformed input and tampered state.** The OTLP decoders, snapshot
containers, and RCA scorer never panic on malformed input (7 `cargo fuzz`
targets in `fuzz/`, including `snapshot_decode` and `rca_input`), and the
workspace denies `unsafe` code (outside the PyO3 FFI crate). Invalid OTLP
items are counted and rejected, not fatal. Snapshot restores verify regular
file type, file size, CRC-32 checksum, LZ4 uncompressed size (512 MiB cap),
and internal structural invariants of `SeriesStore` rows, `SortedWindow`,
`Spot`, `Episode`, `DDSketch`, dependency edges, and entry points before
accepting state.

**Clock abuse.** A client can send timestamps far in the future or past.
Past data beyond `lateness` is dropped and counted; far-future data is
rejected by the aggregator. With `clock = "event"` a future timestamp would
move the engine clock for everyone, which is why that mode is meant for
replays, not production.

**Webhook receivers.** Deliveries are signed (`X-Etio-Signature`) when a
secret is configured, so receivers can reject forged calls. Etio only calls
the configured URLs, refuses HTTP redirects (`redirect::Policy::none()`),
caps concurrent deliveries (32), and validates custom headers at startup
against RFC 9110 and reserved/hop-by-hop names (preventing header injection
and redirect-based SSRF).

**Supply chain.** Dependencies are pinned in `Cargo.lock`,
`package-lock.json` and `uv.lock`, audited in CI (`cargo deny`, `cargo
audit`, `npm audit` — 0 runtime and 0 dev vulnerabilities), and the
container image ships an SBOM. The image is distroless, runs as a non-root
user and has no shell.

**Data at rest.** The state directory holds window aggregates, incidents
and feedback, not raw telemetry, but aggregates still reveal service names
and error rates. Snapshots are created atomically with `0600` permissions on
Unix, and SQLite database, WAL and SHM files are restricted to `0600`;
protect the volume itself with host permissions or encryption.

## Out of scope

* Multi-tenancy: one Etio instance serves one trust domain.
* Authorisation finer than "may ingest" / "may read".
* Protecting against a malicious host or an attacker with access to the
  state directory.
