//! Scenarios with ground truth, and running them through the engine.

use etio_core::Sym;
use etio_engine::{Engine, EngineConfig, Event, LogEntry, MetricKind, MetricPoint};
use etio_pipeline::logs::Severity;
use etio_pipeline::{Span, SpanKind, SpanStatus};
use serde::{Deserialize, Serialize};

use crate::sim::{Fault, FaultKind, SimSink, Simulation, Workload};
use crate::topology::{Kind, Topology};

/// A reproducible experiment: a system, a workload and faults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    /// Human-readable name.
    pub name: String,
    /// The system.
    pub topology: Topology,
    /// Traffic.
    pub workload: Workload,
    /// Injected faults (the ground truth).
    pub faults: Vec<Fault>,
    /// Random seed.
    pub seed: u64,
    /// Length, seconds.
    pub duration_s: f64,
}

/// What happened when a scenario ran through the engine.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outcome {
    /// Scenario name.
    pub scenario: String,
    /// Number of services.
    pub services: usize,
    /// Injected fault (first one).
    pub fault: Option<Fault>,
    /// Incidents opened before the fault (false alarms).
    pub false_incidents: usize,
    /// Seconds from fault start to the incident opening, if detected.
    pub detection_delay_s: Option<f64>,
    /// 1-based rank of the faulty service in the first analysis of the incident.
    pub first_rank: Option<usize>,
    /// Rank in the last analysis of the incident.
    pub last_rank: Option<usize>,
    /// Top candidate of the first analysis.
    pub first_top: Option<String>,
    /// Spans processed.
    pub spans: u64,
}

impl Scenario {
    /// The engine configuration used for simulated scenarios: one-second
    /// windows so that short scenarios have enough history.
    #[must_use]
    pub fn engine_config() -> EngineConfig {
        let mut cfg = EngineConfig {
            resolution: std::time::Duration::from_secs(1),
            lateness: std::time::Duration::from_secs(4),
            trace_timeout: std::time::Duration::from_secs(2),
            retention: std::time::Duration::from_secs(60 * 60),
            ..EngineConfig::default()
        };
        cfg.incident.reference = std::time::Duration::from_secs(10 * 60);
        cfg.incident.rca_delay = std::time::Duration::from_secs(20);
        cfg.incident.resolve_after = std::time::Duration::from_secs(90);
        cfg
    }

    /// The fault kinds of the scale benchmark, for application services.
    pub const KINDS: [&'static str; 6] = ["cpu", "delay", "loss", "errors", "memory_leak", "crash"];

    /// A random scenario: a layered topology of `services` services and one
    /// fault of kind `KINDS[kind % 6]` on a random service, starting after
    /// `warmup_s`. Datastores only receive the kinds that apply to them.
    #[must_use]
    pub fn random_with_kind(services: usize, seed: u64, kind: usize, warmup_s: f64, fault_s: f64) -> Self {
        let mut s = Self::random(services, seed, warmup_s, fault_s);
        let target = s.faults[0].target.clone();
        let is_store = s.topology.services.iter().any(|x| x.name == target && x.kind == Kind::Datastore);
        s.faults[0].kind = match (Self::KINDS[kind % Self::KINDS.len()], is_store) {
            ("cpu", true) => FaultKind::Cpu { factor: 8.0 },
            ("cpu", false) => FaultKind::Cpu { factor: 6.0 },
            ("delay", true) => FaultKind::Delay { ms: 40.0 },
            ("delay", false) | ("loss", true) => FaultKind::Delay { ms: 60.0 },
            ("loss", false) => FaultKind::Loss { rate: 0.15 },
            ("errors", _) => FaultKind::Errors { rate: 0.25 },
            ("memory_leak", false) => FaultKind::MemoryLeak { mb_per_s: 4.0 },
            ("crash", false) => FaultKind::Crash,
            (_, true) => FaultKind::Cpu { factor: 8.0 },
            _ => FaultKind::Crash,
        };
        s.name = format!("layered-{services}-{seed}-{}", s.faults[0].kind.name());
        s
    }

    /// A random scenario: a layered topology of `services` services and one
    /// random fault on a random service, starting after `warmup_s`.
    #[must_use]
    pub fn random(services: usize, seed: u64, warmup_s: f64, fault_s: f64) -> Self {
        let topology = Topology::layered(services, seed);
        let workload = Workload { rate: 25.0, ..Workload::default() };
        let mut rng = etio_core::rng::Rng::seed_from_u64(seed).fork("scenario");
        // Faults target services that actually receive traffic (at least
        // 0.5 calls/s in a pilot run): a fault in a service nobody calls has
        // no symptom, and counting it as a miss would measure the topology
        // generator, not the engine. Entry services (the gateways) are excluded.
        let traffic = Self::pilot_traffic(&topology, &workload, seed);
        let busy: Vec<usize> = (0..topology.services.len())
            .filter(|&i| !topology.entries.iter().any(|e| e.service == i) && traffic[i] >= 0.5)
            .collect();
        let candidates: Vec<usize> = if busy.is_empty() {
            (0..topology.services.len()).filter(|&i| !topology.entries.iter().any(|e| e.service == i)).collect()
        } else {
            busy
        };
        let target = candidates[rng.index(candidates.len())];
        let is_store = topology.services[target].kind == Kind::Datastore;
        let kinds: Vec<FaultKind> = if is_store {
            vec![FaultKind::Cpu { factor: 8.0 }, FaultKind::Delay { ms: 40.0 }, FaultKind::Errors { rate: 0.3 }]
        } else {
            vec![
                FaultKind::Cpu { factor: 6.0 },
                FaultKind::Delay { ms: 60.0 },
                FaultKind::Loss { rate: 0.15 },
                FaultKind::Errors { rate: 0.25 },
                FaultKind::MemoryLeak { mb_per_s: 4.0 },
                FaultKind::Crash,
            ]
        };
        let kind = kinds[rng.index(kinds.len())].clone();
        let fault =
            Fault { target: topology.services[target].name.clone(), kind, start_s: warmup_s, duration_s: fault_s };
        Self {
            name: format!("layered-{services}-{seed}"),
            topology,
            workload,
            faults: vec![fault],
            seed,
            duration_s: warmup_s + fault_s + 60.0,
        }
    }

    /// Calls per second received by each service during a one-minute pilot run.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn pilot_traffic(topology: &Topology, workload: &Workload, seed: u64) -> Vec<f64> {
        struct PilotSink(Vec<usize>);
        impl SimSink for PilotSink {
            fn wants_logs(&self) -> bool {
                false
            }
            fn push_server_span(
                &mut self,
                _: &Topology,
                _: u128,
                _: u64,
                _: u64,
                _: usize,
                _: usize,
                _: f64,
                _: f64,
                _: bool,
            ) {
            }
            fn push_client_span(
                &mut self,
                _: &Topology,
                _: &[String],
                _: u128,
                _: u64,
                _: u64,
                _: usize,
                target: usize,
                _: bool,
                _: f64,
                _: f64,
                _: bool,
            ) {
                self.0[target] += 1;
            }
            fn push_metric(&mut self, _: usize, _: &'static str, _: f64, _: f64) {}
            fn push_log(&mut self, _: usize, _: f64, _: bool, _: String) {}
        }
        let Ok(mut sim) = Simulation::new(topology.clone(), workload.clone(), Vec::new(), seed ^ 0x5eed) else {
            return vec![0.0; topology.services.len()];
        };
        let mut sink = PilotSink(vec![0usize; topology.services.len()]);
        for _ in 0..60 {
            sim.step_with(1.0, &mut sink);
        }
        sink.0.into_iter().map(|c| c as f64 / 60.0).collect()
    }

    /// Runs the scenario through a fresh engine, in accelerated time.
    ///
    /// # Errors
    /// Fails if the scenario is invalid.
    pub fn run(&self, cfg: EngineConfig) -> Result<Outcome, String> {
        struct DirectSink {
            t0: i64,
            svc_syms: Vec<Sym>,
            op_syms: Vec<Vec<Sym>>,
            call_syms: Vec<Sym>,
            cpu_sym: Sym,
            mem_sym: Sym,
            spans: Vec<Span>,
            metrics: Vec<MetricPoint>,
            logs: Vec<(Sym, i64, bool, String)>,
        }
        #[inline]
        #[allow(clippy::cast_possible_truncation)]
        fn ns(t0: i64, t: f64) -> i64 {
            t0 + (t * 1e9).round() as i64
        }
        impl SimSink for DirectSink {
            fn push_server_span(
                &mut self,
                _: &Topology,
                trace_id: u128,
                span_id: u64,
                parent_id: u64,
                service: usize,
                op: usize,
                start: f64,
                end: f64,
                error: bool,
            ) {
                self.spans.push(Span {
                    trace_id,
                    span_id,
                    parent_id,
                    service: self.svc_syms[service],
                    operation: self.op_syms[service][op],
                    kind: SpanKind::Server,
                    start: ns(self.t0, start),
                    end: ns(self.t0, end),
                    status: if error { SpanStatus::Error } else { SpanStatus::Unset },
                    peer: Sym::EMPTY,
                });
            }

            fn push_client_span(
                &mut self,
                _: &Topology,
                _: &[String],
                trace_id: u128,
                span_id: u64,
                parent_id: u64,
                caller: usize,
                target: usize,
                _: bool,
                start: f64,
                end: f64,
                error: bool,
            ) {
                self.spans.push(Span {
                    trace_id,
                    span_id,
                    parent_id,
                    service: self.svc_syms[caller],
                    operation: self.call_syms[target],
                    kind: SpanKind::Client,
                    start: ns(self.t0, start),
                    end: ns(self.t0, end),
                    status: if error { SpanStatus::Error } else { SpanStatus::Unset },
                    peer: self.svc_syms[target],
                });
            }

            fn push_metric(&mut self, service: usize, name: &'static str, t: f64, value: f64) {
                let sym = match name {
                    "container.cpu.utilization" => self.cpu_sym,
                    "container.memory.usage" => self.mem_sym,
                    _ => return,
                };
                self.metrics.push(MetricPoint {
                    service: self.svc_syms[service],
                    name: sym,
                    stream: (service as u64) << 8 | u64::from(name.len() as u8),
                    ts: ns(self.t0, t),
                    value,
                    kind: MetricKind::Gauge,
                });
            }

            fn push_log(&mut self, service: usize, t: f64, error: bool, body: String) {
                self.logs.push((self.svc_syms[service], ns(self.t0, t), error, body));
            }
        }

        let mut engine = Engine::new(cfg).map_err(|e| e.to_string())?;
        let mut sim = Simulation::new(self.topology.clone(), self.workload.clone(), self.faults.clone(), self.seed)?;
        let interner = engine.interner().clone();
        let svc_syms: Vec<Sym> = self.topology.services.iter().map(|s| interner.intern(&s.name)).collect();
        let mut call_syms = Vec::with_capacity(self.topology.services.len());
        let mut op_syms = Vec::with_capacity(self.topology.services.len());
        for s in &self.topology.services {
            call_syms.push(interner.intern(&format!("call {}", s.name)));
            op_syms.push(s.ops.iter().map(|op| interner.intern(&op.name)).collect());
        }
        let cpu_sym = interner.intern("container.cpu.utilization");
        let mem_sym = interner.intern("container.memory.usage");
        let t0: i64 = 1_700_000_000_000_000_000;
        let tick = 0.5;
        let mut events: Vec<(f64, Event)> = Vec::new();
        let mut sink = DirectSink {
            t0,
            svc_syms,
            op_syms,
            call_syms,
            cpu_sym,
            mem_sym,
            spans: Vec::new(),
            metrics: Vec::new(),
            logs: Vec::new(),
        };
        while sim.time() < self.duration_s {
            sink.spans.clear();
            sink.metrics.clear();
            sink.logs.clear();
            sim.step_with(tick, &mut sink);
            engine.ingest_spans(sink.spans.drain(..));
            engine.ingest_metrics(&sink.metrics);
            engine.ingest_logs_iter(sink.logs.iter().map(|(svc, ts, error, body)| LogEntry {
                ts: *ts,
                service: *svc,
                body,
                severity: Some(if *error { Severity::Error } else { Severity::Info }),
            }));
            #[allow(clippy::cast_possible_truncation)]
            let now = t0 + (sim.time() * 1e9) as i64;
            for e in engine.advance(now) {
                events.push((sim.time(), e));
            }
        }
        for e in engine.flush() {
            events.push((sim.time(), e));
        }
        let fault = self.faults.first().cloned();
        let fault_start = fault.as_ref().map_or(f64::INFINITY, |f| f.start_s);
        let false_incidents =
            events.iter().filter(|(t, e)| matches!(e, Event::IncidentOpened { .. }) && *t < fault_start).count();
        let opened = events.iter().find(|(t, e)| matches!(e, Event::IncidentOpened { .. }) && *t >= fault_start);
        let incident_id = opened.and_then(|(_, e)| match e {
            Event::IncidentOpened { incident } => Some(incident.id.clone()),
            _ => None,
        });
        let analyses: Vec<&etio_analysis::RcaResult> = events
            .iter()
            .filter_map(|(_, e)| match e {
                Event::IncidentAnalyzed { incident } | Event::IncidentResolved { incident }
                    if Some(&incident.id) == incident_id.as_ref() =>
                {
                    incident.rca.as_ref()
                }
                _ => None,
            })
            .collect();
        let target = fault.as_ref().map(|f| f.target.as_str()).unwrap_or_default();
        Ok(Outcome {
            scenario: self.name.clone(),
            services: self.topology.services.len(),
            detection_delay_s: opened.map(|(t, _)| t - fault_start),
            first_rank: analyses.first().and_then(|r| r.rank_of(target)),
            last_rank: analyses.last().and_then(|r| r.rank_of(target)),
            first_top: analyses.first().and_then(|r| r.ranking.first()).map(|r| r.service.clone()),
            fault,
            false_incidents,
            spans: engine.stats().spans,
        })
    }
}
