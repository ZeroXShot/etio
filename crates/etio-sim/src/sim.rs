//! The simulation: requests flowing through a topology under faults.
//!
//! Each request is expanded depth-first into its span tree. Interactions
//! between requests are captured with a *mean-field* queueing model rather
//! than explicit queues: every service tracks the processing work it has
//! received recently (an exponentially weighted busy-time rate); its
//! utilisation `ρ = work rate / capacity` sets the queueing delay through
//! Sakasegawa's M/M/c approximation, and when `ρ > 1` a backlog accumulates
//! and drains at the service's capacity. A CPU fault that doubles processing
//! time therefore does not double latency: it pushes `ρ` towards 1, waits
//! explode non-linearly, callers hit their timeouts and errors propagate
//! upstream, as in real systems. The model is O(spans) and deterministic.

use etio_core::rng::Rng;
use serde::{Deserialize, Serialize};

use crate::topology::{Kind, Topology};

const MS: f64 = 1e-3;

/// What goes wrong.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FaultKind {
    /// Processing takes `factor` times longer (CPU starvation or contention).
    Cpu {
        /// Slowdown factor (> 1).
        factor: f64,
    },
    /// Network delay added to every call into the target.
    Delay {
        /// Added one-way delay, milliseconds.
        ms: f64,
    },
    /// A fraction of calls into the target lose packets and wait for retransmission.
    Loss {
        /// Fraction of affected calls.
        rate: f64,
    },
    /// The target fails requests (a bug, a bad deployment).
    Errors {
        /// Failure probability.
        rate: f64,
    },
    /// Memory grows until the process is killed and restarts.
    MemoryLeak {
        /// Growth, MiB per second.
        mb_per_s: f64,
    },
    /// The target is down: connections are refused and it emits nothing.
    Crash,
}

impl FaultKind {
    /// Short name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Cpu { .. } => "cpu",
            Self::Delay { .. } => "delay",
            Self::Loss { .. } => "loss",
            Self::Errors { .. } => "errors",
            Self::MemoryLeak { .. } => "memory_leak",
            Self::Crash => "crash",
        }
    }
}

/// A fault injected into one service for a period.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fault {
    /// Target service name.
    pub target: String,
    /// What happens.
    pub kind: FaultKind,
    /// Start, seconds after the beginning of the scenario.
    pub start_s: f64,
    /// Duration, seconds.
    pub duration_s: f64,
}

impl Fault {
    fn active(&self, t: f64) -> bool {
        t >= self.start_s && t < self.start_s + self.duration_s
    }
}

/// Compact internal error cause passed up the simulated call tree so error
/// strings are formatted only when a caller actually emits a log line.
#[derive(Copy, Clone)]
enum FailCause {
    Timeout { target: usize, timeout_ms: f64 },
    Refused(usize),
    Query(usize),
    Upstream(usize),
}

impl FailCause {
    fn format(self, topology: &Topology) -> String {
        match self {
            Self::Timeout { target, timeout_ms } => {
                format!("timeout calling {} after {timeout_ms:.0} ms", topology.services[target].name)
            }
            Self::Refused(target) => format!("connection refused by {}", topology.services[target].name),
            Self::Query(target) => format!("{} query failed", topology.services[target].name),
            Self::Upstream(target) => format!("upstream {} returned an error", topology.services[target].name),
        }
    }
}

/// Sink for simulated telemetry so internal callers (warm-up, pilot traffic,
/// scale benchmarks) can consume spans/metrics/logs without intermediate
/// `String` allocations while preserving bit-for-bit identical RNG draws.
pub(crate) trait SimSink {
    fn wants_logs(&self) -> bool {
        true
    }
    #[allow(clippy::too_many_arguments)]
    fn push_server_span(
        &mut self,
        topology: &Topology,
        trace_id: u128,
        span_id: u64,
        parent_id: u64,
        service: usize,
        op: usize,
        start: f64,
        end: f64,
        error: bool,
    );
    #[allow(clippy::too_many_arguments)]
    fn push_client_span(
        &mut self,
        topology: &Topology,
        call_names: &[String],
        trace_id: u128,
        span_id: u64,
        parent_id: u64,
        caller: usize,
        target: usize,
        is_datastore: bool,
        start: f64,
        end: f64,
        error: bool,
    );
    fn push_metric(&mut self, service: usize, name: &'static str, t: f64, value: f64);
    fn push_log(&mut self, service: usize, t: f64, error: bool, body: String);
}

struct NullSink;

impl SimSink for NullSink {
    fn wants_logs(&self) -> bool {
        false
    }
    fn push_server_span(&mut self, _: &Topology, _: u128, _: u64, _: u64, _: usize, _: usize, _: f64, _: f64, _: bool) {
    }
    fn push_client_span(
        &mut self,
        _: &Topology,
        _: &[String],
        _: u128,
        _: u64,
        _: u64,
        _: usize,
        _: usize,
        _: bool,
        _: f64,
        _: f64,
        _: bool,
    ) {
    }
    fn push_metric(&mut self, _: usize, _: &'static str, _: f64, _: f64) {}
    fn push_log(&mut self, _: usize, _: f64, _: bool, _: String) {}
}

struct BatchSink<'a>(&'a mut Batch);

impl SimSink for BatchSink<'_> {
    fn push_server_span(
        &mut self,
        topology: &Topology,
        trace_id: u128,
        span_id: u64,
        parent_id: u64,
        service: usize,
        op: usize,
        start: f64,
        end: f64,
        error: bool,
    ) {
        self.0.spans.push(SimSpan {
            trace_id,
            span_id,
            parent_id,
            service,
            name: topology.services[service].ops[op].name.clone(),
            server: true,
            start,
            end,
            error,
            db: None,
            peer: None,
        });
    }

    fn push_client_span(
        &mut self,
        topology: &Topology,
        call_names: &[String],
        trace_id: u128,
        span_id: u64,
        parent_id: u64,
        caller: usize,
        target: usize,
        is_datastore: bool,
        start: f64,
        end: f64,
        error: bool,
    ) {
        let target_name = topology.services[target].name.clone();
        let db = is_datastore.then(|| target_name.clone());
        self.0.spans.push(SimSpan {
            trace_id,
            span_id,
            parent_id,
            service: caller,
            name: call_names[target].clone(),
            server: false,
            start,
            end,
            error,
            db,
            peer: Some(target_name),
        });
    }

    fn push_metric(&mut self, service: usize, name: &'static str, t: f64, value: f64) {
        self.0.metrics.push(SimMetric { service, name, t, value });
    }

    fn push_log(&mut self, service: usize, t: f64, error: bool, body: String) {
        self.0.logs.push(SimLog { service, t, error, body });
    }
}

/// A simulated span.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimSpan {
    /// Trace identifier.
    pub trace_id: u128,
    /// Span identifier.
    pub span_id: u64,
    /// Parent span identifier (0 for roots).
    pub parent_id: u64,
    /// Emitting service index.
    pub service: usize,
    /// Operation name.
    pub name: String,
    /// `true` for server spans, `false` for client spans.
    pub server: bool,
    /// Start, seconds since the scenario start.
    pub start: f64,
    /// End, seconds since the scenario start.
    pub end: f64,
    /// Failed.
    pub error: bool,
    /// Datastore name for client spans to uninstrumented datastores.
    pub db: Option<String>,
    /// Called service for client spans (`peer.service`).
    pub peer: Option<String>,
}

/// A simulated metric sample.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SimMetric {
    /// Service index.
    pub service: usize,
    /// Metric name.
    pub name: &'static str,
    /// Time, seconds since the scenario start.
    pub t: f64,
    /// Value.
    pub value: f64,
}

/// A simulated log line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimLog {
    /// Service index.
    pub service: usize,
    /// Time, seconds since the scenario start.
    pub t: f64,
    /// Error severity.
    pub error: bool,
    /// Text.
    pub body: String,
}

/// Telemetry produced during one tick.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Batch {
    /// Spans that ended during the tick.
    pub spans: Vec<SimSpan>,
    /// Metric samples.
    pub metrics: Vec<SimMetric>,
    /// Log lines.
    pub logs: Vec<SimLog>,
}

#[derive(Clone, Debug)]
struct ServiceState {
    /// EWMA of processing seconds received per second.
    work_rate: f64,
    /// Queued work in excess of capacity, seconds of processing.
    backlog: f64,
    /// Work received during the current tick.
    tick_work: f64,
    memory_mb: f64,
    down_until: f64,
    requests: u64,
    errors: u64,
}

/// Parameters of a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workload {
    /// Mean requests per second at the entry points.
    pub rate: f64,
    /// Amplitude of a slow sinusoidal modulation of the rate (0 = flat).
    pub modulation: f64,
    /// Period of the modulation, seconds.
    pub period_s: f64,
    /// Fraction of successful requests that log a line.
    pub log_sampling: f64,
    /// Interval between metric samples, seconds.
    pub metric_interval_s: f64,
}

impl Default for Workload {
    fn default() -> Self {
        Self { rate: 40.0, modulation: 0.2, period_s: 1_800.0, log_sampling: 0.05, metric_interval_s: 5.0 }
    }
}

/// The simulator.
#[derive(Debug)]
pub struct Simulation {
    topology: Topology,
    workload: Workload,
    faults: Vec<Fault>,
    /// Indices into `faults` targeting each service (empty for healthy services).
    faults_by_svc: Vec<Vec<usize>>,
    /// Pre-formatted `"call {name}"` span names per target service.
    call_names: Vec<String>,
    state: Vec<ServiceState>,
    rng: Rng,
    t: f64,
    next_metrics: f64,
    next_id: u64,
    total_weight: f64,
}

const SMOOTHING_S: f64 = 10.0;
const WARMUP_S: f64 = 120.0;
const MEMORY_LIMIT_FACTOR: f64 = 2.5;
const RESTART_S: f64 = 20.0;

/// Sakasegawa's approximation of the mean M/M/c queueing delay.
fn queue_wait(rho: f64, servers: f64, mean_service: f64) -> f64 {
    let rho = rho.clamp(0.0, 0.995);
    let c = servers.max(1.0);
    mean_service * rho.powf((2.0 * (c + 1.0)).sqrt() - 1.0) / (c * (1.0 - rho))
}

impl Simulation {
    /// Creates a simulation.
    ///
    /// # Errors
    /// Fails if the topology is invalid or a fault targets an unknown service.
    pub fn new(topology: Topology, workload: Workload, faults: Vec<Fault>, seed: u64) -> Result<Self, String> {
        topology.validate().map_err(|e| e.to_string())?;
        let mut faults_by_svc = vec![Vec::new(); topology.services.len()];
        for (fi, f) in faults.iter().enumerate() {
            let Some(idx) = topology.service_index(&f.target) else {
                return Err(format!("fault targets unknown service `{}`", f.target));
            };
            faults_by_svc[idx].push(fi);
        }
        let call_names: Vec<String> = topology.services.iter().map(|s| format!("call {}", s.name)).collect();
        let state: Vec<ServiceState> = topology
            .services
            .iter()
            .map(|s| ServiceState {
                work_rate: 0.0,
                backlog: 0.0,
                tick_work: 0.0,
                memory_mb: s.memory_mb,
                down_until: -1.0,
                requests: 0,
                errors: 0,
            })
            .collect();
        let total_weight = topology.entries.iter().map(|e| e.weight).sum();
        let mut sim = Self {
            topology,
            workload,
            faults: Vec::new(),
            faults_by_svc: vec![Vec::new(); state.len()],
            call_names,
            state,
            rng: Rng::seed_from_u64(seed).fork("simulation"),
            t: 0.0,
            next_metrics: 0.0,
            next_id: 1,
            total_weight,
        };
        // A monitored system is already running when monitoring starts: run
        // a silent warm-up so load estimates, queues and memory start in
        // steady state instead of ramping up from zero.
        let mut null_sink = NullSink;
        for _ in 0..(WARMUP_S / 0.5) as usize {
            sim.step_with(0.5, &mut null_sink);
        }
        sim.t = 0.0;
        sim.next_metrics = 0.0;
        sim.faults = faults;
        sim.faults_by_svc = faults_by_svc;
        Ok(sim)
    }

    /// Seconds simulated so far.
    #[must_use]
    pub const fn time(&self) -> f64 {
        self.t
    }

    /// The topology.
    #[must_use]
    pub const fn topology(&self) -> &Topology {
        &self.topology
    }

    #[inline]
    fn fault_on(&self, svc: usize, t: f64) -> impl Iterator<Item = &FaultKind> {
        self.faults_by_svc[svc].iter().filter_map(move |&idx| {
            let f = &self.faults[idx];
            f.active(t).then_some(&f.kind)
        })
    }

    fn cpu_factor(&self, svc: usize, t: f64) -> f64 {
        self.fault_on(svc, t).map(|k| if let FaultKind::Cpu { factor } = k { *factor } else { 1.0 }).fold(1.0, f64::max)
    }

    fn is_down(&self, svc: usize, t: f64) -> bool {
        t < self.state[svc].down_until || self.fault_on(svc, t).any(|k| matches!(k, FaultKind::Crash))
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Advances the simulation by `dt` seconds and returns the telemetry produced.
    #[allow(clippy::cast_precision_loss)]
    pub fn step(&mut self, dt: f64) -> Batch {
        let mut batch = Batch::default();
        self.step_with(dt, &mut BatchSink(&mut batch));
        batch
    }

    /// Advances the simulation by `dt` seconds, writing telemetry directly into `sink`.
    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn step_with<S: SimSink>(&mut self, dt: f64, sink: &mut S) {
        let (t0, t1) = (self.t, self.t + dt);
        let phase = std::f64::consts::TAU * t0 / self.workload.period_s.max(1.0);
        let rate = (self.workload.rate * (1.0 + self.workload.modulation * phase.sin())).max(0.0);
        let arrivals = self.rng.poisson(rate * dt);
        let mut starts: Vec<f64> = (0..arrivals).map(|_| self.rng.uniform(t0, t1)).collect();
        starts.sort_by(f64::total_cmp);
        for start in starts {
            let mut pick = self.rng.f64() * self.total_weight;
            let mut entry = &self.topology.entries[0];
            for e in &self.topology.entries {
                if pick < e.weight {
                    entry = e;
                    break;
                }
                pick -= e.weight;
            }
            let (svc, op) = (entry.service, entry.op);
            let trace = (u128::from(self.rng.next_u64()) << 64) | u128::from(self.rng.next_u64()) | 1;
            self.execute(svc, op, start, trace, 0, 0, sink);
        }
        self.advance_state(t1, dt, sink);
        self.t = t1;
    }

    /// Updates load estimates, memory, restarts; emits metrics when due.
    #[allow(clippy::cast_precision_loss)]
    fn advance_state<S: SimSink>(&mut self, t: f64, dt: f64, sink: &mut S) {
        let alpha = 1.0 - (-dt / SMOOTHING_S).exp();
        for i in 0..self.state.len() {
            let capacity = self.topology.services[i].capacity;
            let received = self.state[i].tick_work / dt;
            let st = &mut self.state[i];
            st.work_rate += alpha * (received - st.work_rate);
            st.backlog = (st.backlog + (received - capacity) * dt).max(0.0);
            st.tick_work = 0.0;
        }
        for i in 0..self.state.len() {
            let leak: f64 = self
                .fault_on(i, t)
                .map(|k| if let FaultKind::MemoryLeak { mb_per_s } = k { *mb_per_s } else { 0.0 })
                .sum();
            let base = self.topology.services[i].memory_mb;
            let st = &mut self.state[i];
            if t >= st.down_until {
                st.memory_mb += leak * dt;
                // Leak-free services drift back to their baseline.
                if leak == 0.0 {
                    st.memory_mb += (base - st.memory_mb) * (1.0 - (-dt / 60.0).exp());
                }
                if st.memory_mb > base * MEMORY_LIMIT_FACTOR {
                    // OOM kill: the process restarts with an empty heap.
                    st.down_until = t + RESTART_S;
                    st.memory_mb = base;
                    if sink.wants_logs() {
                        sink.push_log(i, t, true, "java.lang.OutOfMemoryError: Java heap space".into());
                    }
                }
            }
            st.memory_mb = st.memory_mb.max(base * 0.5);
        }
        if t >= self.next_metrics {
            self.next_metrics = t + self.workload.metric_interval_s;
            for i in 0..self.state.len() {
                if self.is_down(i, t) {
                    continue; // a dead process exports nothing
                }
                let capacity = self.topology.services[i].capacity;
                let cpu_extra = if self.cpu_factor(i, t) > 1.0 { 0.35 } else { 0.0 };
                let util = (self.state[i].work_rate / capacity).min(1.0);
                let cpu = (util * 0.8 + 0.03 + cpu_extra + self.rng.normal(0.0, 0.01)).clamp(0.0, 1.0);
                let mem = self.state[i].memory_mb * (1.0 + self.rng.normal(0.0, 0.004));
                sink.push_metric(i, "container.cpu.utilization", t, cpu);
                sink.push_metric(i, "container.memory.usage", t, mem * 1_048_576.0);
            }
        }
    }

    /// Executes one call to `svc/op` arriving at `start`; returns `(end, error)`.
    #[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
    fn execute<S: SimSink>(
        &mut self,
        svc: usize,
        op: usize,
        start: f64,
        trace: u128,
        parent: u64,
        depth: usize,
        sink: &mut S,
    ) -> (f64, bool) {
        if depth > 16 {
            return (start, true);
        }
        let (capacity, work_ms, tail, base_error_rate, n_calls) = {
            let service = &self.topology.services[svc];
            let operation = &service.ops[op];
            (service.capacity, operation.work_ms, operation.tail, operation.error_rate, operation.calls.len())
        };
        let cpu = self.cpu_factor(svc, start);
        let work = self.rng.lognormal_median_p99(work_ms * MS, tail) * cpu;
        self.state[svc].tick_work += work;
        let mean_work = work_ms * MS * cpu;
        let st = &self.state[svc];
        let rho = st.work_rate / capacity;
        let wait = queue_wait(rho, capacity, mean_work) + st.backlog / capacity;
        let span_id = self.id();
        self.state[svc].requests += 1;

        let mut t = start + wait + work * 0.4;
        let mut failed_child: Option<FailCause> = None;
        let mut group_start = t;
        let mut group_end = t;
        for c_idx in 0..n_calls {
            let call = self.topology.services[svc].ops[op].calls[c_idx];
            if !self.rng.chance(call.probability) {
                continue;
            }
            let call_start = if call.parallel { group_start } else { group_end };
            if !call.parallel {
                group_start = group_end;
            }
            let (end, error, cause) =
                self.call(svc, call.service, call.op, call.timeout_ms * MS, call_start, trace, span_id, depth, sink);
            group_end = group_end.max(end);
            if error && failed_child.is_none() {
                failed_child = cause;
            }
            t = group_end;
        }
        t = t.max(group_end) + work * 0.6;

        let own_error_rate = base_error_rate
            + self
                .fault_on(svc, start)
                .map(|k| if let FaultKind::Errors { rate } = k { *rate } else { 0.0 })
                .sum::<f64>();
        let own_error = self.rng.chance(own_error_rate);
        let propagated = failed_child.is_some() && self.rng.chance(0.9);
        let error = own_error || propagated;
        if error {
            self.state[svc].errors += 1;
            if own_error {
                let req_id = self.rng.below(1_000_000);
                if sink.wants_logs() {
                    let op_name = &self.topology.services[svc].ops[op].name;
                    let body = format!(
                        "{op_name} failed: java.lang.IllegalStateException: invariant violated for request {req_id}"
                    );
                    sink.push_log(svc, t, true, body);
                }
            } else if sink.wants_logs() {
                let op_name = &self.topology.services[svc].ops[op].name;
                let cause_str = failed_child.map_or_else(String::new, |c| c.format(&self.topology));
                sink.push_log(svc, t, true, format!("{op_name} failed: {cause_str}"));
            }
        } else if self.rng.chance(self.workload.log_sampling) && sink.wants_logs() {
            let op_name = &self.topology.services[svc].ops[op].name;
            sink.push_log(svc, t, false, format!("{op_name} completed in {:.1} ms", (t - start) * 1e3));
        }
        sink.push_server_span(&self.topology, trace, span_id, parent, svc, op, start, t, error);
        (t, error)
    }

    /// A client call from `caller` to `target`; returns `(end, error, cause)`.
    #[allow(clippy::too_many_arguments)]
    fn call<S: SimSink>(
        &mut self,
        caller: usize,
        target: usize,
        op: usize,
        timeout: f64,
        start: f64,
        trace: u128,
        parent: u64,
        depth: usize,
        sink: &mut S,
    ) -> (f64, bool, Option<FailCause>) {
        let client_id = self.id();
        let delay: f64 =
            self.fault_on(target, start).map(|k| if let FaultKind::Delay { ms } = k { *ms * MS } else { 0.0 }).sum();
        let loss: f64 =
            self.fault_on(target, start).map(|k| if let FaultKind::Loss { rate } = k { *rate } else { 0.0 }).sum();
        let mut net = 0.3 * MS + self.rng.exponential(1.0 / (0.2 * MS)) + delay;
        if self.rng.chance(loss) {
            // A lost packet costs a retransmission timeout (200 ms, doubling).
            let mut rto = 0.2;
            while self.rng.chance(loss) && rto < 3.2 {
                net += rto;
                rto *= 2.0;
            }
            net += rto;
        }

        let is_datastore = self.topology.services[target].kind == Kind::Datastore;
        let (callee_end, callee_error, cause_kind) = if self.is_down(target, start) {
            (start + 2.0 * MS, true, 1u8)
        } else if is_datastore {
            let op_work = self.topology.services[target].ops[op].work_ms * MS * self.cpu_factor(target, start);
            let work = self.rng.lognormal_median_p99(op_work, 4.0);
            self.state[target].tick_work += work;
            let st = &self.state[target];
            let cap = self.topology.services[target].capacity;
            let wait = queue_wait(st.work_rate / cap, cap, op_work) + st.backlog / cap;
            let failed = self.rng.chance(
                self.fault_on(target, start)
                    .map(|k| if let FaultKind::Errors { rate } = k { *rate } else { 0.0 })
                    .sum::<f64>(),
            );
            (start + net + wait + work, failed, 2u8)
        } else {
            let (end, error) = self.execute(target, op, start + net / 2.0, trace, client_id, depth + 1, sink);
            (end + net / 2.0, error, 3u8)
        };

        let (end, error, cause) = if callee_end - start > timeout {
            (start + timeout, true, Some(FailCause::Timeout { target, timeout_ms: timeout * 1e3 }))
        } else if callee_error {
            let c = match cause_kind {
                1 => FailCause::Refused(target),
                2 => FailCause::Query(target),
                _ => FailCause::Upstream(target),
            };
            (callee_end, true, Some(c))
        } else {
            (callee_end, false, None)
        };
        sink.push_client_span(
            &self.topology,
            &self.call_names,
            trace,
            client_id,
            parent,
            caller,
            target,
            is_datastore,
            start,
            end,
            error,
        );
        (end, error, cause)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p95(xs: &mut [f64]) -> f64 {
        xs.sort_by(f64::total_cmp);
        xs[xs.len() * 95 / 100]
    }

    fn latencies(batch: &Batch, svc: usize) -> Vec<f64> {
        batch
            .spans
            .iter()
            .filter(|s| s.server && s.service == svc && s.parent_id == 0)
            .map(|s| s.end - s.start)
            .collect()
    }

    fn run(faults: Vec<Fault>, seconds: usize) -> (Simulation, Vec<Batch>) {
        let mut sim = Simulation::new(Topology::shop(), Workload::default(), faults, 1).unwrap();
        let batches = (0..seconds).map(|_| sim.step(1.0)).collect();
        (sim, batches)
    }

    #[test]
    fn traffic_and_spans_are_consistent() {
        let (_, batches) = run(vec![], 120);
        let roots: usize = batches.iter().map(|b| b.spans.iter().filter(|s| s.parent_id == 0).count()).sum();
        // ~40 req/s for two minutes.
        assert!((4_000..5_800).contains(&roots), "{roots}");
        for b in &batches {
            for s in &b.spans {
                assert!(s.end >= s.start, "{s:?}");
            }
        }
        let metrics: usize = batches.iter().map(|b| b.metrics.len()).sum();
        assert!(metrics > 0);
    }

    #[test]
    fn cpu_fault_raises_latency_non_linearly_and_propagates() {
        let fault =
            Fault { target: "cart".into(), kind: FaultKind::Cpu { factor: 6.0 }, start_s: 120.0, duration_s: 120.0 };
        let (sim, batches) = run(vec![fault], 240);
        let cart = sim.topology().service_index("cart").unwrap();
        let before: Vec<f64> = batches[60..120]
            .iter()
            .flat_map(|b| b.spans.iter().filter(|s| s.server && s.service == cart).map(|s| s.end - s.start))
            .collect();
        let during: Vec<f64> = batches[150..240]
            .iter()
            .flat_map(|b| b.spans.iter().filter(|s| s.server && s.service == cart).map(|s| s.end - s.start))
            .collect();
        let (mut b, mut d) = (before, during);
        assert!(p95(&mut d) > 3.0 * p95(&mut b), "before {} during {}", p95(&mut b), p95(&mut d));
        // The entry point is slower too.
        let mut fe_before: Vec<f64> = batches[60..120].iter().flat_map(|x| latencies(x, 0)).collect();
        let mut fe_during: Vec<f64> = batches[150..240].iter().flat_map(|x| latencies(x, 0)).collect();
        assert!(p95(&mut fe_during) > p95(&mut fe_before));
    }

    #[test]
    fn crash_causes_connection_errors_upstream_and_silence() {
        let fault = Fault { target: "payment".into(), kind: FaultKind::Crash, start_s: 30.0, duration_s: 60.0 };
        let (sim, batches) = run(vec![fault], 90);
        let payment = sim.topology().service_index("payment").unwrap();
        let server_spans_during: usize =
            batches[40..90].iter().map(|b| b.spans.iter().filter(|s| s.server && s.service == payment).count()).sum();
        assert_eq!(server_spans_during, 0);
        let refused = batches[40..90]
            .iter()
            .flat_map(|b| &b.logs)
            .filter(|l| l.body.contains("connection refused by payment"))
            .count();
        assert!(refused > 0);
    }

    #[test]
    fn memory_leak_ends_in_restarts() {
        let fault = Fault {
            target: "cart".into(),
            kind: FaultKind::MemoryLeak { mb_per_s: 5.0 },
            start_s: 10.0,
            duration_s: 300.0,
        };
        let (_, batches) = run(vec![fault], 200);
        let ooms = batches.iter().flat_map(|b| &b.logs).filter(|l| l.body.contains("OutOfMemoryError")).count();
        assert!(ooms >= 1);
    }

    #[test]
    fn simulation_is_deterministic() {
        let (_, a) = run(vec![], 30);
        let (_, b) = run(vec![], 30);
        assert_eq!(a, b);
    }

    #[test]
    fn rejects_unknown_fault_targets() {
        let f = Fault { target: "nope".into(), kind: FaultKind::Crash, start_s: 0.0, duration_s: 1.0 };
        assert!(Simulation::new(Topology::shop(), Workload::default(), vec![f], 1).is_err());
    }
}
