# Evaluation

This page reports how well Etio localises root causes, how that was
measured, and what did not work. Everything here can be reproduced with
`make eval` (downloads about 3 GB) and `etio sim bench`.

## Summary

* On **RCAEval** (733 usable cases, three systems), the default ensemble
  ranker reaches **0.951 Avg@5** in nested leave-one-system-out
  cross-validation (the learned model `etio-rank-v2` alone **0.954**, the
  hand-set heuristic **0.942**, ranking by the largest anomaly alone
  **0.862**), with 95 % bootstrap intervals below.
* Against the published baselines run on identical inputs, Etio's
  heuristic ranker—which uses no training data—is significantly better
  than both N-Sigma and BARO on RE1 and RE2, and ahead on RE3, with no
  dataset where it is statistically worse than N-Sigma. The learned ranker
  is ahead on all three suites.
* On the built-in simulator (72 scenarios, 10–100 services, 104.4 M spans),
  every injected fault was detected (100 %), and the faulty service was
  ranked first in **96–100 %** of first analyses (**71/72 = 98.6 %**
  overall, 100 % on CPU, delay, errors, loss and memory leaks) and in the
  top three in all of them, sustaining **4.2–4.3 M spans/s** on four
  workers at **~95 MiB** peak RSS.
* One idea that looked promising made things worse, one diagnosis of a
  failure was wrong, a first version scaled scores in a way that let
  anomalies hide themselves, and real SDK telemetry exposed three bugs the
  simulator could not. All are documented below.

## Benchmark

[RCAEval](https://github.com/phamquiluan/RCAEval) (Pham et al., "RCAEval: A
Benchmark for Root Cause Analysis of Microservice Systems with Telemetry
Data", WWW 2025 companion) contains 735 fault-injection cases on three
open-source systems: **Online Boutique** (OB), **Sock Shop** (SS) and
**Train Ticket** (TT), with about 13, 15 and 64 candidate services per case
respectively. Faults target 7, 6 and 5 distinct services of each system;
since Etio's features never include service identities, a model cannot
learn which services tend to be faulty.

| suite | cases | telemetry | faults |
|---|---:|---|---|
| RE1 | 375 | metrics | CPU, memory, disk, network delay, packet loss |
| RE2 | 270 | metrics, logs, traces | the above plus socket exhaustion |
| RE3 | 90 | metrics, logs, traces | code-level faults (bugs injected in the application) |

Two RE1 cases are excluded because their data is defective:
`re1ob_currencyservice_loss_1` (truncated injection time) and
`re1ob_productcatalogservice_cpu_3` (no data after the injection). Every
result below is on the remaining **733** cases. The dataset revision is
pinned (`afeacb11…` on Hugging Face) and verified by checksum on download.

## Protocol

**Task.** Given the telemetry of a case and the injection time, rank the
services; the answer is the service where the fault was injected. This is
the offline setting of the benchmark: the incident time is given.
Detection is evaluated separately on the simulator (below).

**Inputs.** Every method, Etio's and the baselines', receives the same
series, converted once by the harness from the dataset's CSV files. With
`--sources metrics traces logs`, trace-derived series (request rate, error
rate, latency per operation) and log-derived series (line and error rates)
are added where the dataset provides them.

**Metrics.** AC@k is the fraction of cases where the root-cause service is
among the first k ranked services; **Avg@5** is the mean of AC@1…AC@5, the
benchmark's headline metric. Rankings are at the service level. Methods that
rank *metrics* (BARO, N-Sigma) are converted by keeping the first occurrence
of each service; RCAEval's own tables count duplicates (the service of each
of the top-k metrics), which inflates AC@k slightly;
`etio-eval report --published` reproduces that convention. Intervals are
95 % percentile bootstrap intervals over cases (1000 resamples); paired
differences between methods use paired resampling.

## Baselines, and a bug in the reference implementation

Etio implements the two strongest simple baselines of the benchmark paper
itself, so they run on the same inputs at the same speed:

* **BARO** (Pham et al., FSE 2024): scale each series by the median and IQR
  of the reference period, score it by its maximum in the abnormal period,
  rank by score.
* **N-Sigma**: the same with mean and standard deviation.

Both were validated against the official implementations (`RCAEval==1.8.0`,
methods `rcaeval_baro` and `rcaeval_nsigma` in the harness). Reproducing
BARO exactly required three details of the official code: the signed maximum
(not the absolute value), dropping series that are constant in *either*
period, and the IQR-of-zero convention. With them, **the rankings are
identical on every case without missing values**.

On cases *with* missing values they differ, and the official
implementation is the one at fault. It computes `score = max(zscores)` with
Python's built-in `max` and ranks with `sorted`, on arrays that contain NaN
for missing observations. Every comparison with NaN is false, so the score
of a series depends on *where* its missing values are (a NaN first
poisons the score, a NaN later is skipped), and `sorted` produces an
order that is not sorted around NaN keys. On RE1-TT, 96 % of the cases
contain such series. Etio's implementation ignores missing values in both
statistics. The official numbers are reported as they are, under their own
names, but we compare against the corrected implementation.

The official implementations also take 200–750 ms per case, against 4–30 ms
for Etio's methods (including, for Etio, feature extraction and the full
ranking).

## Results

### Methods on identical inputs

Multi-source inputs (metrics, logs and traces where available). `etio` is
the **heuristic** ranker here (hand-set weights, no training), so that no
number in this table is in-sample; the learned ranker is evaluated with
cross-validation in the next table.

| suite | Etio (heuristic) | N-Sigma | BARO | max-score | random walk | BARO (official) | N-Sigma (official) |
|---|---|---|---|---|---|---|---|
| RE1 (373) | **0.94** [0.92, 0.95] | 0.88 [0.85, 0.90] | 0.89 [0.86, 0.91] | 0.87 [0.84, 0.89] | 0.87 [0.84, 0.89] | 0.85 [0.82, 0.88] | 0.84 [0.81, 0.87] |
| RE2 (270) | **0.97** [0.95, 0.98] | 0.89 [0.85, 0.91] | 0.75 [0.72, 0.78] | 0.86 [0.83, 0.89] | 0.86 [0.83, 0.89] | 0.76 [0.73, 0.79] | 0.86 [0.83, 0.89] |
| RE3 (90) | **0.90** [0.86, 0.93] | 0.88 [0.84, 0.92] | 0.68 [0.62, 0.73] | 0.84 [0.80, 0.88] | 0.61 [0.51, 0.70] | 0.80 [0.74, 0.84] | 0.88 [0.83, 0.93] |
| ms per case | 3–32 | 3–15 | 3–14 | 3–12 | 3–13 | 620–750 | 200–600 |

Top-1 accuracy (AC@1) tells the same story: **0.84 / 0.91 / 0.67** for Etio's
heuristic against 0.69 / 0.74 / 0.66 for N-Sigma and 0.72 / 0.28 / 0.17 for
BARO. Per-dataset rows are in the output of `etio-eval run`.

Paired bootstrap differences in Avg@5 (same cases, 95 % intervals):

| | RE1 | RE2 | RE3 |
|---|---|---|---|
| Etio (heuristic) − N-Sigma | +0.056 [+0.035, +0.077] | +0.083 [+0.061, +0.107] | +0.011 [−0.036, +0.058] |
| Etio (heuristic) − BARO | +0.048 [+0.029, +0.068] | +0.220 [+0.193, +0.249] | +0.218 [+0.162, +0.276] |

The untrained heuristic is significantly better than both N-Sigma and BARO
on RE1 and RE2 (including +0.173 [+0.124, +0.227] over N-Sigma on RE2-TT),
ahead on RE3 overall, and no longer statistically worse than N-Sigma on
RE3-TT (−0.020 [−0.060, +0.020]). The learned ranker reaches 0.98 on RE3-TT
against 0.97 for N-Sigma.

### The learned ranker (nested cross-validation)

The ranker is trained on RCAEval itself, so its evaluation must hold out
data it was not fitted on, and the held-out data must be *systems*, not
random cases: cases of the same system share services, metric names and
magnitudes, and a random split would reward memorising them. The protocol
is **nested leave-one-system-out**:

* outer loop: hold out one system (all its cases, in all suites), train on
  the other two, predict the held-out one;
* inner loop, on the training systems only: choose the regularisation
  strength by the same leave-one-system-out procedure (`L2 = 0.1` selected
  unanimously across all three outer folds).

Every number below is therefore a prediction on a system the model never
saw, with hyper-parameters chosen without it.

| held-out system | cases | learned | heuristic | ensemble (default) | max-score |
|---|---:|---:|---:|---:|---:|
| Online Boutique | 243 | 0.965 | 0.950 | 0.963 | 0.903 |
| Sock Shop | 245 | 0.979 | 0.966 | 0.972 | 0.958 |
| Train Ticket | 245 | 0.918 | 0.912 | 0.918 | 0.725 |
| **pooled** | 733 | **0.954** | 0.942 | 0.951 | 0.862 |

By suite and dataset (out-of-fold predictions, 95 % intervals):

| dataset | cases | learned | heuristic | ensemble (default) | max-score |
|---|---:|---|---|---|---|
| RE1 | 373 | 0.942 [0.923, 0.959] | 0.935 [0.916, 0.953] | 0.942 [0.923, 0.958] | 0.869 [0.842, 0.893] |
| RE1-OB | 123 | 0.963 [0.933, 0.985] | 0.943 [0.909, 0.974] | 0.959 [0.932, 0.982] | 0.907 [0.865, 0.946] |
| RE1-SS | 125 | 0.992 [0.984, 0.997] | 0.987 [0.979, 0.995] | 0.990 [0.982, 0.997] | 0.978 [0.966, 0.987] |
| RE1-TT | 125 | 0.872 [0.827, 0.915] | 0.875 [0.830, 0.917] | 0.877 [0.830, 0.917] | 0.722 [0.664, 0.773] |
| RE2 | 270 | 0.975 [0.961, 0.987] | 0.968 [0.953, 0.981] | 0.972 [0.958, 0.984] | 0.860 [0.825, 0.890] |
| RE2-OB | 90 | 0.982 [0.962, 0.998] | 0.980 [0.962, 0.996] | 0.982 [0.967, 0.996] | 0.931 [0.900, 0.960] |
| RE2-SS | 90 | 0.980 [0.958, 0.998] | 0.973 [0.949, 0.991] | 0.976 [0.953, 0.996] | 0.962 [0.933, 0.984] |
| RE2-TT | 90 | 0.962 [0.924, 0.991] | 0.951 [0.913, 0.982] | 0.958 [0.922, 0.987] | 0.687 [0.609, 0.762] |
| RE3 | 90 | 0.942 [0.916, 0.967] | 0.896 [0.856, 0.931] | 0.927 [0.896, 0.956] | 0.840 [0.798, 0.876] |
| RE3-OB | 30 | 0.927 [0.873, 0.973] | 0.887 [0.820, 0.947] | 0.920 [0.860, 0.973] | 0.800 [0.740, 0.853] |
| RE3-SS | 30 | 0.920 [0.867, 0.967] | 0.853 [0.760, 0.933] | 0.887 [0.813, 0.947] | 0.867 [0.787, 0.940] |
| RE3-TT | 30 | 0.980 [0.960, 1.000] | 0.947 [0.913, 0.973] | 0.973 [0.947, 0.993] | 0.853 [0.793, 0.907] |

The learned model improves on the heuristic on every system (+0.012 pooled,
all 24/24 weights causally aligned). The default is the ensemble of both,
which gives up 0.003 in cross-validation for robustness on systems unlike
the three in the benchmark.

**Train Ticket remains the hardest system**, though Feature Set v3
(spike-resistant `p90`, `rel_floor = 5e-3`, spike-gated category features)
raised RE1-TT from 0.819 to **0.872** (metrics only, 64 services) and
RE2-TT from 0.916 to **0.962** (with traces and logs).

### In-sample caution

The **bundled model** (`crates/etio-analysis/models/etio-rank-v2.json`) is
trained on all 733 cases, the right choice for users, whose systems are not
in the benchmark. Its scores on RCAEval are in-sample and must not be
reported as results. `etio-eval run` therefore scores with the heuristic
model unless a model is passed explicitly (`--model`), and
`--bundled-model` prints a warning. The cross-validated numbers above are
the ones to quote.

### Detection and ranking on the simulator

RCAEval gives the injection time, so it cannot measure detection. The
simulator (`crates/etio-sim`) can: it models request-level queueing
(M/M/c servers with backlog) over a service graph and emits realistic
OTLP traces, metrics and logs, with CPU starvation, network delay, packet
loss, error bursts, memory leaks and crashes.

`etio sim bench` runs random scenarios through the full streaming engine
(1 s windows): 15 minutes of normal traffic, then a 5-minute fault on a
random service. 72 scenarios, 24 per system size, fault kinds stratified
(104.4 M spans total):

| services | scenarios | detected | median delay | AC@1 (first analysis) | AC@3 (first analysis) | AC@1 (final analysis) | false incidents |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10 | 24 | 100 % | 7 s | 100 % | 100 % | 100 % | 0 |
| 30 | 24 | 100 % | 9 s | 100 % | 100 % | 100 % | 0 |
| 100 | 24 | 100 % | 9 s | 96 % | 100 % | 96 % | 2 |

By fault kind, first-analysis and final-analysis AC@1 are **100 %** for
CPU, network delay (up from 58 % in 0.1.0 after adding `inbound_latency_p50`
and Feature Set v3), errors, packet loss (up from 83 %) and memory leaks,
and **92 %** for crashes (100 % AC@3 across every fault kind). Raising the
default `min_surprise` from 1.0 to 1.5 cut false incidents to **2** across
18 hours of fault-free traffic (the 15-minute lead-in of each scenario).
On 4 workers, the full 72-scenario suite completes in ~24.5 s (4.2–4.3 M
spans/s, ~95 MiB peak RSS).

The simulator is ours, so these numbers show that the pieces work together
at scale, not how Etio compares with other tools; that is what RCAEval is
for.

**Target selection.** An early version of the benchmark picked fault
targets uniformly. Some targets were services that received almost no
traffic in that topology, or none at all (unreachable from the entry
points). A fault there has no observable effect, and "missing" it is not an
error. Scenarios now draw targets among services that receive at least 0.5
requests per second in a pilot run. We mention it because the uncorrected
benchmark understated accuracy and nobody would have noticed a design that
overstated it the same way.

## What did not work

**Modality dropout.** The learned model was worse than the heuristic on
RE3-SS (0.57 against 0.88), and our hypothesis was that it had learned to
rely on trace and log features that Sock Shop lacks. We trained with
*modality dropout* (duplicates of the training incidents with trace and log
features removed, 240 extra incidents). It made things worse: RE3-SS fell to
0.31 and the pooled score from 0.931 to 0.913. The option remains
(`etio-eval train --augment`), off by default.

**The wrong diagnosis.** The hypothesis behind modality dropout was wrong.
Looking at the failures case by case showed the actual cause: in code-level
faults, the telling series are often error counters that were *exactly
zero* in the reference period, and the scoring discarded series with a
constant reference (their robust scale is zero). The signal was being thrown
away before the model saw it. Scoring such series by how persistently the
abnormal period deviates (and counting services that go silent) brought
RE3-SS to 0.94 and helped every other suite a little. The lesson we took:
inspect the failures before designing a fix for a hypothesis.

**Scaling with the abnormal period.** The first version scored RE1 at 0.68
Avg@5. Two causes: traffic series (which move in both directions whenever
anything happens) were treated as evidence, and the relative noise floor was
computed over the abnormal period too, so a large anomaly inflated its own
yardstick. Excluding traffic from the evidence (except at entry points) and
computing every scale on the reference period only fixed both.

**What the simulator did not catch.** The first run of the Docker demo,
with real services instrumented by the OpenTelemetry Python SDK, opened a
false incident before the scheduled fault, naming `catalog`. Three causes,
none visible in the simulator (whose metrics are service-scoped and exported
in lockstep with windows):

* Counter rates were computed as increments per window. The SDK exports
  every 5 s and the demo's windows were 5 s, so jitter left some windows
  without an export: `system.network.packets` "fell to zero" (108 robust
  deviations). Rates are now computed over the interval between exports.
* Every service reported `system.cpu.utilization`, which is the *host's*
  CPU; it rose because the machine was busy compiling. A host-wide event
  became five "service" anomalies. Host-scoped metrics no longer open
  incidents.
* After those fixes, a second run still opened an incident two minutes
  before the fault, triggered by `frontend` alone. An anomaly of *any*
  series of an entry point could open an incident by itself, and the
  frontend has some thirty series, most of them runtime internals (threads,
  memory, file descriptors). The rule exists for user impact, so it now
  considers only an entry point's latency, errors and traffic. Diagnosing
  this required knowing which series triggered the incident, which Etio did
  not record: incidents now carry their trigger signals.

Each fix has a regression test. The third run opened no incident during the
15 minutes before the fault, opened one 15 s after the fault began (with the
onset estimated to the second), and ranked `payment` first in every analysis
(86–88 %). The simulator benchmark was unchanged by these fixes.

## Limitations

* **Fault injection is not production.** RCAEval's faults are clean, single
  and injected into healthy systems; real incidents overlap, cascade and
  start from states that are already degraded.
* **Three systems.** Cross-validation over three systems is a small sample
  of "unseen systems"; the intervals above capture case-level uncertainty,
  not system-level variance.
* **Offline versus streaming.** The benchmark gives the injection time;
  Etio in production estimates the incident start from its detectors. The
  simulator measures the streaming setting, but on synthetic systems.
* **Service-level answers.** Etio names a service and shows the evidence;
  it does not localise the faulty code path or resource beyond the series it
  shows.

## Reproduce

```sh
cd python
uv run --extra baselines etio-eval fetch --logs --traces      # ~3 GB into $ETIO_DATA_DIR/rcaeval
uv run --extra baselines etio-eval run --sources metrics traces logs \
    --methods etio max_score baro nsigma random_walk rcaeval_baro rcaeval_nsigma
uv run etio-eval train --out ../eval/out/model.json           # nested CV tables + a model
uv run etio-eval report ../eval/out/run.json --compare etio baro
cd .. && cargo run --release -- sim bench --json eval/out/sim-bench.json
```

Runs record their provenance (versions, dataset revision, configuration)
in the output file, without host names or paths.
