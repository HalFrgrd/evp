use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::Value;

use crate::util::{
    cmd::{cargo_build_release_bins, prepend_bin_dir_to_path, run_command},
    gif::{GifAnalysis, analyze_gif, format_analysis_summary},
    paths::{evp_bin_path, linux_helper_bin_path, project_root},
};

#[derive(Args, Debug)]
pub struct StressArgs {
    #[command(subcommand)]
    pub subcommand: Option<StressSubcommand>,

    #[command(flatten)]
    pub run_args: StressRunArgs,
}

#[derive(Subcommand, Debug)]
pub enum StressSubcommand {
    /// Generate stress-test Markdown & JSON analysis outputs from existing evp and VHS runs
    Report(StressReportArgs),
}

#[derive(Args, Debug)]
pub struct StressRunArgs {
    /// Path to tape script
    #[arg(long, default_value = "xtask/tapes/stress_test.tape")]
    pub tape: PathBuf,

    /// Output directory for generated artifacts and comparison report
    #[arg(long, default_value = "stress_test-out")]
    pub output_dir: PathBuf,

    /// Also run VHS via Docker and produce a head-to-head comparison
    #[arg(long)]
    pub compare_vhs: bool,

    /// Docker image for VHS comparison
    #[arg(long, default_value = "ghcr.io/charmbracelet/vhs:v0.12.0")]
    pub vhs_image: String,

    /// Optional CPU core to pin execution to on Linux (e.g. 0)
    #[arg(long)]
    pub cpu_pin: Option<String>,

    /// Skip building release binaries before running
    #[arg(long)]
    pub no_build: bool,

    /// Optional Cargo target triple
    #[arg(long)]
    pub target: Option<String>,
}

#[derive(Args, Debug)]
pub struct StressReportArgs {
    /// Path to rendered evp GIF
    #[arg(long)]
    pub evp_gif: PathBuf,

    /// Path to evp .stats JSON file
    #[arg(long)]
    pub evp_stats: PathBuf,

    /// Path to rendered VHS GIF
    #[arg(long)]
    pub vhs_gif: PathBuf,

    /// VHS wall-clock runtime in milliseconds
    #[arg(long)]
    pub vhs_wall_ms: u64,

    /// VHS image label for vhs.report.txt
    #[arg(long, default_value = "ghcr.io/charmbracelet/vhs:v0.12.0")]
    pub vhs_image: String,

    /// Output directory where comparison.md, vhs.report.txt, and *.analysis.json are written
    #[arg(long)]
    pub out_dir: PathBuf,

    /// Expected framerate for GIF frame analysis
    #[arg(long, default_value_t = 50)]
    pub fps: u32,
}

pub fn run(args: StressArgs) -> Result<()> {
    match args.subcommand {
        Some(StressSubcommand::Report(rep)) => run_report(rep),
        None => run_stress(args.run_args),
    }
}

fn run_report(args: StressReportArgs) -> Result<()> {
    fs::create_dir_all(&args.out_dir)
        .with_context(|| format!("creating {}", args.out_dir.display()))?;

    let evp_size = fs::metadata(&args.evp_gif)
        .with_context(|| format!("stat {}", args.evp_gif.display()))?
        .len();
    let vhs_size = fs::metadata(&args.vhs_gif)
        .with_context(|| format!("stat {}", args.vhs_gif.display()))?
        .len();
    if evp_size == 0 || vhs_size == 0 {
        bail!("stress test produced an empty GIF (evp={evp_size}B, vhs={vhs_size}B)");
    }

    let evp_raw = fs::read_to_string(&args.evp_stats)
        .with_context(|| format!("reading {}", args.evp_stats.display()))?;
    let evp_stats_json: Value = serde_json::from_str(&evp_raw).unwrap_or(Value::Null);

    let evp_analysis = analyze_gif(&args.evp_gif, args.fps, "evp")?;
    let vhs_analysis = analyze_gif(&args.vhs_gif, args.fps, "vhs")?;

    fs::write(
        args.out_dir.join("evp.gif.analysis.json"),
        serde_json::to_string_pretty(&evp_analysis)? + "\n",
    )?;
    fs::write(
        args.out_dir.join("vhs.gif.analysis.json"),
        serde_json::to_string_pretty(&vhs_analysis)? + "\n",
    )?;

    let vhs_report_txt = format!(
        "=== vhs stress_test benchmark ===\n\
         renderer            = vhs\n\
         image               = {}\n\
         output_gif          = {}\n\
         output_gif_bytes    = {}\n\
         wall_ms             = {}\n\
         cpu_affinity        = (unknown)\n",
        args.vhs_image,
        args.vhs_gif.display(),
        vhs_size,
        args.vhs_wall_ms,
    );
    fs::write(args.out_dir.join("vhs.report.txt"), &vhs_report_txt)?;

    generate_report(
        &args.out_dir.join("comparison.md"),
        &evp_analysis,
        evp_size,
        &evp_stats_json,
        Some(&vhs_analysis),
        Some(vhs_size),
        Some(args.vhs_wall_ms),
    )
}

fn run_stress(args: StressRunArgs) -> Result<()> {
    let root = project_root();
    let target = args.target.as_deref();
    let out_dir = if args.output_dir.is_absolute() {
        args.output_dir
    } else {
        root.join(args.output_dir)
    };
    fs::create_dir_all(&out_dir).with_context(|| format!("creating {}", out_dir.display()))?;

    if !args.no_build {
        println!("==> Building release binaries for evp and evp_helper_tool...");
        cargo_build_release_bins(&root, target)?;
    }

    let evp_bin = evp_bin_path(target);
    if !evp_bin.exists() {
        bail!("evp binary not found at {}", evp_bin.display());
    }

    let tape_path = if args.tape.is_absolute() {
        args.tape
    } else {
        root.join(args.tape)
    };
    if !tape_path.exists() {
        bail!("tape file not found at {}", tape_path.display());
    }

    let evp_gif = out_dir.join("evp.gif");
    let evp_stats = out_dir.join("evp.stats");

    println!("==> Running evp stress test: {}", tape_path.display());
    let mut evp_cmd = if cfg!(target_os = "linux")
        && let Some(ref pin) = args.cpu_pin
        && !pin.is_empty()
    {
        let mut c = Command::new("taskset");
        c.arg("-c").arg(pin).arg(&evp_bin);
        c
    } else {
        Command::new(&evp_bin)
    };

    prepend_bin_dir_to_path(&mut evp_cmd, &evp_bin);
    evp_cmd
        .current_dir(&root)
        .arg(&tape_path)
        .arg("--output")
        .arg(&evp_gif)
        .arg("--output")
        .arg(&evp_stats);

    run_command(&mut evp_cmd, "running evp stress test")?;

    let evp_stats_json: Value = if evp_stats.exists() {
        let raw = fs::read_to_string(&evp_stats)?;
        serde_json::from_str(&raw).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let evp_analysis = analyze_gif(&evp_gif, 50, "evp")?;
    fs::write(
        out_dir.join("evp.gif.analysis.json"),
        serde_json::to_string_pretty(&evp_analysis)? + "\n",
    )?;
    let evp_size = fs::metadata(&evp_gif).map(|m| m.len()).unwrap_or(0);

    let (vhs_gif, vhs_analysis, vhs_wall_ms, vhs_size) = if args.compare_vhs {
        println!("==> Running VHS comparison in Docker container...");
        let (gif, analysis, wall, size) = run_vhs_comparison(
            &root,
            &out_dir,
            &tape_path,
            &args.vhs_image,
            args.cpu_pin.as_deref(),
        )?;
        fs::write(
            out_dir.join("vhs.gif.analysis.json"),
            serde_json::to_string_pretty(&analysis)? + "\n",
        )?;
        (Some(gif), Some(analysis), Some(wall), Some(size))
    } else {
        (None, None, None, None)
    };

    let report_path = out_dir.join("comparison.md");
    generate_report(
        &report_path,
        &evp_analysis,
        evp_size,
        &evp_stats_json,
        vhs_analysis.as_ref(),
        vhs_size,
        vhs_wall_ms,
    )?;

    println!("\n==> Stress test finished successfully!");
    println!("    Report: {}", report_path.display());
    println!(
        "    EVP GIF: {} ({} frames, {} ms, {} bytes)",
        evp_gif.display(),
        evp_analysis.frame_count,
        evp_analysis.total_duration_ms,
        evp_size
    );
    if let Some(ref vhs_path) = vhs_gif {
        println!(
            "    VHS GIF: {} ({} frames, {} bytes)",
            vhs_path.display(),
            vhs_analysis.as_ref().map(|a| a.frame_count).unwrap_or(0),
            vhs_size.unwrap_or(0)
        );
    }

    Ok(())
}

fn run_vhs_comparison(
    root: &Path,
    out_dir: &Path,
    tape_path: &Path,
    vhs_image: &str,
    cpu_pin: Option<&str>,
) -> Result<(PathBuf, GifAnalysis, u64, u64)> {
    let vhs_gif = out_dir.join("vhs.gif");
    let mut cmd = Command::new("docker");
    cmd.arg("run").arg("--rm");

    if cfg!(target_os = "linux")
        && let Some(pin) = cpu_pin
        && !pin.is_empty()
    {
        cmd.arg("--cpus=1").arg(format!("--cpuset-cpus={pin}"));
    }

    if let Some(linux_helper) = linux_helper_bin_path() {
        cmd.arg("-v").arg(format!(
            "{}:/usr/local/bin/evp_helper_tool:ro",
            linux_helper.display()
        ));
    } else if fs::read_to_string(tape_path)
        .map(|s| s.contains("evp_helper_tool"))
        .unwrap_or(false)
    {
        bail!(
            "tape invokes `evp_helper_tool`, which requires a Linux build inside the VHS container \
             (`target/x86_64-unknown-linux-musl/release/evp_helper_tool`). Use `docker buildx bake stress-test` or cross-compile `evp_helper_tool` first."
        );
    }

    let rel_tape = tape_path.strip_prefix(root).unwrap_or(tape_path);
    cmd.arg("-v")
        .arg(format!("{}:/work:ro", root.display()))
        .arg("-v")
        .arg(format!("{}:/out", out_dir.display()))
        .arg("-w")
        .arg("/work")
        .arg(vhs_image)
        .arg(format!("/work/{}", rel_tape.display()))
        .arg("-o")
        .arg("/out/vhs.gif");

    let start = Instant::now();
    run_command(&mut cmd, "running VHS in Docker")?;
    let wall_ms = start.elapsed().as_millis() as u64;

    let vhs_size = fs::metadata(&vhs_gif).map(|m| m.len()).unwrap_or(0);
    let analysis = analyze_gif(&vhs_gif, 50, "vhs")?;

    Ok((vhs_gif, analysis, wall_ms, vhs_size))
}

fn generate_report(
    report_path: &Path,
    evp: &GifAnalysis,
    evp_size: u64,
    evp_stats: &Value,
    vhs: Option<&GifAnalysis>,
    vhs_size: Option<u64>,
    vhs_wall_ms: Option<u64>,
) -> Result<()> {
    let evp_wall_ms = evp_stats
        .get("wall_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(evp.total_duration_ms);
    let evp_dropped = evp_stats
        .get("raw_frame_consumer_dropped_frames")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let evp_queue = evp_stats
        .get("max_raw_frame_consumer_queue_len")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let evp_cpu = evp_stats
        .get("cpu_affinity")
        .and_then(|v| v.as_str())
        .unwrap_or("(unknown)");

    let mut report = String::new();
    report.push_str("# ⚡ evp Stress Test Benchmark Report\n\n");
    report.push_str("## Summary\n\n");
    report.push_str("| Metric | evp | VHS |\n");
    report.push_str("| --- | --- | --- |\n");

    let vhs_wall_str = vhs_wall_ms
        .map(|w| format!("{w} ms"))
        .unwrap_or_else(|| "N/A".to_string());
    let vhs_size_str = vhs_size
        .map(|s| format!("{} ({s} B)", format_bytes(s)))
        .unwrap_or_else(|| "N/A".to_string());
    let vhs_frames_str = vhs
        .map(|v| v.frame_count.to_string())
        .unwrap_or_else(|| "N/A".to_string());
    let vhs_skipped_str = vhs
        .map(|v| v.skipped_frames_est.to_string())
        .unwrap_or_else(|| "N/A".to_string());

    report.push_str(&format!(
        "| **Wall Clock** | **{evp_wall_ms} ms** | {vhs_wall_str} |\n"
    ));
    report.push_str(&format!(
        "| **GIF Size** | **{}** ({evp_size} B) | {vhs_size_str} |\n",
        format_bytes(evp_size),
    ));
    report.push_str(&format!(
        "| **GIF Frames** | {} | {vhs_frames_str} |\n",
        evp.frame_count,
    ));
    report.push_str(&format!(
        "| **Coalesced/Skipped Frames** | {} | {vhs_skipped_str} |\n",
        evp.skipped_frames_est,
    ));
    report.push_str(&format!("| **CPU Affinity** | {evp_cpu} | (unknown) |\n"));

    if let Some(vhs_w) = vhs_wall_ms
        && evp_wall_ms > 0
    {
        let speedup = vhs_w as f64 / evp_wall_ms as f64;
        report.push_str(&format!(
            "\nVHS wall-clock / evp wall-clock = **{speedup:.2}x** speedup.\n"
        ));
    }

    report.push_str("\n## Pipeline Health\n\n");
    report.push_str(&format!(
        "- Dropped raw-frame consumer frames: **{evp_dropped}**\n"
    ));
    report.push_str(&format!(
        "- Max runner→raw-frame-consumer queue: **{evp_queue} / 4096**\n"
    ));

    report.push_str("\n## EVP Frame Analysis\n\n```\n");
    report.push_str(&format_analysis_summary(evp));
    report.push_str("\n```\n");

    if let Some(v) = vhs {
        report.push_str("\n## VHS Frame Analysis\n\n```\n");
        report.push_str(&format_analysis_summary(v));
        report.push_str("\n```\n");
    }

    fs::write(report_path, &report)?;

    if let Ok(step_summary) = std::env::var("GITHUB_STEP_SUMMARY") {
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(step_summary)
            .and_then(|mut f| std::io::Write::write_all(&mut f, report.as_bytes()));
    }

    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}
