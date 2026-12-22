use crate::director::RfProfile;
use crate::manifest::{Manifest, SfxKind};
use anyhow::{Context, Result, anyhow};
use rand::Rng;
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::fs::File;
use std::path::{Path, PathBuf};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia_opus::OpusDecoder;

pub const INTERNAL_SR: u32 = 48_000;
/// -6.0 dB attenuation factor for EAS alert broadcast tones.
pub const EAS_ATTENUATION: f32 = 0.501_187_23;
/// -1.5 dBFS master brickwall ceiling (linear).
pub const LIMITER_CEILING: f32 = 0.841_395_14;
/// 30 ms smooth gain ramp duration for click-free Ambience Bed toggling (1440 frames @ 48 kHz).
pub const BED_RAMP_FRAMES: usize = 1440;

#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
pub fn lin_to_db(lin: f32) -> f32 {
    20.0 * (lin.max(1e-12)).log10()
}

/// Decode a mono or stereo 16/24-bit FLAC clip using `claxon` into normalized mono f32 samples.
pub fn decode_flac_mono(path: &Path) -> Result<Vec<f32>> {
    let mut reader = claxon::FlacReader::open(path)
        .with_context(|| format!("Failed to open FLAC clip {}", path.display()))?;
    let info = reader.streaminfo();
    let channels = (info.channels as usize).max(1);
    let bps = info.bits_per_sample.clamp(1, 32);
    let scale = 1.0_f32 / ((1_u64 << (bps - 1)) as f32);

    let mut out = Vec::with_capacity(info.samples.unwrap_or(0) as usize);
    if channels == 1 {
        for s in reader.samples() {
            let v = s.with_context(|| format!("FLAC decode error in {}", path.display()))?;
            out.push((v as f32) * scale);
        }
    } else {
        let mut iter = reader.samples();
        loop {
            let mut acc = 0.0_f32;
            let mut got = 0usize;
            for _ in 0..channels {
                if let Some(s) = iter.next() {
                    let v =
                        s.with_context(|| format!("FLAC decode error in {}", path.display()))?;
                    acc += (v as f32) * scale;
                    got += 1;
                } else {
                    break;
                }
            }
            if got == 0 {
                break;
            }
            out.push(acc / (got as f32));
        }
    }
    Ok(out)
}

/// Direct Form II Transposed 2nd-order biquad filter.
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn highpass(sr: f32, freq_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq_hz.clamp(20.0, sr * 0.45) / sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn lowpass(sr: f32, freq_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq_hz.clamp(50.0, sr * 0.45) / sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn bandpass(sr: f32, center_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (center_hz.clamp(50.0, sr * 0.45) / sr);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if !self.z1.is_finite() || self.z1.abs() < 1e-24 {
            self.z1 = 0.0;
        }
        if !self.z2.is_finite() || self.z2.abs() < 1e-24 {
            self.z2 = 0.0;
        }
        if y.is_finite() { y } else { 0.0 }
    }
}

/// Band-limited continuous tactical RF receiver noise floor generator.
pub struct RfNoiseGen {
    state: u64,
    b0: f32,
    b1: f32,
    b2: f32,
    b3: f32,
    b4: f32,
    b5: f32,
    b6: f32,
    hp: Biquad,
    lp: Biquad,
    gain: f32,
    target_gain: f32,
}

impl RfNoiseGen {
    pub fn new(seed: u64, level_dbfs: f32, muted: bool) -> Self {
        let sr = INTERNAL_SR as f32;
        let g = if muted {
            0.0
        } else {
            db_to_lin(level_dbfs.clamp(-60.0, -25.0)) / 0.24
        };
        Self {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).max(1),
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
            b3: 0.0,
            b4: 0.0,
            b5: 0.0,
            b6: 0.0,
            hp: Biquad::highpass(sr, 300.0, 0.707),
            lp: Biquad::lowpass(sr, 3300.0, 0.707),
            gain: g,
            target_gain: g,
        }
    }

    pub fn set_level(&mut self, level_dbfs: f32, muted: bool) {
        self.target_gain = if muted {
            0.0
        } else {
            db_to_lin(level_dbfs.clamp(-60.0, -25.0)) / 0.24
        };
    }

    #[inline]
    fn next_white(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        let u = ((x >> 40) as u32) as f32 / ((1u32 << 24) as f32);
        u * 2.0 - 1.0
    }

    /// Raw unscaled band-limited receiver noise (used for frequency-hop static sweeps even when muted).
    #[inline]
    pub fn next_raw_band(&mut self) -> f32 {
        let white = self.next_white();
        self.b0 = 0.99886 * self.b0 + white * 0.0555179;
        self.b1 = 0.99332 * self.b1 + white * 0.0750759;
        self.b2 = 0.96900 * self.b2 + white * 0.1538520;
        self.b3 = 0.86650 * self.b3 + white * 0.3104856;
        self.b4 = 0.55000 * self.b4 + white * 0.5329522;
        self.b5 = -0.7616 * self.b5 - white * 0.0168980;
        let pink =
            (self.b0 + self.b1 + self.b2 + self.b3 + self.b4 + self.b5 + self.b6 + white * 0.5362)
                * 0.11;
        self.b6 = white * 0.115926;

        let mixed = pink * 0.75 + white * 0.10;
        self.lp.process(self.hp.process(mixed))
    }

    #[inline]
    pub fn next_sample(&mut self) -> f32 {
        // Smooth 20ms exponential gain slewing for click-free slider/mute adjustments
        self.gain += (self.target_gain - self.gain) * 0.002;
        self.next_raw_band() * self.gain
    }
}

/// Preloaded standalone PTT clicks, squelch tails, and static bursts from the asset pack.
#[derive(Debug, Clone, Default)]
pub struct SfxBank {
    pub ptt_open: Vec<Vec<f32>>,
    pub squelch_tail: Vec<Vec<f32>>,
    pub static_burst: Vec<Vec<f32>>,
}

impl SfxBank {
    pub fn load(manifest: &Manifest) -> Result<Self> {
        let mut bank = Self::default();
        for entry in &manifest.sfx {
            let full = manifest.clip_full_path(&entry.path);
            if !full.exists() {
                continue;
            }
            let samples = decode_flac_mono(&full)?;
            match entry.kind {
                SfxKind::PttOpen => bank.ptt_open.push(samples),
                SfxKind::SquelchTail => bank.squelch_tail.push(samples),
                SfxKind::StaticBurst => bank.static_burst.push(samples),
            }
        }
        Ok(bank)
    }

    pub fn pick_ptt_open<R: Rng>(&self, rng: &mut R) -> Option<&[f32]> {
        if self.ptt_open.is_empty() {
            None
        } else {
            Some(&self.ptt_open[rng.random_range(0..self.ptt_open.len())])
        }
    }

    pub fn pick_squelch_tail<R: Rng>(&self, rng: &mut R) -> Option<&[f32]> {
        if self.squelch_tail.is_empty() {
            None
        } else {
            Some(&self.squelch_tail[rng.random_range(0..self.squelch_tail.len())])
        }
    }

    pub fn pick_static_burst<R: Rng>(&self, rng: &mut R) -> Option<&[f32]> {
        if self.static_burst.is_empty() {
            None
        } else {
            Some(&self.static_burst[rng.random_range(0..self.static_burst.len())])
        }
    }
}

/// Apply subtle per-exchange RF bandpass tilt, distance gain, and optional -6 dB EAS attenuation.
pub fn process_radio_clip(samples: &[f32], profile: RfProfile, is_eas: bool) -> Vec<f32> {
    let sr = INTERNAL_SR as f32;
    let mut hp = Biquad::highpass(sr, profile.hp_hz, 0.707);
    let mut lp = Biquad::lowpass(sr, profile.lp_hz, 0.78);
    let mut gain = db_to_lin(profile.gain_db);
    if is_eas {
        gain *= EAS_ATTENUATION;
    }

    let wet = if is_eas { 0.25 } else { 0.65 };
    let dry = 1.0 - wet;

    let mut out = Vec::with_capacity(samples.len());
    for &s in samples {
        let filtered = lp.process(hp.process(s));
        let y = (s * dry + filtered * wet) * gain;
        out.push(if y.is_finite() { y } else { 0.0 });
    }
    out
}

/// Generate a tactical frequency-hop static sweep buffer (mono, 48 kHz).
pub fn render_freq_hop_sweep(
    sweep_ms: u32,
    sfx: &SfxBank,
    rng: &mut impl Rng,
    noise: &mut RfNoiseGen,
) -> Vec<f32> {
    let n = ((sweep_ms as u64 * INTERNAL_SR as u64) / 1000) as usize;
    let mut out = vec![0.0_f32; n.max(4800)];
    let sr = INTERNAL_SR as f32;

    let mut bp = Biquad::bandpass(sr, 1200.0, 2.2);
    let mut phase = 0.0_f32;
    let out_len_f = out.len() as f32;
    for (i, slot) in out.iter_mut().enumerate() {
        let t = (i as f32) / out_len_f;
        let env = (t * PI).sin().powf(0.6);
        let hiss = noise.next_raw_band() * 0.45;
        let freq = 650.0 + 1800.0 * (1.0 - t);
        phase += 2.0 * PI * freq / sr;
        let chirp = if (0.35..0.55).contains(&t) {
            let ct = ((t - 0.35) / 0.20 * PI).sin();
            phase.sin() * 0.06 * ct
        } else {
            0.0
        };
        *slot = (bp.process(hiss) * 0.35 + hiss * 0.20 + chirp) * env;
    }

    if let Some(burst) = sfx.pick_static_burst(rng) {
        let len = burst.len().min(out.len());
        for i in 0..len {
            out[i] += burst[i] * 0.45;
        }
    }
    if let Some(sq) = sfx.pick_squelch_tail(rng) {
        if out.len() > sq.len() {
            let start = out.len() - sq.len();
            for i in 0..sq.len() {
                out[start + i] += sq[i] * 0.40;
            }
        }
    }

    let fade = 480.min(out.len() / 4);
    for i in 0..fade {
        let g = (i as f32) / (fade as f32);
        out[i] *= g;
        let end_i = out.len() - 1 - i;
        out[end_i] *= g;
    }
    out
}

#[derive(Debug, Clone, Copy)]
pub struct LimiterTelemetry {
    pub peak_l_dbfs: f32,
    pub peak_r_dbfs: f32,
    pub gr_db: f32,
    pub limiting: bool,
}

/// Hearing-safe master lookahead brickwall peak limiter at -1.5 dBFS.
pub struct MasterLimiter {
    ceiling: f32,
    delay_l: Vec<f32>,
    delay_r: Vec<f32>,
    peak_ring: Vec<f32>,
    cursor: usize,
    gain: f32,
    release_coeff: f32,
    peak_l_lin: f32,
    peak_r_lin: f32,
    min_gain: f32,
}

impl MasterLimiter {
    pub fn new(sr: u32, ceiling_lin: f32) -> Self {
        let lookahead = ((sr as usize) * 5) / 1000;
        let len = lookahead.max(32);
        let release_s = 0.080_f32;
        let release_coeff = (-1.0 / (release_s * sr as f32)).exp();
        Self {
            ceiling: ceiling_lin,
            delay_l: vec![0.0; len],
            delay_r: vec![0.0; len],
            peak_ring: vec![0.0; len],
            cursor: 0,
            gain: 1.0,
            release_coeff,
            peak_l_lin: 0.0,
            peak_r_lin: 0.0,
            min_gain: 1.0,
        }
    }

    #[inline]
    pub fn process_frame(&mut self, in_l: f32, in_r: f32) -> (f32, f32) {
        let l = if in_l.is_finite() { in_l } else { 0.0 };
        let r = if in_r.is_finite() { in_r } else { 0.0 };

        let out_l = self.delay_l[self.cursor];
        let out_r = self.delay_r[self.cursor];

        self.delay_l[self.cursor] = l;
        self.delay_r[self.cursor] = r;
        self.peak_ring[self.cursor] = l.abs().max(r.abs());
        self.cursor = (self.cursor + 1) % self.delay_l.len();

        let mut window_peak = 0.0_f32;
        for &p in &self.peak_ring {
            if p > window_peak {
                window_peak = p;
            }
        }

        let target_gain = if window_peak > self.ceiling {
            self.ceiling / window_peak
        } else {
            1.0
        };

        if target_gain < self.gain {
            let attack = 1.0 - (-6.0 / (self.delay_l.len() as f32)).exp();
            self.gain += (target_gain - self.gain) * attack;
            let out_mag = out_l.abs().max(out_r.abs());
            if self.gain * out_mag > self.ceiling {
                self.gain = self.ceiling / out_mag.max(1e-9);
            }
        } else {
            self.gain = self.release_coeff * self.gain + (1.0 - self.release_coeff) * target_gain;
        }

        let mut yl = out_l * self.gain;
        let mut yr = out_r * self.gain;

        let hard_cap = self.ceiling * 1.005;
        yl = yl.clamp(-hard_cap, hard_cap);
        yr = yr.clamp(-hard_cap, hard_cap);
        if !yl.is_finite() {
            yl = 0.0;
        }
        if !yr.is_finite() {
            yr = 0.0;
        }

        self.peak_l_lin = self.peak_l_lin.max(yl.abs());
        self.peak_r_lin = self.peak_r_lin.max(yr.abs());
        self.min_gain = self.min_gain.min(self.gain);
        (yl, yr)
    }

    pub fn take_telemetry(&mut self) -> LimiterTelemetry {
        let tel = LimiterTelemetry {
            peak_l_dbfs: lin_to_db(self.peak_l_lin).max(-60.0),
            peak_r_dbfs: lin_to_db(self.peak_r_lin).max(-60.0),
            gr_db: (-lin_to_db(self.min_gain)).max(0.0),
            limiting: self.min_gain < 0.992,
        };
        self.peak_l_lin = 0.0;
        self.peak_r_lin = 0.0;
        self.min_gain = 1.0;
        tel
    }
}

/// Seamless, zero-gap streaming decoder for external background ambience loops
/// (`.flac`, `.ogg` Vorbis/Opus, `.opus`, `.wav`, `.mp3`) using Symphonia 0.6 + symphonia-opus.
pub struct BedStreamer {
    path: PathBuf,
    codecs: CodecRegistry,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    src_sr: u32,
    src_channels: usize,
    fifo: VecDeque<(f32, f32)>,
    resample_phase: f64,
    prev_frame: (f32, f32),
    curr_frame: (f32, f32),
    resample_primed: bool,
    wrap_count: u64,
}

impl BedStreamer {
    pub fn open(path: &Path) -> Result<Self> {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);

        let (format, decoder, track_id, src_sr, src_channels) = Self::open_inner(path, &codecs)?;
        Ok(Self {
            path: path.to_path_buf(),
            codecs,
            format,
            decoder,
            track_id,
            src_sr,
            src_channels,
            fifo: VecDeque::with_capacity(16_384),
            resample_phase: 0.0,
            prev_frame: (0.0, 0.0),
            curr_frame: (0.0, 0.0),
            resample_primed: false,
            wrap_count: 0,
        })
    }

    fn open_inner(
        path: &Path,
        codecs: &CodecRegistry,
    ) -> Result<(
        Box<dyn FormatReader>,
        Box<dyn AudioDecoder>,
        u32,
        u32,
        usize,
    )> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open ambience bed {}", path.display()))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .with_context(|| format!("Unsupported ambience bed format: {}", path.display()))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| anyhow!("No audio track found in {}", path.display()))?;
        let track_id = track.id;
        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| anyhow!("Track has no audio codec params in {}", path.display()))?
            .clone();

        let src_sr = codec_params.sample_rate.unwrap_or(INTERNAL_SR);
        let src_channels = codec_params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(2)
            .max(1);

        let decoder = codecs
            .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
            .with_context(|| format!("Failed to create decoder for {}", path.display()))?;

        Ok((format, decoder, track_id, src_sr, src_channels))
    }

    #[allow(dead_code)]
    pub fn wrap_count(&self) -> u64 {
        self.wrap_count
    }

    #[allow(dead_code)]
    pub fn source_info(&self) -> (u32, usize) {
        (self.src_sr, self.src_channels)
    }

    fn rewind_seamless(&mut self) -> Result<()> {
        let (format, decoder, track_id, src_sr, src_channels) =
            Self::open_inner(&self.path, &self.codecs)?;
        self.format = format;
        self.decoder = decoder;
        self.track_id = track_id;
        self.src_sr = src_sr;
        self.src_channels = src_channels;
        self.wrap_count += 1;
        Ok(())
    }

    fn decode_next_packet_into_fifo(&mut self) -> bool {
        let mut reopened_this_call = false;
        let mut consecutive_skips = 0usize;
        loop {
            if consecutive_skips >= 64 {
                return false;
            }
            match self.format.next_packet() {
                Ok(Some(packet)) => {
                    if packet.track_id != self.track_id {
                        consecutive_skips += 1;
                        continue;
                    }
                    match self.decoder.decode(&packet) {
                        Ok(audio_buf) => {
                            let frames = audio_buf.frames();
                            if frames == 0 {
                                consecutive_skips += 1;
                                continue;
                            }
                            let ch = audio_buf.num_planes().max(1);
                            let mut interleaved: Vec<f32> = Vec::with_capacity(frames * ch);
                            audio_buf.copy_to_vec_interleaved(&mut interleaved);
                            if ch == 1 {
                                for s in interleaved {
                                    let v = if s.is_finite() { s } else { 0.0 };
                                    self.fifo.push_back((v, v));
                                }
                            } else {
                                for chunk in interleaved.chunks_exact(ch) {
                                    let l = if chunk[0].is_finite() { chunk[0] } else { 0.0 };
                                    let r = if chunk[1].is_finite() { chunk[1] } else { 0.0 };
                                    self.fifo.push_back((l, r));
                                }
                            }
                            return true;
                        }
                        Err(SymphError::DecodeError(_)) => {
                            consecutive_skips += 1;
                            continue;
                        }
                        Err(_) => {
                            if reopened_this_call || self.rewind_seamless().is_err() {
                                return false;
                            }
                            reopened_this_call = true;
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    if reopened_this_call || self.rewind_seamless().is_err() {
                        return false;
                    }
                    reopened_this_call = true;
                }
            }
        }
    }

    fn next_src_frame(&mut self) -> (f32, f32) {
        while self.fifo.is_empty() {
            if !self.decode_next_packet_into_fifo() {
                return (0.0, 0.0);
            }
        }
        self.fifo.pop_front().unwrap_or((0.0, 0.0))
    }

    /// Return the next stereo frame at 48000 Hz, seamlessly looping forever.
    pub fn next_frame_48k(&mut self) -> (f32, f32) {
        if self.src_sr == INTERNAL_SR {
            return self.next_src_frame();
        }

        if !self.resample_primed {
            self.prev_frame = self.next_src_frame();
            self.curr_frame = self.next_src_frame();
            self.resample_primed = true;
        }

        let step = (self.src_sr as f64) / (INTERNAL_SR as f64);
        while self.resample_phase >= 1.0 {
            self.resample_phase -= 1.0;
            self.prev_frame = self.curr_frame;
            self.curr_frame = self.next_src_frame();
        }

        let frac = self.resample_phase as f32;
        let l = self.prev_frame.0 + (self.curr_frame.0 - self.prev_frame.0) * frac;
        let r = self.prev_frame.1 + (self.curr_frame.1 - self.prev_frame.1) * frac;
        self.resample_phase += step;
        (l, r)
    }
}

/// Summary of an ambience bed loudness analysis used to compute an optimal radio-to-bed ratio.
#[derive(Debug, Clone, Copy)]
pub struct BedAnalysis {
    pub rms_dbfs: f32,
    pub speech_band_dbfs: f32,
    pub peak_dbfs: f32,
    pub analyzed_s: f32,
    /// Recommended bed volume multiplier when Radio Volume is at 1.0 (100%).
    pub optimal_bed_vol: f32,
}

/// Analyze up to 45 seconds of an ambience bed file to estimate integrated active RMS,
/// speech-band (300-3400 Hz) masking energy, and an optimal bed volume relative to -16 LUFS radio speech.
pub fn analyze_bed_loudness(path: &Path) -> Result<BedAnalysis> {
    let mut streamer = BedStreamer::open(path)?;
    let max_frames: usize = (INTERNAL_SR as usize) * 45;
    let sr = INTERNAL_SR as f32;
    let mut hp = Biquad::highpass(sr, 300.0, 0.707);
    let mut lp = Biquad::lowpass(sr, 3400.0, 0.707);

    // Measure in 50ms blocks (2400 frames) so we can gate pure digital silence
    let block_len = 2400usize;
    let mut active_sq_sum = 0.0_f64;
    let mut speech_sq_sum = 0.0_f64;
    let mut active_frames = 0usize;
    let mut total_frames = 0usize;
    let mut peak_lin = 0.0_f32;
    let silence_gate_lin = db_to_lin(-55.0);

    while total_frames < max_frames {
        let mut blk_sq = 0.0_f64;
        let mut blk_speech_sq = 0.0_f64;
        let mut blk_n = 0usize;

        for _ in 0..block_len {
            if total_frames >= max_frames || streamer.wrap_count() >= 1 {
                break;
            }
            let (l, r) = streamer.next_frame_48k();
            let mono = 0.5 * (l + r);
            let sb = lp.process(hp.process(mono));
            peak_lin = peak_lin.max(l.abs()).max(r.abs());
            blk_sq += 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
            blk_speech_sq += (sb as f64) * (sb as f64);
            blk_n += 1;
            total_frames += 1;
        }

        if blk_n == 0 {
            break;
        }
        let blk_rms = (blk_sq / (blk_n as f64)).sqrt() as f32;
        if blk_rms >= silence_gate_lin {
            active_sq_sum += blk_sq;
            speech_sq_sum += blk_speech_sq;
            active_frames += blk_n;
        }
        if streamer.wrap_count() >= 1 {
            break;
        }
    }

    let denom = active_frames.max(1) as f64;
    let rms_lin = (active_sq_sum / denom).sqrt() as f32;
    let speech_lin = (speech_sq_sum / denom).sqrt() as f32;
    let rms_dbfs = lin_to_db(rms_lin).max(-60.0);
    let speech_band_dbfs = lin_to_db(speech_lin).max(-60.0);
    let peak_dbfs = lin_to_db(peak_lin).max(-60.0);

    // Radio clips sit around -16.5 dBFS RMS. Place ambience bed ~12 dB underneath (-28.5 dBFS),
    // and tuck slightly lower (-30.0 dBFS) when speech-band masking energy is dense (e.g. heavy gunfire).
    let speech_mask_penalty = if speech_band_dbfs > rms_dbfs - 2.5 {
        1.5_f32
    } else {
        0.0_f32
    };
    let target_bed_dbfs = -28.5 - speech_mask_penalty;
    // Blend broadband RMS (70%) and speech-band RMS (30%) for perceptually balanced masking control
    let effective_bed_db = rms_dbfs * 0.70 + speech_band_dbfs * 0.30;
    let optimal_bed_vol = db_to_lin(target_bed_dbfs - effective_bed_db).clamp(0.05, 1.0);

    Ok(BedAnalysis {
        rms_dbfs,
        speech_band_dbfs,
        peak_dbfs,
        analyzed_s: (total_frames as f32) / (INTERNAL_SR as f32),
        optimal_bed_vol,
    })
}

/// 4-point Catmull-Rom cubic Hermite resampler from internal 48 kHz stereo to
/// arbitrary WASAPI mixer output sample rates (44.1 kHz, 48 kHz, 96 kHz, 192 kHz, etc.).
pub struct StereoResampler {
    in_sr: u32,
    out_sr: u32,
    step: f64,
    phase: f64,
    win: [(f32, f32); 4],
    primed: bool,
}

impl StereoResampler {
    pub fn new(in_sr: u32, out_sr: u32) -> Self {
        Self {
            in_sr,
            out_sr,
            step: (in_sr as f64) / (out_sr.max(1) as f64),
            phase: 0.0,
            win: [(0.0, 0.0); 4],
            primed: false,
        }
    }

    #[inline]
    fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
        let t2 = t * t;
        let t3 = t2 * t;
        0.5 * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
    }

    pub fn render_into<F>(&mut self, out_stereo: &mut Vec<f32>, out_frames: usize, mut next_in: F)
    where
        F: FnMut() -> (f32, f32),
    {
        out_stereo.clear();
        out_stereo.reserve(out_frames * 2);

        if self.in_sr == self.out_sr {
            for _ in 0..out_frames {
                let (l, r) = next_in();
                out_stereo.push(l);
                out_stereo.push(r);
            }
            return;
        }

        if !self.primed {
            self.win[0] = next_in();
            self.win[1] = self.win[0];
            self.win[2] = next_in();
            self.win[3] = next_in();
            self.primed = true;
        }

        for _ in 0..out_frames {
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.win[0] = self.win[1];
                self.win[1] = self.win[2];
                self.win[2] = self.win[3];
                self.win[3] = next_in();
            }
            let t = self.phase as f32;
            let l = Self::catmull_rom(
                self.win[0].0,
                self.win[1].0,
                self.win[2].0,
                self.win[3].0,
                t,
            );
            let r = Self::catmull_rom(
                self.win[0].1,
                self.win[1].1,
                self.win[2].1,
                self.win[3].1,
                t,
            );
            out_stereo.push(if l.is_finite() { l } else { 0.0 });
            out_stereo.push(if r.is_finite() { r } else { 0.0 });
            self.phase += self.step;
        }
    }
}

/// Core stateful 48 kHz radio + ambience + limiter mixer shared identically between
/// Live WASAPI playback and Offline Export mode.
pub struct MixEngine {
    pub rf_noise: RfNoiseGen,
    pub bed: Option<BedStreamer>,
    pub limiter: MasterLimiter,
    pub radio_vol: f32,
    /// Smooth 15 ms click-free effective radio gain (prevents zipper clicks on slider drags/typed jumps).
    radio_gain_current: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    /// Smooth 30 ms click-free effective bed gain (ramps toward `if bed_enabled { bed_vol } else { 0.0 }`).
    bed_gain_current: f32,
    bed_ramp_step: f32,
    current_clip: Vec<f32>,
    current_pos: usize,
    pan_gain_l: f32,
    pan_gain_r: f32,
}

impl MixEngine {
    pub fn new(
        seed: u64,
        rf_noise_db: f32,
        rf_noise_muted: bool,
        bed: Option<BedStreamer>,
        radio_vol: f32,
        bed_vol: f32,
        bed_enabled: bool,
    ) -> Self {
        let init_radio_vol = if radio_vol.is_finite() {
            radio_vol.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let init_bed_gain = if bed_enabled && bed.is_some() {
            bed_vol.clamp(0.0, 2.0)
        } else {
            0.0
        };
        Self {
            rf_noise: RfNoiseGen::new(seed ^ 0x55AA_33CC, rf_noise_db, rf_noise_muted),
            bed,
            limiter: MasterLimiter::new(INTERNAL_SR, LIMITER_CEILING),
            radio_vol: init_radio_vol,
            radio_gain_current: init_radio_vol,
            bed_vol,
            bed_enabled,
            bed_gain_current: init_bed_gain,
            bed_ramp_step: 1.0 / (BED_RAMP_FRAMES as f32),
            current_clip: Vec::new(),
            current_pos: 0,
            pan_gain_l: 1.0,
            pan_gain_r: 1.0,
        }
    }

    pub fn swap_bed(&mut self, new_bed: Option<BedStreamer>) {
        self.bed = new_bed;
        // Start from 0 so the newly hot-swapped bed fades in smoothly over 30 ms (zero click)
        self.bed_gain_current = 0.0;
    }

    #[allow(dead_code)]
    pub fn bed_gain_current(&self) -> f32 {
        self.bed_gain_current
    }

    pub fn is_clip_finished(&self) -> bool {
        self.current_pos >= self.current_clip.len()
    }

    pub fn skip_current_clip(&mut self) {
        let remain = self.current_clip.len().saturating_sub(self.current_pos);
        if remain > 384 {
            let end = self.current_pos + 384;
            for i in 0..384 {
                let g = 1.0 - (i as f32 / 384.0);
                self.current_clip[self.current_pos + i] *= g;
            }
            self.current_clip.truncate(end);
        }
    }

    pub fn load_radio_buffer(&mut self, samples: Vec<f32>, pan: f32) {
        self.current_clip = samples;
        self.current_pos = 0;
        let clamped_pan = if pan.is_finite() {
            pan.clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let angle = (clamped_pan + 1.0) * (PI * 0.25);
        self.pan_gain_l = angle.cos() * std::f32::consts::SQRT_2;
        self.pan_gain_r = angle.sin() * std::f32::consts::SQRT_2;
    }

    /// Render a single stereo frame at 48000 Hz through radio mixer + smooth-ramped bed + RF noise + brickwall limiter.
    #[inline]
    pub fn next_frame_48k(&mut self) -> (f32, f32) {
        // Smooth 15 ms click-free gain ramp for Radio Volume changes
        let target_radio = if self.radio_vol.is_finite() {
            self.radio_vol.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let rdiff = target_radio - self.radio_gain_current;
        let rstep = 1.0 / 720.0_f32; // ~15 ms @ 48 kHz
        if rdiff.abs() <= rstep {
            self.radio_gain_current = target_radio;
        } else {
            self.radio_gain_current += rdiff.signum() * rstep;
        }

        let rf = self.rf_noise.next_sample() * self.radio_gain_current;
        let radio = if self.current_pos < self.current_clip.len() {
            let s = self.current_clip[self.current_pos] * self.radio_gain_current;
            self.current_pos += 1;
            s
        } else {
            0.0
        };

        let mut mix_l = radio * self.pan_gain_l + rf;
        let mut mix_r = radio * self.pan_gain_r + rf;

        // Smooth 30 ms click-free gain ramp for Ambience Bed toggle & volume slider
        let target_bed_gain = if self.bed_enabled && self.bed.is_some() {
            self.bed_vol.clamp(0.0, 2.0)
        } else {
            0.0
        };
        let diff = target_bed_gain - self.bed_gain_current;
        let max_step = self.bed_ramp_step * self.bed_vol.max(0.25);
        if diff.abs() <= max_step {
            self.bed_gain_current = target_bed_gain;
        } else {
            self.bed_gain_current += diff.signum() * max_step;
        }

        if let Some(bed) = &mut self.bed {
            if self.bed_gain_current > 1e-6 {
                let (bl, br) = bed.next_frame_48k();
                mix_l += bl * self.bed_gain_current;
                mix_r += br * self.bed_gain_current;
            }
        }

        self.limiter.process_frame(mix_l, mix_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_synthetic_wav(path: &Path, freq_hz: f32, frames: usize, channels: usize) {
        let spec = hound::WavSpec {
            channels: channels as u16,
            sample_rate: INTERNAL_SR,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..frames {
            let s = (2.0 * PI * freq_hz * (i as f32) / (INTERNAL_SR as f32)).sin() * 0.5;
            let v = (s * 32767.0).round() as i16;
            for _ in 0..channels {
                w.write_sample(v).unwrap();
            }
        }
        w.finalize().unwrap();
    }

    #[test]
    fn limiter_enforces_ceiling_and_zero_nans() {
        let mut lim = MasterLimiter::new(INTERNAL_SR, LIMITER_CEILING);
        let mut max_abs = 0.0_f32;
        for i in 0..24_000 {
            let t = i as f32 / INTERNAL_SR as f32;
            let sig = if i == 1000 {
                f32::NAN
            } else if (i / 480) % 2 == 0 {
                (t * 2.0 * PI * 440.0).sin() * 4.0
            } else {
                (t * 2.0 * PI * 120.0).sin() * 2.5
            };
            let (l, r) = lim.process_frame(sig, -sig);
            assert!(l.is_finite() && r.is_finite());
            max_abs = max_abs.max(l.abs()).max(r.abs());
        }
        let max_db = lin_to_db(max_abs);
        assert!(max_db <= -1.40, "Limiter exceeded ceiling: {:.3} dBFS", max_db);
        let tel = lim.take_telemetry();
        assert!(tel.limiting);
        assert!(tel.gr_db > 1.0);
    }

    #[test]
    fn eas_attenuation_is_minus_6_db() {
        let input: Vec<f32> = (0..4800)
            .map(|i| (2.0 * PI * 1000.0 * (i as f32) / (INTERNAL_SR as f32)).sin() * 0.5)
            .collect();
        let prof = RfProfile {
            hp_hz: 300.0,
            lp_hz: 3400.0,
            gain_db: 0.0,
            pan: 0.0,
        };
        let normal = process_radio_clip(&input, prof, false);
        let eas = process_radio_clip(&input, prof, true);
        let rms_n = (normal.iter().map(|x| x * x).sum::<f32>() / normal.len() as f32).sqrt();
        let rms_e = (eas.iter().map(|x| x * x).sum::<f32>() / eas.len() as f32).sqrt();
        let ratio_db = lin_to_db(rms_e / rms_n);
        assert!((-6.5..=-5.5).contains(&ratio_db), "got {:.2} dB", ratio_db);
    }

    #[test]
    fn resampler_handles_44100_and_96000_cleanly() {
        for &target_sr in &[44_100_u32, 48_000, 96_000] {
            let mut rs = StereoResampler::new(48_000, target_sr);
            let mut n = 0usize;
            let mut out = Vec::new();
            rs.render_into(&mut out, 1024, || {
                let s = ((n as f32) * 2.0 * PI * 1000.0 / 48_000.0).sin() * 0.5;
                n += 1;
                (s, s)
            });
            assert_eq!(out.len(), 2048);
            assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 0.6));
        }
    }

    #[test]
    fn bed_toggle_ramps_smoothly_over_30ms_and_hotswaps_cleanly() {
        let tmp = std::env::temp_dir().join("tacnet_bed_ramp_test");
        let _ = std::fs::create_dir_all(&tmp);
        let bed_a = tmp.join("bed_a.wav");
        let bed_b = tmp.join("bed_b.wav");
        write_synthetic_wav(&bed_a, 220.0, 4800, 2);
        write_synthetic_wav(&bed_b, 440.0, 4800, 2);

        let streamer_a = BedStreamer::open(&bed_a).unwrap();
        let mut mix = MixEngine::new(7, -60.0, true, Some(streamer_a), 0.0, 0.5, true);
        assert!((mix.bed_gain_current() - 0.5).abs() < 1e-4);

        // Toggle OFF: verify gradual fade over ~30ms (not instant step)
        mix.bed_enabled = false;
        let mut prev_l = 0.0_f32;
        let mut max_delta = 0.0_f32;
        for i in 0..2000 {
            let (l, r) = mix.next_frame_48k();
            assert!(l.is_finite() && r.is_finite());
            if i == 700 {
                // Mid-ramp (~15ms): gain must be strictly between 0 and 0.5
                assert!(mix.bed_gain_current() > 0.05 && mix.bed_gain_current() < 0.45);
            }
            if i > 0 {
                max_delta = max_delta.max((l - prev_l).abs());
            }
            prev_l = l;
        }
        assert_eq!(mix.bed_gain_current(), 0.0, "Bed should finish ramping to 0 after >30ms");
        assert!(max_delta < 0.05, "Detected discontinuity/click during fade-out: {}", max_delta);

        // Hot-swap to bed B and toggle ON: verify smooth ramp back up to 0.5 + wrap continuity
        let streamer_b = BedStreamer::open(&bed_b).unwrap();
        mix.swap_bed(Some(streamer_b));
        mix.bed_enabled = true;
        for _ in 0..10_000 {
            let (l, r) = mix.next_frame_48k();
            assert!(l.is_finite() && r.is_finite());
        }
        assert!((mix.bed_gain_current() - 0.5).abs() < 1e-4);
        assert!(mix.bed.as_ref().unwrap().wrap_count() >= 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn analyze_bed_loudness_computes_lower_gain_for_louder_beds() {
        let tmp = std::env::temp_dir().join("tacnet_bed_analyze_test");
        let _ = std::fs::create_dir_all(&tmp);
        let loud_wav = tmp.join("loud.wav");
        let quiet_wav = tmp.join("quiet.wav");

        let write_amp = |p: &Path, amp: f32| {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: INTERNAL_SR,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(p, spec).unwrap();
            for i in 0..(INTERNAL_SR as usize) {
                let s = (2.0 * PI * 800.0 * (i as f32) / (INTERNAL_SR as f32)).sin() * amp;
                let v = (s * 32767.0).round() as i16;
                w.write_sample(v).unwrap();
                w.write_sample(v).unwrap();
            }
            w.finalize().unwrap();
        };

        write_amp(&loud_wav, 0.70); // ~ -6 dBFS RMS
        write_amp(&quiet_wav, 0.06); // ~ -27 dBFS RMS

        let a_loud = analyze_bed_loudness(&loud_wav).unwrap();
        let a_quiet = analyze_bed_loudness(&quiet_wav).unwrap();

        assert!(a_loud.rms_dbfs > a_quiet.rms_dbfs + 15.0);
        assert!(
            a_loud.optimal_bed_vol < a_quiet.optimal_bed_vol * 0.35,
            "Expected much lower optimal volume for loud bed ({:.3}) vs quiet bed ({:.3})",
            a_loud.optimal_bed_vol,
            a_quiet.optimal_bed_vol
        );
        assert!((0.05..=1.0).contains(&a_loud.optimal_bed_vol));
        assert!((0.05..=1.0).contains(&a_quiet.optimal_bed_vol));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_beds_analyze_cleanly_if_present() {
        let beds_dir = Path::new("assets/beds");
        let Ok(entries) = std::fs::read_dir(beds_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let a = analyze_bed_loudness(&p).unwrap();
                assert!(a.rms_dbfs.is_finite());
                assert!(a.speech_band_dbfs.is_finite());
                assert!(a.peak_dbfs.is_finite());
                assert!((0.05..=1.0).contains(&a.optimal_bed_vol));
                println!(
                    "Bed {}: {:.1}s | RMS {:.2} dBFS | Speech {:.2} dBFS | Peak {:.2} dBFS | Optimal {:.0}%",
                    p.file_name().unwrap_or_default().to_string_lossy(),
                    a.analyzed_s,
                    a.rms_dbfs,
                    a.speech_band_dbfs,
                    a.peak_dbfs,
                    a.optimal_bed_vol * 100.0
                );
            }
        }
    }

    #[test]
    fn stress_dsp_chaos_radio_vol_ramp_spikes_and_all_sample_rates() {
        let mut mix = MixEngine::new(999, -42.0, false, None, 1.0, 0.30, false);
        // Load a hot buffer containing normal signal + nuclear spikes + NaN/Inf
        let mut buf = vec![0.4_f32; 4500];
        buf[1200] = 100.0;
        buf[1201] = -100.0;
        buf[1300] = f32::NAN;
        buf[1301] = f32::INFINITY;
        buf[1302] = f32::NEG_INFINITY;
        mix.load_radio_buffer(buf, 0.25);

        // Prime past the 5 ms (240-frame) limiter lookahead delay, then step-jump radio_vol 1.0 -> 0.0
        let mut max_delta = 0.0_f32;
        let mut prev_l = 0.0_f32;
        for i in 0..4500 {
            if i == 350 {
                mix.radio_vol = 0.0;
            }
            if i == 2000 {
                mix.radio_vol = 1.5;
            }
            if i == 3000 {
                mix.skip_current_clip();
            }
            let (l, r) = mix.next_frame_48k();
            assert!(l.is_finite() && r.is_finite(), "Non-finite output at frame {}", i);
            let peak_db = lin_to_db(l.abs().max(r.abs()));
            assert!(peak_db <= -1.40, "Limiter ceiling breached at frame {}: {:.2} dBFS", i, peak_db);
            // Measure smoothness across the 1.0 -> 0.0 radio_vol ramp (after 240-frame limiter delay)
            if i > 360 && i < 1150 {
                max_delta = max_delta.max((l - prev_l).abs());
            }
            prev_l = l;
        }
        assert!(max_delta < 0.02, "Radio volume jump clicked: max_delta={}", max_delta);

        // Verify StereoResampler across 44.1 kHz, 48 kHz, 96 kHz, 192 kHz
        for out_sr in [44_100_u32, 48_000, 96_000, 192_000] {
            let mut rs = StereoResampler::new(INTERNAL_SR, out_sr);
            let mut out = Vec::new();
            let mut idx = 0usize;
            rs.render_into(&mut out, 2048, || {
                idx += 1;
                let s = (2.0 * PI * 440.0 * (idx as f32) / (INTERNAL_SR as f32)).sin() * 0.5;
                (s, -s)
            });
            assert_eq!(out.len(), 2048 * 2);
            assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }

        // Verify corrupt/non-audio file returns Err cleanly without panic or hang
        let bad = std::env::temp_dir().join("tacnet_corrupt_bed.opus");
        std::fs::write(&bad, b"this is definitely not an opus stream 1234567890").unwrap();
        assert!(BedStreamer::open(&bad).is_err());
        assert!(analyze_bed_loudness(&bad).is_err());
        let _ = std::fs::remove_file(&bad);
    }
}
