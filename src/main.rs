#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod director;
mod dsp;
mod export;
mod gui;
mod manifest;

use crate::config::{
    CONFIG_FILENAME, TacnetConfig, resolve_app_base_dir, resolve_assets_dir, resolve_bed_path,
    to_portable_path,
};
use crate::director::DirectorConfig;
use crate::export::{ExportOptions, run_export};
use crate::gui::{GuiLaunchArgs, run_gui};
use crate::manifest::{BattlePhase, Manifest};
use anyhow::{Result, bail};
use clap::Parser;
use rand::Rng;
use std::path::PathBuf;

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    let has_cli_args = std::env::args_os().len() > 1;
    if has_cli_args {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_cli() {}

#[derive(Parser, Debug)]
#[command(
    name = "tacnet-director",
    version,
    about = "Standalone pure-Rust tactical radio net simulator, desktop DSP mixer, and offline exporter"
)]
struct Cli {
    /// Path to the assets directory containing manifest.json, clips/, sfx/, and beds/
    #[arg(long, default_value = "assets")]
    assets: PathBuf,

    /// Optional deterministic RNG seed (defaults to OS entropy so every run is unique)
    #[arg(long)]
    seed: Option<u64>,

    /// Duration in minutes for one full Phase 1 -> 5 theater arc before frequency hop
    #[arg(long)]
    arc_minutes: Option<f64>,

    /// Starting battle phase (1..5)
    #[arg(long)]
    start_phase: Option<u8>,

    /// Optional seamless looping ambience bed file (.opus, .ogg, .flac, .wav, .mp3)
    #[arg(long)]
    bed: Option<PathBuf>,

    /// Disable ambience bed on startup (can still be toggled live in GUI)
    #[arg(long, default_value_t = false)]
    no_bed: bool,

    /// Radio net volume multiplier (0.0 .. 1.5)
    #[arg(long)]
    radio_vol: Option<f32>,

    /// Background ambience bed volume multiplier (0.0 .. 1.0)
    #[arg(long)]
    bed_vol: Option<f32>,

    /// Continuous RF receiver noise floor level in dBFS (-60.0 .. -25.0)
    #[arg(long)]
    rf_noise_db: Option<f32>,

    /// Skip EAS BROADCAST klaxon turns
    #[arg(long, default_value_t = false)]
    no_eas: bool,

    /// Preferred audio output device name or endpoint ID (overrides saved config)
    #[arg(long)]
    device: Option<String>,

    /// Headless offline export mode: render N minutes faster-than-realtime
    #[arg(long)]
    export_minutes: Option<f64>,

    /// Output audio path for offline export (.flac, .wav, or .opus)
    #[arg(long)]
    out: Option<PathBuf>,

    /// Also transcode exported audio to .opus via ffmpeg alongside the primary output
    #[arg(long, default_value_t = false)]
    also_opus: bool,
}

fn main() -> Result<()> {
    attach_parent_console_if_cli();
    let cli = Cli::parse();

    let base_dir = resolve_app_base_dir();
    let assets_dir = resolve_assets_dir(&cli.assets);
    let config_path = base_dir.join(CONFIG_FILENAME);
    let mut cfg = TacnetConfig::load_from(&config_path);

    // Apply CLI overrides on top of saved config
    if let Some(arc) = cli.arc_minutes {
        cfg.arc_minutes = arc;
    }
    if let Some(sp) = cli.start_phase {
        if BattlePhase::from_number(sp).is_none() {
            bail!("--start-phase must be between 1 and 5");
        }
        cfg.start_phase = sp;
    }
    if let Some(rv) = cli.radio_vol {
        cfg.radio_vol = rv;
    }
    if let Some(bv) = cli.bed_vol {
        cfg.bed_vol = bv;
    }
    if let Some(rf) = cli.rf_noise_db {
        cfg.rf_noise_db = rf;
    }
    if cli.no_eas {
        cfg.eas_enabled = false;
    }
    if cli.no_bed {
        cfg.bed_enabled = false;
    }
    if let Some(bed_cli) = &cli.bed {
        cfg.selected_bed = Some(to_portable_path(&base_dir, bed_cli));
        if !cli.no_bed {
            cfg.bed_enabled = true;
        }
    }
    if let Some(dev_cli) = &cli.device {
        cfg.output_device_id = None;
        cfg.output_device_name = Some(dev_cli.clone());
    }
    cfg = cfg.sanitized();

    let seed = cli.seed.unwrap_or_else(|| {
        let mut rng = rand::rng();
        rng.random::<u64>()
    });

    // Headless Offline Export Mode
    if let Some(minutes) = cli.export_minutes {
        let manifest = Manifest::load(&assets_dir)?;
        let start_phase =
            BattlePhase::from_number(cfg.start_phase).unwrap_or(BattlePhase::Screening);
        let out_path = cli
            .out
            .unwrap_or_else(|| PathBuf::from(format!("tacnet_{}m_seed{}.flac", minutes, seed)));
        let bed_path = if cfg.bed_enabled {
            cli.bed.clone().or_else(|| {
                cfg.selected_bed
                    .as_deref()
                    .map(|s| resolve_bed_path(&base_dir, s))
                    .filter(|p| p.exists())
            })
        } else {
            None
        };

        println!(
            "Rendering {:.2} min offline tactical radio session (seed={}, phase={}, eas={}, bed={})...",
            minutes,
            seed,
            cfg.start_phase,
            cfg.eas_enabled,
            bed_path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "none".to_string())
        );

        let t0 = std::time::Instant::now();
        let report = run_export(
            manifest,
            &ExportOptions {
                minutes,
                out_path,
                also_opus: cli.also_opus,
                director_cfg: DirectorConfig {
                    seed,
                    arc_minutes: cfg.arc_minutes,
                    start_phase,
                    no_eas: !cfg.eas_enabled,
                },
                bed_path,
                radio_vol: cfg.radio_vol,
                bed_vol: cfg.bed_vol,
                rf_noise_db: cfg.rf_noise_db,
                rf_noise_muted: cfg.rf_noise_muted,
                progress_permille: None,
                cancel_flag: None,
            },
        )?;
        let wall_s = t0.elapsed().as_secs_f64();
        println!(
            "Export complete in {:.2}s ({:.1}x realtime):",
            wall_s,
            report.duration_s / wall_s.max(0.001)
        );
        println!("  Audio      : {}", report.out_path.display());
        if let Some(op) = &report.opus_path {
            println!("  Opus       : {}", op.display());
        }
        println!("  Transcript : {}", report.transcript_path.display());
        println!(
            "  Metrics    : {:.2}s | {} transmissions | RMS {:.2} dBFS | Peak {:.2} dBFS",
            report.duration_s, report.transmissions, report.rms_dbfs, report.peak_dbfs
        );
        return Ok(());
    }

    // Native Windows Desktop GUI Mode (default when double-clicked or launched without --export-minutes)
    let manifest_res = Manifest::load(&assets_dir).map_err(|e| format!("{:#}", e));
    run_gui(GuiLaunchArgs {
        base_dir,
        assets_dir,
        config_path,
        config: cfg,
        seed,
        manifest: manifest_res,
    })
}
