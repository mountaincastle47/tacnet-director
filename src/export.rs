use crate::audio::assemble_transmission_buffer;
use crate::director::{Director, DirectorConfig, ScheduledEvent};
use crate::dsp::{
    BedStreamer, INTERNAL_SR, MixEngine, SfxBank, decode_flac_mono, lin_to_db,
    render_freq_hop_sweep,
};
use crate::manifest::Manifest;
use anyhow::{Context, Result, bail};
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub struct ExportOptions {
    pub minutes: f64,
    pub out_path: PathBuf,
    pub also_opus: bool,
    pub director_cfg: DirectorConfig,
    pub bed_path: Option<PathBuf>,
    pub radio_vol: f32,
    pub bed_vol: f32,
    pub rf_noise_db: f32,
    pub rf_noise_muted: bool,
    /// Optional progress sink (0..=1000 permille) for GUI background export.
    pub progress_permille: Option<Arc<AtomicU32>>,
    /// Optional cancel flag for GUI background export.
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct ExportTranscriptEntry {
    pub start_s: f64,
    pub speaker: String,
    pub exchange_id: String,
    pub turn_index: usize,
    pub text: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ExportReport {
    pub out_path: PathBuf,
    pub opus_path: Option<PathBuf>,
    pub transcript_path: PathBuf,
    pub total_frames: usize,
    pub duration_s: f64,
    pub peak_dbfs: f32,
    pub rms_dbfs: f32,
    pub transmissions: usize,
    pub transcript_entries: Vec<ExportTranscriptEntry>,
}

/// Render an N-minute unique radio net session faster-than-realtime using the exact
/// same Director + DSP + Bed + MasterLimiter pipeline as live mode.
pub fn run_export(manifest: Manifest, opts: &ExportOptions) -> Result<ExportReport> {
    if !opts.minutes.is_finite() || opts.minutes <= 0.0 {
        bail!("--export-minutes must be a positive finite number");
    }

    let total_frames = ((opts.minutes * 60.0) * (INTERNAL_SR as f64)).round() as usize;
    let bed = match &opts.bed_path {
        Some(p) => Some(BedStreamer::open(p)?),
        None => None,
    };
    let bed_enabled = bed.is_some();
    let sfx = SfxBank::load(&manifest)?;
    let mut director = Director::new(manifest, opts.director_cfg.clone());
    let mut mix = MixEngine::new(
        opts.director_cfg.seed,
        opts.rf_noise_db,
        opts.rf_noise_muted,
        bed,
        opts.radio_vol,
        opts.bed_vol,
        bed_enabled,
    );
    let mut sfx_rng = ChaCha8Rng::seed_from_u64(opts.director_cfg.seed ^ 0xA1B2_C3D4);

    let mut interleaved_i32: Vec<i32> = Vec::with_capacity(total_frames * 2);
    let mut peak_lin = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    let mut transcript_entries = Vec::new();
    let mut transmissions = 0usize;

    let report_stride = (total_frames / 100).max(4096);

    for frame_idx in 0..total_frames {
        if frame_idx % report_stride == 0 {
            if let Some(cancel) = &opts.cancel_flag {
                if cancel.load(Ordering::Relaxed) {
                    bail!("Export cancelled by user");
                }
            }
            if let Some(prog) = &opts.progress_permille {
                // Reserve 0..850 for DSP rendering, 850..1000 for FLAC/Opus encoding
                let pm = ((frame_idx as f64 / total_frames.max(1) as f64) * 850.0) as u32;
                prog.store(pm.min(850), Ordering::Relaxed);
            }
        }

        if mix.is_clip_finished() {
            let start_s = (frame_idx as f64) / (INTERNAL_SR as f64);
            match director.next_event() {
                ScheduledEvent::Transmit {
                    exchange_id,
                    turn_index,
                    clip_path,
                    speaker_callsign,
                    transcript,
                    is_eas,
                    rf_profile,
                    pre_gap_ms,
                    post_gap_ms,
                    ..
                } => {
                    let full_path = director.manifest().clip_full_path(&clip_path);
                    let raw = decode_flac_mono(&full_path)?;
                    let buf = assemble_transmission_buffer(
                        &raw,
                        rf_profile,
                        is_eas,
                        pre_gap_ms,
                        post_gap_ms,
                        &sfx,
                        &mut sfx_rng,
                    );
                    mix.load_radio_buffer(buf, rf_profile.pan);
                    transmissions += 1;
                    transcript_entries.push(ExportTranscriptEntry {
                        start_s: start_s + (pre_gap_ms as f64) / 1000.0,
                        speaker: speaker_callsign,
                        exchange_id,
                        turn_index,
                        text: transcript,
                    });
                }
                ScheduledEvent::FreqHopSweep {
                    new_sector,
                    sweep_ms,
                } => {
                    let sweep =
                        render_freq_hop_sweep(sweep_ms, &sfx, &mut sfx_rng, &mut mix.rf_noise);
                    mix.load_radio_buffer(sweep, 0.0);
                    transcript_entries.push(ExportTranscriptEntry {
                        start_s,
                        speaker: "SINCGARS".to_string(),
                        exchange_id: "freq_hop".to_string(),
                        turn_index: 0,
                        text: format!("--- FREQUENCY HOP -> SECTOR {:02} ---", new_sector),
                    });
                }
            }
        }

        let (mut l, mut r) = mix.next_frame_48k();
        let remain = total_frames - frame_idx;
        if remain < 1440 {
            let g = (remain as f32) / 1440.0;
            l *= g;
            r *= g;
        }

        if !l.is_finite() || !r.is_finite() {
            bail!("Non-finite sample encountered during export at frame {}", frame_idx);
        }
        peak_lin = peak_lin.max(l.abs()).max(r.abs());
        sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);

        let il = (l.clamp(-1.0, 1.0) * 32767.0).round() as i32;
        let ir = (r.clamp(-1.0, 1.0) * 32767.0).round() as i32;
        interleaved_i32.push(il.clamp(-32768, 32767));
        interleaved_i32.push(ir.clamp(-32768, 32767));
    }

    if let Some(prog) = &opts.progress_permille {
        prog.store(880, Ordering::Relaxed);
    }

    if let Some(parent) = opts.out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let ext = opts
        .out_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("flac")
        .to_ascii_lowercase();

    let mut opus_path = None;
    match ext.as_str() {
        "wav" => {
            write_wav_i16(&opts.out_path, &interleaved_i32)?;
            if opts.also_opus {
                let op = opts.out_path.with_extension("opus");
                transcode_to_opus(&opts.out_path, &op)?;
                opus_path = Some(op);
            }
        }
        "opus" => {
            let tmp_flac = opts.out_path.with_extension("tmp.flac");
            write_flac_i16(&tmp_flac, &interleaved_i32)?;
            let trans_res = transcode_to_opus(&tmp_flac, &opts.out_path);
            let _ = std::fs::remove_file(&tmp_flac);
            trans_res?;
            opus_path = Some(opts.out_path.clone());
        }
        _ => {
            write_flac_i16(&opts.out_path, &interleaved_i32)?;
            if opts.also_opus {
                let op = opts.out_path.with_extension("opus");
                transcode_to_opus(&opts.out_path, &op)?;
                opus_path = Some(op);
            }
        }
    }

    let transcript_path = opts.out_path.with_extension("transcript.txt");
    let mut tf = File::create(&transcript_path)?;
    writeln!(
        tf,
        "# tacnet-director export | seed={} | duration={:.1}s | transmissions={}",
        opts.director_cfg.seed,
        total_frames as f64 / INTERNAL_SR as f64,
        transmissions
    )?;
    for entry in &transcript_entries {
        let mins = (entry.start_s / 60.0).floor() as u32;
        let secs = entry.start_s - (mins as f64) * 60.0;
        writeln!(
            tf,
            "[{:02}:{:04.1}] <{}> ({} T{:02}) {}",
            mins, secs, entry.speaker, entry.exchange_id, entry.turn_index, entry.text
        )?;
    }

    if let Some(prog) = &opts.progress_permille {
        prog.store(1000, Ordering::Relaxed);
    }

    let rms_lin = (sum_sq / ((total_frames * 2).max(1) as f64)).sqrt() as f32;
    Ok(ExportReport {
        out_path: opts.out_path.clone(),
        opus_path,
        transcript_path,
        total_frames,
        duration_s: (total_frames as f64) / (INTERNAL_SR as f64),
        peak_dbfs: lin_to_db(peak_lin),
        rms_dbfs: lin_to_db(rms_lin),
        transmissions,
        transcript_entries,
    })
}

fn write_flac_i16(path: &Path, samples_interleaved: &[i32]) -> Result<()> {
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| anyhow::anyhow!("FLAC encoder config error: {:?}", e))?;
    let source =
        flacenc::source::MemSource::from_samples(samples_interleaved, 2, 16, INTERNAL_SR as usize);
    let flac_stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| anyhow::anyhow!("FLAC encode failed: {:?}", e))?;
    let mut sink = ByteSink::new();
    flac_stream
        .write(&mut sink)
        .map_err(|e| anyhow::anyhow!("FLAC bitstream write failed: {:?}", e))?;
    std::fs::write(path, sink.as_slice())
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn write_wav_i16(path: &Path, samples_interleaved: &[i32]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: INTERNAL_SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("Failed to create WAV {}", path.display()))?;
    for &s in samples_interleaved {
        writer.write_sample(s as i16)?;
    }
    writer.finalize()?;
    Ok(())
}

fn transcode_to_opus(src: &Path, dst: &Path) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-v",
        "warning",
        "-i",
        src.to_str().unwrap_or_default(),
        "-c:a",
        "libopus",
        "-b:a",
        "128k",
        "-vbr",
        "on",
        dst.to_str().unwrap_or_default(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let status = cmd
        .status()
        .context("Failed to invoke ffmpeg for .opus conversion (ensure ffmpeg is in PATH)")?;
    if !status.success() {
        bail!("ffmpeg opus encoding failed with status {}", status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{BattlePhase, Exchange, ExchangeCategory, Turn};
    use std::collections::BTreeSet;
    use std::f32::consts::PI;

    fn write_mono_tone_flac(path: &Path, freq_hz: f32, frames: usize) {
        let pcm: Vec<i32> = (0..frames)
            .map(|i| {
                let s = (2.0 * PI * freq_hz * (i as f32) / (INTERNAL_SR as f32)).sin() * 0.4;
                (s * 32767.0).round() as i32
            })
            .collect();
        let cfg = flacenc::config::Encoder::default().into_verified().unwrap();
        let src = flacenc::source::MemSource::from_samples(&pcm, 1, 16, INTERNAL_SR as usize);
        let stream = flacenc::encode_with_fixed_block_size(&cfg, src, cfg.block_size).unwrap();
        let mut sink = ByteSink::new();
        stream.write(&mut sink).unwrap();
        std::fs::write(path, sink.as_slice()).unwrap();
    }

    #[test]
    fn deterministic_seeded_offline_export_produces_clean_flac() {
        let tmp_dir = std::env::temp_dir().join("tacnet_director_test_export");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let clips_dir = tmp_dir.join("clips");
        std::fs::create_dir_all(&clips_dir).unwrap();
        write_mono_tone_flac(&clips_dir.join("t0.flac"), 600.0, 24_000);
        write_mono_tone_flac(&clips_dir.join("t1.flac"), 900.0, 24_000);

        let mut manifest = Manifest {
            version: 1,
            sample_rate: INTERNAL_SR,
            channels: 1,
            sfx: vec![],
            exchanges: vec![Exchange {
                id: "syn_01".to_string(),
                source_video: "synthetic".to_string(),
                category: ExchangeCategory::ReconSalute,
                phase: BattlePhase::Screening,
                primary_callsigns: vec!["Overlord".to_string(), "Scout 1-1".to_string()],
                turns: vec![
                    Turn {
                        turn_index: 0,
                        clip_path: "clips/t0.flac".to_string(),
                        duration_s: 0.5,
                        speaker_callsign: "Scout 1-1".to_string(),
                        transcript: "Checking in, over.".to_string(),
                        allow_interleave_after: false,
                        min_gap_ms: 400,
                        max_gap_ms: 600,
                    },
                    Turn {
                        turn_index: 1,
                        clip_path: "clips/t1.flac".to_string(),
                        duration_s: 0.5,
                        speaker_callsign: "Overlord".to_string(),
                        transcript: "Solid copy, out.".to_string(),
                        allow_interleave_after: false,
                        min_gap_ms: 400,
                        max_gap_ms: 600,
                    },
                ],
                collision_families: BTreeSet::new(),
            }],
            assets_dir: tmp_dir.clone(),
        };
        manifest.validate_and_index().unwrap();

        let p1 = tmp_dir.join("det_a.flac");
        let p2 = tmp_dir.join("det_b.flac");

        let mk_opts = |out: PathBuf| ExportOptions {
            minutes: 0.05, // 3.0 seconds
            out_path: out,
            also_opus: false,
            director_cfg: DirectorConfig {
                seed: 20261219,
                arc_minutes: 15.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
            bed_path: None,
            radio_vol: 1.0,
            bed_vol: 0.30,
            rf_noise_db: -42.0,
            rf_noise_muted: false,
            progress_permille: None,
            cancel_flag: None,
        };

        let r1 = run_export(manifest.clone(), &mk_opts(p1.clone())).unwrap();
        let _r2 = run_export(manifest, &mk_opts(p2.clone())).unwrap();

        assert!(r1.transmissions >= 2);
        assert!(r1.rms_dbfs > -35.0, "Export silent: {} dBFS", r1.rms_dbfs);
        assert!(r1.peak_dbfs <= -1.40, "Export clipped: {:.2} dBFS", r1.peak_dbfs);
        assert_eq!(std::fs::read(&p1).unwrap(), std::fs::read(&p2).unwrap());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn stress_export_wav_cancellation_and_invalid_durations() {
        let tmp_dir = std::env::temp_dir().join("tacnet_export_stress_test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let clips_dir = tmp_dir.join("clips");
        std::fs::create_dir_all(&clips_dir).unwrap();
        write_mono_tone_flac(&clips_dir.join("t0.flac"), 700.0, 24_000);

        let mut manifest = Manifest {
            version: 1,
            sample_rate: INTERNAL_SR,
            channels: 1,
            sfx: vec![],
            exchanges: vec![Exchange {
                id: "syn_wav".to_string(),
                source_video: "synthetic".to_string(),
                category: ExchangeCategory::AmbientCheckin,
                phase: BattlePhase::Screening,
                primary_callsigns: vec!["Overlord".to_string()],
                turns: vec![Turn {
                    turn_index: 0,
                    clip_path: "clips/t0.flac".to_string(),
                    duration_s: 0.5,
                    speaker_callsign: "Overlord".to_string(),
                    transcript: "Radio check.".to_string(),
                    allow_interleave_after: false,
                    min_gap_ms: 400,
                    max_gap_ms: 600,
                }],
                collision_families: BTreeSet::new(),
            }],
            assets_dir: tmp_dir.clone(),
        };
        manifest.validate_and_index().unwrap();

        // 1) Invalid durations must fail cleanly
        for bad_min in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let opts = ExportOptions {
                minutes: bad_min,
                out_path: tmp_dir.join("bad.flac"),
                also_opus: false,
                director_cfg: DirectorConfig::default(),
                bed_path: None,
                radio_vol: 1.0,
                bed_vol: 0.3,
                rf_noise_db: -42.0,
                rf_noise_muted: false,
                progress_permille: None,
                cancel_flag: None,
            };
            assert!(run_export(manifest.clone(), &opts).is_err());
        }

        // 2) Pre-set cancel flag aborts cleanly without writing output
        let cancel = Arc::new(AtomicBool::new(true));
        let cancel_opts = ExportOptions {
            minutes: 0.2,
            out_path: tmp_dir.join("cancelled.flac"),
            also_opus: false,
            director_cfg: DirectorConfig::default(),
            bed_path: None,
            radio_vol: 1.0,
            bed_vol: 0.3,
            rf_noise_db: -42.0,
            rf_noise_muted: false,
            progress_permille: None,
            cancel_flag: Some(cancel),
        };
        assert!(run_export(manifest.clone(), &cancel_opts).is_err());
        assert!(!tmp_dir.join("cancelled.flac").exists());

        // 3) WAV export produces valid non-clipping 48 kHz stereo WAV + transcript
        let wav_path = tmp_dir.join("ok.wav");
        let wav_opts = ExportOptions {
            minutes: 0.05,
            out_path: wav_path.clone(),
            also_opus: false,
            director_cfg: DirectorConfig {
                seed: 4242,
                arc_minutes: 10.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
            bed_path: None,
            radio_vol: 1.0,
            bed_vol: 0.3,
            rf_noise_db: -42.0,
            rf_noise_muted: false,
            progress_permille: None,
            cancel_flag: None,
        };
        let rep = run_export(manifest, &wav_opts).unwrap();
        assert!(wav_path.exists());
        assert!(rep.transcript_path.exists());
        assert!(rep.peak_dbfs <= -1.40);

        let reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(reader.spec().sample_rate, INTERNAL_SR);
        assert_eq!(reader.spec().channels, 2);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
