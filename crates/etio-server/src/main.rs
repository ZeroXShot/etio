//! `etio`: the Etio command-line entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use etio_analysis::rca::{self, RankModel, RcaConfig, RcaInput};
use etio_server::actor::Clock;
use etio_server::config::{ClockMode, LogFormat, ServerConfig};
use etio_server::serve::Running;

/// Root-cause analysis for distributed systems, from OpenTelemetry data.
#[derive(Parser)]
#[command(name = "etio", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (OTLP receivers, engine, API).
    Serve {
        /// Configuration file (TOML).
        #[arg(short, long, env = "ETIO_CONFIG")]
        config: Option<PathBuf>,
        /// State directory (overrides `storage.dir`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Ranking model JSON (overrides the built-in model).
        #[arg(long)]
        model: Option<PathBuf>,
    },
    /// Configuration helpers.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Simulated systems: send traffic to a server, or run the scale benchmark.
    Sim {
        #[command(subcommand)]
        action: SimAction,
    },
    /// Probe a running server's readiness (for container health checks,
    /// since the image has no shell or curl). Exits non-zero when not ready.
    Health {
        /// Readiness URL. TLS certificate verification is skipped only for
        /// loopback targets or when `--insecure` is passed.
        #[arg(long, default_value = "http://127.0.0.1:7070/readyz")]
        url: String,
        /// Skip TLS certificate verification for non-loopback targets.
        #[arg(long)]
        insecure: bool,
    },
    /// Rank root causes offline, from a JSON analysis input (see `RcaInput`).
    Analyze {
        /// Input file (`-` for stdin).
        input: PathBuf,
        /// Ranking method: etio, max_score, baro, nsigma, random_walk.
        #[arg(long, default_value = "etio")]
        method: String,
        /// Ranking model JSON.
        #[arg(long)]
        model: Option<PathBuf>,
        /// Output format: `json` or `markdown`.
        #[arg(long, default_value = "json")]
        format: String,
    },
    /// Inspect persisted state snapshots.
    Snapshot {
        #[command(subcommand)]
        action: SnapshotAction,
    },
    /// Export operator feedback recorded in the SQLite store.
    Feedback {
        #[command(subcommand)]
        action: FeedbackAction,
    },
}

#[derive(Subcommand)]
enum SnapshotAction {
    /// Verify checksum and print snapshot metadata as JSON.
    Inspect {
        /// Path to `engine.snapshot`.
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum FeedbackAction {
    /// Export confirmed root causes enriched with incident predictions.
    Export {
        /// Server state directory containing `etio.sqlite`.
        #[arg(long)]
        data_dir: PathBuf,
        /// Output format: `json` or `jsonl`.
        #[arg(long, default_value = "json")]
        format: String,
    },
}

#[derive(Subcommand)]
enum SimAction {
    /// Stream OTLP from a simulated system to a server.
    Run {
        /// OTLP/gRPC endpoint.
        #[arg(long, default_value = "http://127.0.0.1:4317")]
        endpoint: String,
        /// `shop` or `layered:N[:seed]`.
        #[arg(long, default_value = "shop")]
        topology: String,
        /// Requests per second at the entry points.
        #[arg(long, default_value_t = 30.0)]
        rate: f64,
        /// Faults as `kind[=value]:target@start+duration` (repeatable).
        #[arg(long = "fault")]
        faults: Vec<String>,
        /// Simulated duration.
        #[arg(long, default_value = "30m")]
        duration: String,
        /// Simulated seconds per second (0 = as fast as possible).
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        /// File holding the bearer token expected by the server.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Random seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// Run random scenarios through the engine and report detection and ranking accuracy.
    Bench {
        /// System sizes (numbers of services).
        #[arg(long, value_delimiter = ',', default_value = "10,30,100")]
        sizes: Vec<usize>,
        /// Scenarios per size.
        #[arg(long, default_value_t = 20)]
        per_size: usize,
        /// Base seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Worker threads (default: all cores but one).
        #[arg(long)]
        workers: Option<usize>,
        /// Also write every outcome as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the default configuration.
    Default,
    /// Validate a configuration file (including environment overrides).
    Check {
        /// File to check.
        config: PathBuf,
    },
}

fn init_logging(cfg: &ServerConfig) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&cfg.log.level));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_target(false);
    match cfg.log.format {
        LogFormat::Json => builder.json().init(),
        LogFormat::Pretty => builder.init(),
    }
}

/// Maximum size of a model JSON file accepted by the CLI.
const MAX_MODEL_BYTES: u64 = 4 << 20;
/// Maximum size of an offline `analyze` JSON input read from disk or stdin.
const MAX_ANALYZE_INPUT_BYTES: u64 = 256 << 20;

fn read_bounded(mut reader: impl std::io::Read, limit: u64, label: &str) -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    reader.by_ref().take(limit.saturating_add(1)).read_to_end(&mut buf).with_context(|| format!("reading {label}"))?;
    anyhow::ensure!((buf.len() as u64) <= limit, "{label} exceeds the {limit}-byte limit");
    String::from_utf8(buf).with_context(|| format!("{label} is not valid UTF-8"))
}

fn load_model(path: &std::path::Path) -> anyhow::Result<RankModel> {
    let file = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let text = read_bounded(file, MAX_MODEL_BYTES, &path.display().to_string())?;
    RankModel::from_json(&text).with_context(|| format!("loading model {}", path.display()))
}

async fn wait_for_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { () = ctrl_c => {}, () = term => {} }
}

async fn serve(config: Option<PathBuf>, data_dir: Option<PathBuf>, model: Option<PathBuf>) -> anyhow::Result<()> {
    let mut cfg = ServerConfig::load(config.as_deref(), std::env::vars())?;
    if let Some(dir) = data_dir {
        cfg.storage.dir = Some(dir);
    }
    if let Some(m) = model {
        cfg.engine.rca.model = load_model(&m)?;
    }
    init_logging(&cfg);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), model = %cfg.engine.rca.model.name, "starting etio");
    let clock = match cfg.clock {
        ClockMode::Wall => Clock::Wall,
        ClockMode::Event => Clock::Event,
    };
    let running = Running::start(cfg, clock).await?;
    wait_for_signal().await;
    tracing::info!("shutting down");
    running.stop().await
}

fn sanitize_md_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\r' | '\n' => out.push(' '),
            '|' => out.push_str("\\|"),
            '`' => out.push('\''),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_md_text(s: &str) -> String {
    s.chars().map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c }).filter(|c| !c.is_control()).collect()
}

fn format_rca_markdown(r: &rca::RcaResult) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "# Etio Root-Cause Analysis Report\n");
    let _ = writeln!(
        out,
        "- **Method**: `{}`{}\n- **Anomaly time**: `{:.3}`\n- **Reference**: `{:.3} .. {:.3}`\n- **Abnormal**: `{:.3} .. {:.3}`",
        r.method.as_str(),
        r.model.as_deref().map_or(String::new(), |m| format!(" (`{}`)", sanitize_md_code(m))),
        r.anomaly_time,
        r.reference.0,
        r.reference.1,
        r.abnormal.0,
        r.abnormal.1
    );
    if r.skipped_series > 0 {
        let _ = writeln!(out, "- **Skipped series**: {}", r.skipped_series);
    }
    for w in &r.warnings {
        let _ = writeln!(out, "- **Warning**: {}", sanitize_md_text(w));
    }
    let _ = writeln!(out, "\n## Ranked Candidates\n\n| Rank | Service | Probability | Score | Top Signal |");
    let _ = writeln!(out, "|---:|---|---:|---:|---|");
    for c in &r.ranking {
        let top_sig = c
            .signals
            .first()
            .map_or("-".to_owned(), |s| format!("`{}` ({:.1}σ)", sanitize_md_code(&s.name), s.score.max));
        let _ = writeln!(
            out,
            "| {} | `{}` | {:.1}% | {:.3} | {} |",
            c.rank,
            sanitize_md_code(&c.service),
            c.probability * 100.0,
            c.score,
            top_sig
        );
    }
    if let Some(top) = r.ranking.first()
        && !top.reasons.is_empty()
    {
        let _ = writeln!(out, "\n## Why `{}`\n", sanitize_md_code(&top.service));
        for reason in &top.reasons {
            let _ = writeln!(out, "- {}", sanitize_md_text(reason));
        }
    }
    out
}

fn analyze(input: &std::path::Path, method: &str, model: Option<PathBuf>, format: &str) -> anyhow::Result<()> {
    let text = if input.as_os_str() == "-" {
        read_bounded(std::io::stdin(), MAX_ANALYZE_INPUT_BYTES, "stdin")?
    } else {
        let file = std::fs::File::open(input).with_context(|| format!("reading {}", input.display()))?;
        read_bounded(file, MAX_ANALYZE_INPUT_BYTES, &input.display().to_string())?
    };
    let input: RcaInput = serde_json::from_str(&text).context("parsing the analysis input")?;
    let mut cfg = RcaConfig { method: method.parse().map_err(|e: String| anyhow::anyhow!(e))?, ..RcaConfig::default() };
    if let Some(m) = model {
        cfg.model = load_model(&m)?;
    }
    let result = rca::analyze(&input, &cfg)?;
    let out = match format {
        "json" => serde_json::to_string_pretty(&result)?,
        "markdown" | "md" => format_rca_markdown(&result),
        other => anyhow::bail!("unknown format `{other}` (expected `json` or `markdown`)"),
    };
    std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes())?;
    Ok(())
}

fn snapshot_inspect(file: &std::path::Path) -> anyhow::Result<()> {
    let info = etio_server::persist::inspect_snapshot(file)?;
    let out = serde_json::to_string_pretty(&info)?;
    std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes())?;
    std::io::Write::write_all(&mut std::io::stdout(), b"\n")?;
    Ok(())
}

fn feedback_export(data_dir: &std::path::Path, format: &str) -> anyhow::Result<()> {
    let store = etio_server::persist::Store::open(data_dir)?;
    let rows = store.feedback()?;
    let mut enriched = Vec::with_capacity(rows.len());
    for row in rows {
        let inc = store.incident(&row.incident)?;
        let predicted = inc.as_ref().and_then(|i| i.top_candidate()).map(|(s, p)| (s.to_owned(), p));
        let predicted_rank = inc.as_ref().and_then(|i| i.rca.as_ref()).and_then(|r| r.rank_of(&row.root_cause));
        enriched.push(serde_json::json!({
            "incident": row.incident,
            "root_cause": row.root_cause,
            "comment": row.comment,
            "recorded_at": row.recorded_at,
            "predicted_top": predicted.as_ref().map(|(s, _)| s.as_str()),
            "predicted_probability": predicted.map(|(_, p)| p),
            "confirmed_rank": predicted_rank,
        }));
    }
    let mut stdout = std::io::stdout();
    match format {
        "json" => {
            let out = serde_json::to_string_pretty(&enriched)?;
            std::io::Write::write_all(&mut stdout, out.as_bytes())?;
            std::io::Write::write_all(&mut stdout, b"\n")?;
        }
        "jsonl" => {
            for item in &enriched {
                let line = serde_json::to_string(item)?;
                std::io::Write::write_all(&mut stdout, line.as_bytes())?;
                std::io::Write::write_all(&mut stdout, b"\n")?;
            }
        }
        other => anyhow::bail!("unknown format `{other}` (expected `json` or `jsonl`)"),
    }
    Ok(())
}

fn sim(action: SimAction) -> anyhow::Result<()> {
    match action {
        SimAction::Run { endpoint, topology, rate, faults, duration, speed, token_file, seed } => {
            tracing_subscriber::fmt().with_target(false).init();
            let opts = etio_server::simulate::DriveOptions {
                endpoint,
                topology: etio_server::simulate::parse_topology(&topology)?,
                rate,
                faults: faults.iter().map(|f| etio_server::simulate::parse_fault(f)).collect::<anyhow::Result<_>>()?,
                duration: etio_core::time::parse_duration(&duration)?,
                speed,
                token: token_file
                    .as_deref()
                    .map(etio_server::config::Secret::from_file)
                    .transpose()?
                    .map(|s| s.expose().to_owned()),
                seed,
            };
            tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(etio_server::simulate::run(opts))
        }
        SimAction::Bench { sizes, per_size, seed, workers, json } => {
            let workers = workers.unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1))
            });
            let started = std::time::Instant::now();
            let outcomes = etio_sim::bench::run(&sizes, per_size, seed, workers);
            let report = etio_sim::bench::markdown(&outcomes);
            std::io::Write::write_all(&mut std::io::stdout(), report.as_bytes())?;
            let spans: u64 = outcomes.iter().map(|o| o.spans).sum();
            let secs = started.elapsed().as_secs_f64();
            #[allow(clippy::cast_precision_loss)]
            let line = format!(
                "\n{} scenarios, {spans} spans in {secs:.1} s ({:.0} spans/s)\n",
                outcomes.len(),
                spans as f64 / secs
            );
            std::io::Write::write_all(&mut std::io::stdout(), line.as_bytes())?;
            if let Some(path) = json {
                std::fs::write(&path, serde_json::to_vec_pretty(&outcomes)?)?;
            }
            Ok(())
        }
    }
}

fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    match parsed.host_str() {
        Some("localhost") => true,
        Some(h) => h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

fn health(url: &str, insecure: bool) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let allow_invalid = insecure || is_loopback_url(url);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(allow_invalid)
            .build()?;
        let status = client.get(url).send().await?.status();
        anyhow::ensure!(status.is_success(), "{url} answered {status}");
        Ok(())
    })
}

fn main() -> ExitCode {
    etio_server::init_crypto();
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve { config, data_dir, model } => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("etio-io")
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|rt| rt.block_on(serve(config, data_dir, model))),
        Command::Config { action: ConfigAction::Default } => {
            std::io::Write::write_all(&mut std::io::stdout(), ServerConfig::default_toml().as_bytes())
                .map_err(Into::into)
        }
        Command::Config { action: ConfigAction::Check { config } } => {
            ServerConfig::load(Some(&config), std::env::vars())
                .map(|_| {
                    let _ = std::io::Write::write_all(&mut std::io::stdout(), b"configuration is valid\n");
                })
                .map_err(Into::into)
        }
        Command::Analyze { input, method, model, format } => analyze(&input, &method, model, &format),
        Command::Snapshot { action: SnapshotAction::Inspect { file } } => snapshot_inspect(&file),
        Command::Feedback { action: FeedbackAction::Export { data_dir, format } } => {
            feedback_export(&data_dir, &format)
        }
        Command::Health { url, insecure } => health(&url, insecure),
        Command::Sim { action } => sim(action),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("error: {e:#}\n").as_bytes());
            ExitCode::FAILURE
        }
    }
}
