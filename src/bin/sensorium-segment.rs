//! `sensorium-segment` — CLI front-end for the粗处理 layer.
//!
//! First consumer of `src/process/`. Reads the same `config.toml` as
//! `sensoriumd`, opens the `process.sqlite`, and exposes segmenter +
//! edit operations as subcommands.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, TimeZone, Utc};
use clap::{Parser, Subcommand};
use sensorium::Spool;
use sensorium::config::Config;
use sensorium::core::fs_reader::FsReader;
use sensorium::process::{
    Edit, RulesV1, Segmenter, SegmentFilter, SegmentStatus, Store, apply_edit,
};

#[derive(Parser, Debug)]
#[command(version, about = "粗处理 / segment CLI")]
struct Cli {
    /// Path to the same config.toml that `sensoriumd` uses.
    #[arg(long, short = 'c', default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Re-run the segmenter against the fs-sink. Replaces all auto+active
    /// segments; user-edited and suspended segments are untouched.
    Run,

    /// List segments in [from..to]. Times accept RFC3339 or Unix millis.
    List {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value_t = false)]
        include_suspended: bool,
    },

    /// Show a single segment's metadata.
    Show { id: String },

    /// Split a segment at `at` (RFC3339 or Unix millis).
    Split { id: String, at: String },

    /// Merge two or more segments by id.
    Merge { ids: Vec<String> },

    /// Move the boundary between two adjacent segments to `at`.
    Move {
        left: String,
        right: String,
        at: String,
    },

    /// Replace a segment's hint label.
    Relabel { id: String, hint: String },

    /// Suspend a segment with no replacement.
    Suspend { id: String },

    /// Report subcommands.
    #[command(subcommand)]
    Report(ReportCmd),
}

#[derive(Subcommand, Debug)]
enum ReportCmd {
    /// List reports.
    List {
        #[arg(long, default_value_t = false)]
        include_stale: bool,
    },
    /// Show a report by id.
    Show { id: String },
    /// List stale reports only.
    Stale,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)
        .with_context(|| format!("load config {}", cli.config.display()))?;

    let store = Store::open(&cfg.process.db_path)
        .await
        .context("open process store")?;

    let fs_root = cfg
        .sinks
        .fs
        .as_ref()
        .map(|t| t.inner.path.clone())
        .ok_or_else(|| anyhow!("no fs sink configured; segmenter reads from fs-sink"))?;

    match cli.cmd {
        Cmd::Run => {
            let reader = FsReader::new(fs_root);
            let rules = RulesV1 {
                idle_gap_ms: cfg.process.idle_gap_ms,
            };
            let spool = Spool::open(&cfg.spool.db_path)
                .await
                .context("open spool for afk intervals")?;
            let seg = Segmenter::new(store, reader, rules)
                .with_afk(spool, cfg.process.afk_hard_cut_ms);
            let report = seg.run().await?;
            println!(
                "segmenter ran: {} envelopes → {} segments",
                report.envelopes_read, report.segments_emitted
            );
        }
        Cmd::List {
            from,
            to,
            include_suspended,
        } => {
            let from_ts = from.as_deref().map(parse_ts).transpose()?;
            let to_ts = to.as_deref().map(parse_ts).transpose()?;
            let segs = store
                .list_segments(SegmentFilter {
                    from_ts,
                    to_ts,
                    include_suspended,
                })
                .await?;
            print_segments(&segs);
        }
        Cmd::Show { id } => {
            let s = store
                .get_segment(&id)
                .await?
                .ok_or_else(|| anyhow!("segment {id} not found"))?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        Cmd::Split { id, at } => {
            let at_ts = parse_ts(&at)?;
            let r = apply_edit(&store, Edit::Split { id, at_ts }).await?;
            print_edit(&r);
        }
        Cmd::Merge { ids } => {
            let r = apply_edit(&store, Edit::Merge { ids }).await?;
            print_edit(&r);
        }
        Cmd::Move { left, right, at } => {
            let new_boundary_ts = parse_ts(&at)?;
            let r = apply_edit(
                &store,
                Edit::MoveBoundary {
                    left,
                    right,
                    new_boundary_ts,
                },
            )
            .await?;
            print_edit(&r);
        }
        Cmd::Relabel { id, hint } => {
            let hint = if hint.is_empty() { None } else { Some(hint) };
            let r = apply_edit(&store, Edit::Relabel { id, hint }).await?;
            print_edit(&r);
        }
        Cmd::Suspend { id } => {
            let r = apply_edit(&store, Edit::Suspend { id }).await?;
            print_edit(&r);
        }
        Cmd::Report(r) => report_cmd(&store, r).await?,
    }
    Ok(())
}

async fn report_cmd(store: &Store, cmd: ReportCmd) -> Result<()> {
    match cmd {
        ReportCmd::List { include_stale } => {
            let rs = store.list_reports(include_stale).await?;
            print_reports(&rs);
        }
        ReportCmd::Show { id } => {
            let r = store
                .get_report(&id)
                .await?
                .ok_or_else(|| anyhow!("report {id} not found"))?;
            println!("{}", serde_json::to_string_pretty(&r)?);
        }
        ReportCmd::Stale => {
            let rs = store.list_reports(true).await?;
            let stale: Vec<_> = rs.into_iter().filter(|r| r.stale).collect();
            print_reports(&stale);
        }
    }
    Ok(())
}

fn print_segments(segs: &[sensorium::process::SegmentRow]) {
    if segs.is_empty() {
        println!("(no segments)");
        return;
    }
    for s in segs {
        let end = s
            .end_ts
            .map(format_ts)
            .unwrap_or_else(|| "(open)".to_string());
        let status_marker = match s.status {
            SegmentStatus::Active => "",
            SegmentStatus::Suspended => " [suspended]",
        };
        println!(
            "{} {:?} {} → {}  hint={:?}{}",
            s.id,
            s.origin,
            format_ts(s.start_ts),
            end,
            s.hint,
            status_marker
        );
    }
}

fn print_reports(rs: &[sensorium::process::ReportRow]) {
    if rs.is_empty() {
        println!("(no reports)");
        return;
    }
    for r in rs {
        println!(
            "{} {} → {}  stale={}  segments={}",
            r.id,
            format_ts(r.range_start),
            format_ts(r.range_end),
            r.stale,
            r.segment_ids.len()
        );
    }
}

fn print_edit(r: &sensorium::process::edit::EditResult) {
    println!(
        "suspended: {}\ninserted:  {}",
        r.suspended.join(", "),
        r.inserted.join(", ")
    );
}

fn parse_ts(s: &str) -> Result<i64> {
    if let Ok(n) = s.parse::<i64>() {
        // 10-digit looks like Unix seconds; 13-digit Unix millis.
        if s.len() <= 10 {
            return Ok(n * 1000);
        }
        return Ok(n);
    }
    let dt: DateTime<Utc> = s
        .parse::<DateTime<Utc>>()
        .map_err(|e| anyhow!("parse {s}: {e}"))?;
    Ok(dt.timestamp_millis())
}

fn format_ts(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.to_rfc3339(),
        None => format!("ms={ms}"),
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

