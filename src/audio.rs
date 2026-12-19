use crate::director::{ActiveThreadSnapshot, Director, DirectorConfig, RfProfile, ScheduledEvent};
use crate::dsp::{
    BedStreamer, INTERNAL_SR, MixEngine, SfxBank, StereoResampler, decode_flac_mono,
    process_radio_clip, render_freq_hop_sweep,
};
use crate::manifest::{BattlePhase, ExchangeCategory, Manifest};
use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, OutputCallbackInfo, SampleFormat, SizedSample, Stream, StreamConfig};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TranscriptLine {
    pub timestamp_s: f64,
    pub sector: u32,
    pub phase: BattlePhase,
    pub speaker: String,
    pub exchange_title: String,
    pub turn_display: String,
    pub text: String,
    pub is_system: bool,
}

#[derive(Debug, Clone)]
pub struct HudState {
    pub sector: u32,
    pub phase: BattlePhase,
    pub phase_progress: f64,
    pub elapsed_s: f64,
    pub paused: bool,
    pub radio_vol: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    pub bed_name: Option<String>,
    pub bed_error: Option<String>,
    pub rf_noise_db: f32,
    pub rf_noise_muted: bool,
    pub eas_enabled: bool,
    pub device_name: String,
    pub device_sr: u32,
    pub device_channels: u16,
    pub peak_l_dbfs: f32,
    pub peak_r_dbfs: f32,
    pub limiter_gr_db: f32,
    pub limiter_active: bool,
    pub seed: u64,
    pub active_threads: Vec<ActiveThreadSnapshot>,
    pub current_speaker: String,
    pub current_exchange: String,
    pub current_transcript: String,
    pub history: VecDeque<TranscriptLine>,
}

#[derive(Debug, Clone)]
pub enum ControlCommand {
    SkipClip,
    EscalatePhase,
    TriggerFreqHop,
    SetPhase(BattlePhase),
    SetEasEnabled(bool),
    SetRfNoise { db: f32, muted: bool },
    SwapBed(Option<PathBuf>),
    ClearHistory,
}

pub struct LiveControls {
    pub paused: AtomicBool,
    pub quit: AtomicBool,
    pub bed_enabled: AtomicBool,
    radio_vol_bits: AtomicU32,
    bed_vol_bits: AtomicU32,
    pub cmds: Mutex<VecDeque<ControlCommand>>,
}

impl LiveControls {
    pub fn new(radio_vol: f32, bed_vol: f32, bed_enabled: bool) -> Self {
        Self {
            paused: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            bed_enabled: AtomicBool::new(bed_enabled),
            radio_vol_bits: AtomicU32::new(radio_vol.to_bits()),
            bed_vol_bits: AtomicU32::new(bed_vol.to_bits()),
            cmds: Mutex::new(VecDeque::new()),
        }
    }

    pub fn radio_vol(&self) -> f32 {
        f32::from_bits(self.radio_vol_bits.load(Ordering::Relaxed))
    }

    pub fn bed_vol(&self) -> f32 {
        f32::from_bits(self.bed_vol_bits.load(Ordering::Relaxed))
    }

    pub fn set_radio_vol(&self, val: f32) {
        self.radio_vol_bits
            .store(val.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    pub fn set_bed_vol(&self, val: f32) {
        self.bed_vol_bits
            .store(val.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_bed_enabled(&self, enabled: bool) {
        self.bed_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_bed_enabled(&self) -> bool {
        self.bed_enabled.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn send(&self, cmd: ControlCommand) {
        if let Ok(mut q) = self.cmds.lock() {
            q.push_back(cmd);
        }
    }
}

/// Shared transmission buffer builder used identically by both Live Audio and Offline Export.
pub fn assemble_transmission_buffer(
    raw_mono: &[f32],
    profile: RfProfile,
    is_eas: bool,
    pre_gap_ms: u32,
    post_gap_ms: u32,
    sfx: &SfxBank,
    rng: &mut ChaCha8Rng,
) -> Vec<f32> {
    let processed = process_radio_clip(raw_mono, profile, is_eas);
    let pre_n = ((pre_gap_ms as u64 * INTERNAL_SR as u64) / 1000) as usize;
    let post_n = ((post_gap_ms as u64 * INTERNAL_SR as u64) / 1000) as usize;

    let ptt = if !is_eas {
        sfx.pick_ptt_open(rng)
    } else {
        None
    };
    let tail = if !is_eas {
        sfx.pick_squelch_tail(rng)
    } else {
        None
    };

    let ptt_lead = ptt.map(|s| s.len().min(3600)).unwrap_or(0);
    let tail_len = tail.map(|s| s.len().min(6000)).unwrap_or(0);
    let total = pre_n + ptt_lead + processed.len() + tail_len + post_n;
    let mut out = vec![0.0_f32; total];

    if let Some(p) = ptt {
        let len = p.len().min(ptt_lead);
        for i in 0..len {
            out[pre_n + i] += p[i] * 0.24;
        }
    }

    let speech_start = pre_n + ptt_lead;
    for (i, &s) in processed.iter().enumerate() {
        out[speech_start + i] += s;
    }

    if let Some(t) = tail {
        let tail_start = speech_start + processed.len();
        let len = t.len().min(tail_len);
        for i in 0..len {
            out[tail_start + i] += t[i] * 0.26;
        }
    }

    out
}

pub struct LiveAudioConfig {
    pub director_cfg: DirectorConfig,
    pub bed_path: Option<PathBuf>,
    pub bed_enabled: bool,
    pub radio_vol: f32,
    pub bed_vol: f32,
    pub rf_noise_db: f32,
    pub rf_noise_muted: bool,
}

pub struct LiveSession {
    _stream: Stream,
    producer_handle: Option<JoinHandle<()>>,
    pub controls: Arc<LiveControls>,
    pub hud_state: Arc<Mutex<HudState>>,
}

impl LiveSession {
    pub fn start(manifest: Manifest, cfg: LiveAudioConfig) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("No default WASAPI audio output device found"))?;
        let device_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default Output".to_string());

        let supported = device
            .default_output_config()
            .context("Failed to query default WASAPI output config")?;
        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();
        let device_sr = stream_config.sample_rate;
        let device_channels = stream_config.channels;

        let mut bed_error = None;
        let (bed_streamer, bed_name) = match &cfg.bed_path {
            Some(p) => match BedStreamer::open(p) {
                Ok(b) => (
                    Some(b),
                    p.file_name().map(|n| n.to_string_lossy().to_string()),
                ),
                Err(e) => {
                    bed_error = Some(format!("Bed load failed: {}", e));
                    (None, None)
                }
            },
            None => (None, None),
        };
        let sfx_bank = SfxBank::load(&manifest)?;

        let rb_cap = ((device_sr as usize) * 2).max(16_384);
        let rb = HeapRb::<f32>::new(rb_cap);
        let (mut prod, cons) = rb.split();

        let controls = Arc::new(LiveControls::new(cfg.radio_vol, cfg.bed_vol, cfg.bed_enabled));
        let hud_state = Arc::new(Mutex::new(HudState {
            sector: 1,
            phase: cfg.director_cfg.start_phase,
            phase_progress: 0.0,
            elapsed_s: 0.0,
            paused: false,
            radio_vol: cfg.radio_vol,
            bed_vol: cfg.bed_vol,
            bed_enabled: cfg.bed_enabled,
            bed_name,
            bed_error,
            rf_noise_db: cfg.rf_noise_db,
            rf_noise_muted: cfg.rf_noise_muted,
            eas_enabled: !cfg.director_cfg.no_eas,
            device_name,
            device_sr,
            device_channels,
            peak_l_dbfs: -60.0,
            peak_r_dbfs: -60.0,
            limiter_gr_db: 0.0,
            limiter_active: false,
            seed: cfg.director_cfg.seed,
            active_threads: Vec::new(),
            current_speaker: "NET STANDBY".to_string(),
            current_exchange: "INITIALIZING".to_string(),
            current_transcript: String::new(),
            history: VecDeque::with_capacity(200),
        }));

        let stream = match sample_format {
            SampleFormat::F32 => {
                build_output_stream::<f32>(&device, stream_config, cons, Arc::clone(&controls))?
            }
            SampleFormat::I16 => {
                build_output_stream::<i16>(&device, stream_config, cons, Arc::clone(&controls))?
            }
            SampleFormat::I32 => {
                build_output_stream::<i32>(&device, stream_config, cons, Arc::clone(&controls))?
            }
            SampleFormat::U16 => {
                build_output_stream::<u16>(&device, stream_config, cons, Arc::clone(&controls))?
            }
            other => {
                return Err(anyhow!("Unsupported WASAPI sample format: {:?}", other));
            }
        };

        let prod_controls = Arc::clone(&controls);
        let prod_hud = Arc::clone(&hud_state);
        let seed = cfg.director_cfg.seed;
        let rf_noise_db = cfg.rf_noise_db;
        let rf_noise_muted = cfg.rf_noise_muted;
        let dir_cfg = cfg.director_cfg.clone();

        let producer_handle = thread::Builder::new()
            .name("tacnet-dsp-producer".to_string())
            .spawn(move || {
                let mut director = Director::new(manifest, dir_cfg);
                let mut mix = MixEngine::new(
                    seed,
                    rf_noise_db,
                    rf_noise_muted,
                    bed_streamer,
                    prod_controls.radio_vol(),
                    prod_controls.bed_vol(),
                    prod_controls.is_bed_enabled(),
                );
                let mut sfx_rng = ChaCha8Rng::seed_from_u64(seed ^ 0xA1B2_C3D4);
                let mut resampler = StereoResampler::new(INTERNAL_SR, device_sr);
                let mut block = Vec::with_capacity(2048);
                let mut rendered_frames: u64 = 0;
                let mut ui_frames_acc: u64 = 0;
                let mut current_slot: Option<usize> = None;

                while !prod_controls.quit.load(Ordering::Relaxed) {
                    if let Ok(mut q) = prod_controls.cmds.lock() {
                        while let Some(cmd) = q.pop_front() {
                            match cmd {
                                ControlCommand::SkipClip => mix.skip_current_clip(),
                                ControlCommand::EscalatePhase => director.escalate_phase(),
                                ControlCommand::TriggerFreqHop => director.trigger_freq_hop(),
                                ControlCommand::SetPhase(p) => director.set_phase(p),
                                ControlCommand::SetEasEnabled(enabled) => {
                                    director.set_no_eas(!enabled);
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.eas_enabled = enabled;
                                    }
                                }
                                ControlCommand::SetRfNoise { db, muted } => {
                                    mix.rf_noise.set_level(db, muted);
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.rf_noise_db = db;
                                        h.rf_noise_muted = muted;
                                    }
                                }
                                ControlCommand::SwapBed(opt_path) => match opt_path {
                                    Some(p) => match BedStreamer::open(&p) {
                                        Ok(b) => {
                                            mix.swap_bed(Some(b));
                                            if let Ok(mut h) = prod_hud.lock() {
                                                h.bed_name = p
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().to_string());
                                                h.bed_error = None;
                                            }
                                        }
                                        Err(e) => {
                                            if let Ok(mut h) = prod_hud.lock() {
                                                h.bed_error = Some(format!("{}", e));
                                            }
                                        }
                                    },
                                    None => {
                                        mix.swap_bed(None);
                                        if let Ok(mut h) = prod_hud.lock() {
                                            h.bed_name = None;
                                            h.bed_error = None;
                                        }
                                    }
                                },
                                ControlCommand::ClearHistory => {
                                    if let Ok(mut h) = prod_hud.lock() {
                                        h.history.clear();
                                    }
                                }
                            }
                        }
                    }

                    mix.radio_vol = prod_controls.radio_vol();
                    mix.bed_vol = prod_controls.bed_vol();
                    mix.bed_enabled = prod_controls.is_bed_enabled();

                    if prod_controls.paused.load(Ordering::Relaxed) {
                        if let Ok(mut h) = prod_hud.lock() {
                            h.paused = true;
                            h.radio_vol = mix.radio_vol;
                            h.bed_vol = mix.bed_vol;
                            h.bed_enabled = mix.bed_enabled;
                            h.peak_l_dbfs = -60.0;
                            h.peak_r_dbfs = -60.0;
                            h.limiter_active = false;
                            h.limiter_gr_db = 0.0;
                        }
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }

                    let free_samples = prod.vacant_len();
                    let block_frames = 512usize;
                    if free_samples < block_frames * 2 {
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }

                    if mix.is_clip_finished() {
                        let ev = director.next_event();
                        let elapsed_now = rendered_frames as f64 / device_sr as f64;
                        match ev {
                            ScheduledEvent::Transmit {
                                sector,
                                phase,
                                thread_slot,
                                exchange_title,
                                category,
                                turn_index,
                                total_turns,
                                clip_path,
                                speaker_callsign,
                                transcript,
                                is_eas,
                                rf_profile,
                                pre_gap_ms,
                                post_gap_ms,
                                ..
                            } => {
                                current_slot = Some(thread_slot);
                                let full_path = director.manifest().clip_full_path(&clip_path);
                                match decode_flac_mono(&full_path) {
                                    Ok(raw) => {
                                        let buf = assemble_transmission_buffer(
                                            &raw,
                                            rf_profile,
                                            is_eas,
                                            pre_gap_ms,
                                            post_gap_ms,
                                            &sfx_bank,
                                            &mut sfx_rng,
                                        );
                                        mix.load_radio_buffer(buf, rf_profile.pan);
                                    }
                                    Err(_) => {
                                        mix.load_radio_buffer(vec![0.0; 24_000], 0.0);
                                    }
                                }

                                let threads_snap = director.active_thread_snapshots(current_slot);
                                if let Ok(mut h) = prod_hud.lock() {
                                    h.sector = sector;
                                    h.phase = phase;
                                    h.phase_progress = director.phase_progress();
                                    h.active_threads = threads_snap;
                                    h.current_speaker = speaker_callsign.clone();
                                    h.current_exchange = format!(
                                        "{} [{}/{}]",
                                        exchange_title,
                                        turn_index + 1,
                                        total_turns
                                    );
                                    h.current_transcript = transcript.clone();
                                    let tag = if category == ExchangeCategory::Hammerdown {
                                        format!("CLIMAX {}/{}", turn_index + 1, total_turns)
                                    } else {
                                        format!("{}/{}", turn_index + 1, total_turns)
                                    };
                                    h.history.push_back(TranscriptLine {
                                        timestamp_s: elapsed_now,
                                        sector,
                                        phase,
                                        speaker: speaker_callsign,
                                        exchange_title,
                                        turn_display: tag,
                                        text: transcript,
                                        is_system: is_eas,
                                    });
                                    while h.history.len() > 250 {
                                        h.history.pop_front();
                                    }
                                }
                            }
                            ScheduledEvent::FreqHopSweep {
                                new_sector,
                                sweep_ms,
                            } => {
                                current_slot = None;
                                let sweep = render_freq_hop_sweep(
                                    sweep_ms,
                                    &sfx_bank,
                                    &mut sfx_rng,
                                    &mut mix.rf_noise,
                                );
                                mix.load_radio_buffer(sweep, 0.0);
                                if let Ok(mut h) = prod_hud.lock() {
                                    h.sector = new_sector;
                                    h.phase = director.phase();
                                    h.phase_progress = 0.0;
                                    h.active_threads.clear();
                                    h.current_speaker = "NET CONTROL".to_string();
                                    h.current_exchange =
                                        format!("FREQ HOP -> SECTOR {:02}", new_sector);
                                    h.current_transcript =
                                        "Rolling SINCGARS hopset to new tactical sector..."
                                            .to_string();
                                    h.history.push_back(TranscriptLine {
                                        timestamp_s: elapsed_now,
                                        sector: new_sector,
                                        phase: director.phase(),
                                        speaker: "SINCGARS".to_string(),
                                        exchange_title: "FREQ HOP".to_string(),
                                        turn_display: format!("SEC {:02}", new_sector),
                                        text: format!(
                                            "--- FREQUENCY HOP COMPLETE: ENTERING SECTOR {:02} ---",
                                            new_sector
                                        ),
                                        is_system: true,
                                    });
                                    while h.history.len() > 250 {
                                        h.history.pop_front();
                                    }
                                }
                            }
                        }
                    }

                    resampler.render_into(&mut block, block_frames, || mix.next_frame_48k());
                    let pushed = prod.push_slice(&block);
                    rendered_frames += (pushed / 2) as u64;
                    ui_frames_acc += (pushed / 2) as u64;

                    if ui_frames_acc >= (device_sr as u64 / 30) {
                        ui_frames_acc = 0;
                        let tel = mix.limiter.take_telemetry();
                        let threads_snap = director.active_thread_snapshots(current_slot);
                        if let Ok(mut h) = prod_hud.lock() {
                            h.paused = false;
                            h.elapsed_s = rendered_frames as f64 / device_sr as f64;
                            h.phase = director.phase();
                            h.phase_progress = director.phase_progress();
                            h.radio_vol = mix.radio_vol;
                            h.bed_vol = mix.bed_vol;
                            h.bed_enabled = mix.bed_enabled;
                            h.peak_l_dbfs = tel.peak_l_dbfs;
                            h.peak_r_dbfs = tel.peak_r_dbfs;
                            h.limiter_gr_db = tel.gr_db;
                            h.limiter_active = tel.limiting;
                            h.active_threads = threads_snap;
                        }
                    }
                }
            })
            .context("Failed to spawn audio producer thread")?;

        thread::sleep(Duration::from_millis(80));
        stream.play().context("Failed to start WASAPI output stream")?;

        Ok(Self {
            _stream: stream,
            producer_handle: Some(producer_handle),
            controls,
            hud_state,
        })
    }

    pub fn shutdown(&mut self) {
        self.controls.quit.store(true, Ordering::Relaxed);
        if let Some(handle) = self.producer_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Real-time CPAL output stream callback.
/// STRICT REALTIME GUARANTEE: Zero heap allocations, zero mutex locks, zero I/O.
fn build_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut cons: ringbuf::HeapCons<f32>,
    controls: Arc<LiveControls>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &OutputCallbackInfo| {
                let paused = controls.paused.load(Ordering::Relaxed)
                    || controls.quit.load(Ordering::Relaxed);
                if paused {
                    let zero = T::from_sample(0.0_f32);
                    for s in data.iter_mut() {
                        *s = zero;
                    }
                    return;
                }

                for frame in data.chunks_mut(channels) {
                    let l = cons.try_pop().unwrap_or(0.0_f32);
                    let r = cons.try_pop().unwrap_or(0.0_f32);
                    match channels {
                        0 => {}
                        1 => {
                            frame[0] = T::from_sample((l + r) * 0.5);
                        }
                        2 => {
                            frame[0] = T::from_sample(l);
                            frame[1] = T::from_sample(r);
                        }
                        _ => {
                            frame[0] = T::from_sample(l);
                            frame[1] = T::from_sample(r);
                            let zero = T::from_sample(0.0_f32);
                            for extra in &mut frame[2..] {
                                *extra = zero;
                            }
                        }
                    }
                }
            },
            |_err| {},
            None,
        )
        .context("Failed to build CPAL WASAPI output stream")?;
    Ok(stream)
}
