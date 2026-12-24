# Changelog

All notable changes are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
uses [Semantic Versioning](https://semver.org/).

## [0.5.0] - 2026-12-24

### Added

- **Operational workflows (0.2.0):**
  - Temporary maintenance silences (`GET/POST/DELETE /api/v1/silences`) to
    suppress planned maintenance without restarts.
  - Persistent SQLite history merge and filtering (`status`, `service`,
    `from`, `to`, `limit`, `offset`) in `GET /api/v1/incidents`.
  - On-demand incident reanalysis across ranking methods
    (`POST /api/v1/incidents/{id}/reanalyze`).
  - Operator feedback read endpoints (`GET /api/v1/incidents/{id}/feedback`,
    `GET /api/v1/feedback`) and offline export CLI
    (`etio feedback export --data-dir DIR --format json|jsonl`).
  - Cluster health endpoint (`GET /api/v1/cluster`) reporting core collector
    watermarks, pending windows, and per-edge status.
  - Offline Markdown RCA report (`etio analyze --format markdown`) and
    snapshot verification CLI (`etio snapshot inspect FILE`).
  - Custom static headers for webhooks (`notify.webhooks[].headers`) with
    RFC 9110 validation and jittered exponential backoff.
  - Web UI controls for silences, method reanalysis, incident filters, and
    cluster visibility.
  - Two new fuzz targets (`snapshot_decode`, `rca_input`), bringing the
    total to 7.
- **Root-cause ranking precision upgrade (0.3.0):**
  - Spike-resistant 90th-percentile series score (`SeriesScore::p90`),
    smooth constant-reference `p90` filtering isolated 1–2 window blips, and
    `ScoreConfig::rel_floor = 5e-3`.
  - Feature Set v3 (25 scale-free features: `log_p90`, `rel_p90`, `rank_p90`,
    `rel_sustained`, `rank_sustained`; spike-gated category evidence
    `sqrt(p90 × max)`; log-compressed random walk with silent-crash boost).
  - Caller-side `inbound_latency_p50` alongside `inbound_latency_p95`
    (reusing the existing `DDSketch`), improving network-delay AC@1 from 58%
    to 100% in simulation.
  - New bundled ranking model `etio-rank-v2.json` trained via nested
    leave-one-system-out cross-validation (24/24 causally aligned weights):
    pooled RCAEval Avg@5 rises from `0.938` → `0.954` (learned),
    `0.905` → `0.942` (heuristic), and `0.930` → `0.951` (ensemble default);
    online `sim bench` first-analysis AC@1 rises from `88.9%` → `98.6%`
    (71/72 scenarios) with 100% detection.

### Performance

- **Bit-exact optimisation passes (0.2.5 & 0.3.5):**
  - Window-major lazily grown `SeriesStore` ring with 2-bit zero/NaN elision
    (`SNAPSHOT_FORMAT = 3`) and single-pass `read_all`, keeping every `f64`
    bit-for-bit identical while cutting store memory by >50%.
  - Compact circular ring and zero-allocation constant-zero fast mode in
    `SortedWindow` plus single-search even `kth_deviation_pair` (`-42%`
    on `sorted_window/push+median+mad`).
  - Alert fast path in `Spot::observe_for_alert` and
    `SeriesDetector::observe_anomalies` skipping `erfc`/`log10` on
    non-anomalous windows with bit-identical state and alerts.
  - Packed 32-byte trace `Node` + reusable `TraceScratch`/`analyze_into`,
    same-trace span coalescing in `TraceAssembler::add_iter_with`, O(1)
    `Aggregator` ring + 1-slot `Partial` reuse, cached `SeriesId` lookups
    in `Engine::apply_partial`, zero-alloc `SmallVec` + `EntryRef` in
    `Drain` (`-36%`), reverse high-quantile scan & bulk merge in `DDSketch`
    (`-57%` merge, `-70%` p99), and zero-string-clone `SimSink` in `etio-sim`.
  - Overall `sim bench` (72 scenarios, 104.4 M spans, 4 workers): user CPU
    `172.6 s → 90.5 s` (`-47.5%`, `1.91×` faster), throughput
    `4.2–4.3 M spans/s`, peak RSS `180.2 MiB → 94.5 MiB` (`-46.3%`).

### Security

- **Security hardening passes (0.1.5 & 0.4.0):**
  - Bounded `zstd` HTTP decompression (`window_log_max` + output cap)
    rejecting window and decompression bombs with `413 Payload Too Large`.
  - Connection cap (`4,096`) and HTTP/1 header read timeout (`15 s`) on both
    TLS and plaintext HTTP listeners; per-connection concurrency caps and
    `TCP_NODELAY` on gRPC listeners.
  - `/api/v1/*` 256 KiB JSON body limit, 64-subscriber SSE cap, strict query
    validation, and SQLite pagination overflow fix (`offset` clamping).
  - Defensive HTTP security headers (`CSP`, `X-Frame-Options`, `nosniff`,
    `Referrer-Policy`, `Cache-Control: no-store` on API routes).
  - `zeroize` on `Secret` drop; atomic `0600` snapshot creation and `0600`
    SQLite DB/WAL/SHM permissions; regular-file & size caps on snapshot reads;
    512 MiB LZ4 bomb guard; complete structural invariant validation on
    snapshot restore (`SeriesStore`, `SortedWindow`, `Spot`, `Episode`,
    `DDSketch`, graph edges, entry points).
  - Redirect-disabled webhooks (`Policy::none()`), concurrency cap (32),
    and strict RFC 9110 + reserved/hop-by-hop header validation.
  - Hard caps across `DDSketch`, `Interner`, `Drain` (`MAX_TOKEN_BYTES`),
    `Aggregator`, `Collector`, `Engine` caches/graph/silences, core releaser
    backlog, and CLI reads, plus Markdown cell escaping in CLI reports.
  - Fixed divide-by-zero on constant-reference series with `NaN`, non-finite
    `anomaly_time` / extreme `f64::MAX` overflow guards in RCA, and
    `allow_abbrev=False` in the Python CLI.
  - Upgraded UI devDependencies (`vite 8.4.6`, `vitest 5.1.2`) clearing all
    npm advisories (0 runtime and 0 dev vulnerabilities).

### Changed

- `IncidentConfig::default().min_surprise` raised from `1.0` to `1.5`.
- Snapshot format bumped to `3` (`SNAPSHOT_FORMAT = 3`); feature set bumped
  to `3` (`FEATURE_SET_VERSION = 3`).

## [0.1.0] - 2026-10-03

### Added

- Streaming engine: event-time windows, trace assembly with clock-skew
  correction, service-local time, error origins, client-side call edges,
  Drain log templates, cumulative-to-delta metrics, bounded memory.
- Per-series detection: robust baselines, SPOT extreme-value thresholds with
  deferred learning, winsorised CUSUM, conformal p-values for degenerate
  baselines.
- Incident lifecycle with scheduled root-cause analyses and deterministic IDs.
- Root-cause ranking: 20 scale-free features, linear listwise ranker with a
  heuristic prior (bundled model trained on RCAEval), ensemble default,
  exact contributions and plain-language reasons; BARO, N-Sigma, max-score
  and random-walk baselines.
- Server: OTLP gRPC and HTTP (protobuf, JSON, gzip, zstd) with backpressure,
  REST API, server-sent events, Prometheus metrics, SQLite history,
  snapshots, HMAC-signed webhooks, Alertmanager intake, bearer tokens,
  TLS/mTLS, event-time clock for replays.
- Distributed mode: edges and cores exchanging mergeable window summaries
  over gRPC streams, at-least-once with deduplication, event-time deadlines,
  verified by deterministic simulation.
- Web UI: incident log with a history timeline; incident report with the
  analysis windows, verdict, ranked candidates, propagation on the call
  graph, score decomposition and annotated evidence charts; services and
  engine views; live updates, operator feedback, light and dark themes,
  local or UTC time, keyboard navigation. Graphics are pixel art drawn from
  code, shading is dithered.
- Simulator of microservice systems with fault injection, scenario and scale
  benchmarks.
- Python bindings and evaluation harness for RCAEval, with bootstrap
  intervals, nested cross-validation and a leakage guard.
- Container image (distroless, non-root, health check), demo and cluster
  compose examples, CI, fuzz targets.

### Fixed

- Counter rates no longer depend on how exports align with windows
  (per-stream rates over the export interval).
- Host-scoped metrics (`system.*`, `node_*`) no longer open incidents.
- An entry point opens an incident on its own only through user-facing
  signals (latency, errors, traffic), not internal ones.

### Changed

- Incidents record the signal that triggered each service
  (`trigger_signals`); snapshot format 2, edge/core summary format 2.
