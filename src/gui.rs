use crate::audio::{
    ControlCommand, HudState, LiveAudioConfig, LiveSession, OutputDeviceInfo, TranscriptLine,
    enumerate_output_devices,
};
use crate::config::{
    BedOption, CONFIG_FILENAME, TacnetConfig, format_bed_label, resolve_bed_path, scan_beds_dir,
    to_portable_path,
};
use crate::director::DirectorConfig;
use crate::dsp::{BedAnalysis, analyze_bed_loudness};
use crate::export::{ExportOptions, ExportReport, run_export};
use crate::manifest::{BattlePhase, Manifest};
use anyhow::Result;
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2};
use rand::Rng;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    LiveNet,
    OfflineExport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Flac,
    Opus,
}

struct ExportJobState {
    running: bool,
    progress_permille: Arc<AtomicU32>,
    cancel_flag: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<ExportReport, String>>>>,
    last_report: Option<ExportReport>,
    last_error: Option<String>,
}

impl Default for ExportJobState {
    fn default() -> Self {
        Self {
            running: false,
            progress_permille: Arc::new(AtomicU32::new(0)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            result: Arc::new(Mutex::new(None)),
            last_report: None,
            last_error: None,
        }
    }
}

pub struct GuiLaunchArgs {
    pub base_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub config_path: PathBuf,
    pub config: TacnetConfig,
    pub seed: u64,
    pub manifest: Result<Manifest, String>,
}

const APP_ICON_RGBA: &[u8] = include_bytes!("../icons/tacnet_64.rgba");

pub fn run_gui(args: GuiLaunchArgs) -> Result<()> {
    let icon = Arc::new(egui::IconData {
        rgba: APP_ICON_RGBA.to_vec(),
        width: 64,
        height: 64,
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TACNET DIRECTOR")
            .with_icon(icon)
            .with_inner_size([1080.0, 740.0])
            .with_min_inner_size([840.0, 580.0]),
        ..Default::default()
    };

    eframe::run_native(
        "TACNET DIRECTOR",
        options,
        Box::new(move |cc| {
            apply_tactical_theme(&cc.egui_ctx);
            Ok(Box::new(TacnetApp::new(args)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Failed to launch desktop GUI: {}", e))?;

    Ok(())
}

fn apply_tactical_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(13, 17, 21);
    visuals.panel_fill = Color32::from_rgb(13, 17, 21);
    visuals.faint_bg_color = Color32::from_rgb(20, 26, 32);
    visuals.extreme_bg_color = Color32::from_rgb(9, 12, 15);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(22, 28, 35);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(42, 54, 66));
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(28, 36, 45);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(52, 68, 84));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 52, 64);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(76, 175, 118));
    visuals.widgets.active.bg_fill = Color32::from_rgb(44, 72, 58);
    visuals.selection.bg_fill = Color32::from_rgb(34, 96, 66);
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(110, 231, 160));
    ctx.set_visuals(visuals);
}

struct TacnetApp {
    base_dir: PathBuf,
    assets_dir: PathBuf,
    config_path: PathBuf,
    config: TacnetConfig,
    beds: Vec<BedOption>,
    output_devices: Vec<OutputDeviceInfo>,
    device_picker_open: bool,
    device_search: String,
    device_switch_error: Option<String>,
    bed_analyzing: bool,
    bed_analysis_result: Arc<Mutex<Option<(String, bool, Result<BedAnalysis, String>)>>>,
    bed_analysis: Option<(String, BedAnalysis)>,
    bed_analysis_error: Option<String>,
    manifest: Option<Manifest>,
    startup_error: Option<String>,
    session: Option<LiveSession>,
    tab: ActiveTab,
    auto_scroll: bool,
    seed: u64,
    cached_history_ver: u64,
    cached_history: Vec<TranscriptLine>,

    // Export tab state
    export_minutes: f64,
    export_seed_text: String,
    export_start_phase: u8,
    export_include_bed: bool,
    export_eas_enabled: bool,
    export_format: ExportFormat,
    export_out_path: PathBuf,
    export_job: ExportJobState,
}

impl TacnetApp {
    fn new(args: GuiLaunchArgs) -> Self {
        let mut config = args.config.sanitized();
        let beds = scan_beds_dir(&args.base_dir, &args.assets_dir);
        let output_devices = enumerate_output_devices();

        // If no bed was configured yet and `assets/beds/` has a loop, auto-select the first one
        if config.selected_bed.is_none() {
            if let Some(first) = beds.first() {
                config.selected_bed = Some(first.stored_path.clone());
            }
        }

        let resolved_bed = config
            .selected_bed
            .as_deref()
            .map(|s| resolve_bed_path(&args.base_dir, s))
            .filter(|p| p.exists());

        let (manifest_opt, session_opt, startup_error) = match args.manifest {
            Ok(m) => {
                let start_phase =
                    BattlePhase::from_number(config.start_phase).unwrap_or(BattlePhase::Screening);
                let live_cfg = LiveAudioConfig {
                    director_cfg: DirectorConfig {
                        seed: args.seed,
                        arc_minutes: config.arc_minutes,
                        start_phase,
                        no_eas: !config.eas_enabled,
                    },
                    output_device_id: config.output_device_id.clone(),
                    output_device_name: config.output_device_name.clone(),
                    bed_path: resolved_bed,
                    bed_enabled: config.bed_enabled,
                    radio_vol: config.radio_vol,
                    bed_vol: config.bed_vol,
                    rf_noise_db: config.rf_noise_db,
                    rf_noise_muted: config.rf_noise_muted,
                    log_auto_clear: config.log_auto_clear,
                    log_max_lines: config.log_max_lines,
                };
                match LiveSession::start(m.clone(), live_cfg) {
                    Ok(sess) => (Some(m), Some(sess), None),
                    Err(e) => (Some(m), None, Some(format!("Audio engine failed: {}", e))),
                }
            }
            Err(err) => (None, None, Some(err)),
        };

        let default_export_path = args.base_dir.join("tacnet_session_30m.flac");
        let export_seed_text = args.seed.to_string();
        let export_start_phase = config.start_phase;
        let export_include_bed = config.bed_enabled && config.selected_bed.is_some();
        let export_eas_enabled = config.eas_enabled;

        let mut app = Self {
            base_dir: args.base_dir,
            assets_dir: args.assets_dir,
            config_path: args.config_path,
            config,
            beds,
            output_devices,
            device_picker_open: false,
            device_search: String::new(),
            device_switch_error: None,
            bed_analyzing: false,
            bed_analysis_result: Arc::new(Mutex::new(None)),
            bed_analysis: None,
            bed_analysis_error: None,
            manifest: manifest_opt,
            startup_error,
            session: session_opt,
            tab: ActiveTab::LiveNet,
            auto_scroll: true,
            seed: args.seed,
            cached_history_ver: u64::MAX,
            cached_history: Vec::new(),
            export_minutes: 30.0,
            export_seed_text,
            export_start_phase,
            export_include_bed,
            export_eas_enabled,
            export_format: ExportFormat::Flac,
            export_out_path: default_export_path,
            export_job: ExportJobState::default(),
        };
        if app.config.selected_bed.is_some() {
            app.trigger_bed_analysis(false);
        }
        app
    }

    fn save_config(&self) {
        let _ = self.config.save_to(&self.config_path);
    }

    fn current_bed_label(&self) -> String {
        match self.config.selected_bed.as_deref() {
            None => "None (Radio Only)".to_string(),
            Some(stored) => {
                if let Some(opt) = self.beds.iter().find(|b| b.stored_path == stored) {
                    opt.label.clone()
                } else {
                    format_bed_label(&PathBuf::from(stored))
                }
            }
        }
    }

    fn apply_bed_selection(&mut self, stored_path: Option<String>) {
        self.config.selected_bed = stored_path.clone();
        self.bed_analysis = None;
        self.bed_analysis_error = None;
        if let Some(sess) = &self.session {
            let resolved = stored_path
                .as_deref()
                .map(|s| resolve_bed_path(&self.base_dir, s));
            sess.controls.send(ControlCommand::SwapBed(resolved));
        }
        self.save_config();
        if stored_path.is_some() {
            self.trigger_bed_analysis(self.config.auto_analyze_bed);
        } else {
            self.bed_analyzing = false;
        }
    }

    fn trigger_bed_analysis(&mut self, apply_on_finish: bool) {
        let Some(stored) = self.config.selected_bed.clone() else {
            self.bed_analyzing = false;
            self.bed_analysis = None;
            self.bed_analysis_error = None;
            return;
        };
        let full_path = resolve_bed_path(&self.base_dir, &stored);
        if !full_path.exists() {
            self.bed_analyzing = false;
            self.bed_analysis_error = Some(format!(
                "Ambience file not found: {}",
                full_path.display()
            ));
            return;
        }
        self.bed_analyzing = true;
        self.bed_analysis_error = None;
        let slot = Arc::clone(&self.bed_analysis_result);
        thread::spawn(move || {
            let res = analyze_bed_loudness(&full_path).map_err(|e| format!("{:#}", e));
            if let Ok(mut g) = slot.lock() {
                *g = Some((stored, apply_on_finish, res));
            }
        });
    }

    fn poll_bed_analysis(&mut self) {
        let finished = self
            .bed_analysis_result
            .try_lock()
            .ok()
            .and_then(|mut g| g.take());
        let Some((stored, apply_on_finish, res)) = finished else {
            return;
        };
        if self.config.selected_bed.as_deref() != Some(stored.as_str()) {
            return;
        }
        self.bed_analyzing = false;
        match res {
            Ok(analysis) => {
                self.bed_analysis = Some((stored, analysis));
                self.bed_analysis_error = None;
                if apply_on_finish {
                    self.config.bed_to_radio_ratio = analysis.optimal_bed_vol.clamp(0.0, 1.5);
                    self.config.bed_vol =
                        (self.config.radio_vol * self.config.bed_to_radio_ratio).clamp(0.0, 1.0);
                    if let Some(sess) = &self.session {
                        sess.controls.set_bed_vol(self.config.bed_vol);
                    }
                    self.save_config();
                }
            }
            Err(err) => {
                self.bed_analysis_error = Some(err);
            }
        }
    }

    fn apply_optimal_volume_defaults(&mut self) {
        self.config.radio_vol = 1.0;
        self.config.rf_noise_db = -42.0;
        self.config.rf_noise_muted = false;
        self.config.volume_ratio_lock = true;

        if let Some(sess) = &self.session {
            sess.controls.set_radio_vol(self.config.radio_vol);
            sess.controls.send(ControlCommand::SetRfNoise {
                db: self.config.rf_noise_db,
                muted: false,
            });
        }

        let cached_optimal = self
            .bed_analysis
            .as_ref()
            .and_then(|(stored, analysis)| {
                if self.config.selected_bed.as_deref() == Some(stored.as_str()) {
                    Some(analysis.optimal_bed_vol)
                } else {
                    None
                }
            });

        if let Some(opt_bed) = cached_optimal {
            self.config.bed_to_radio_ratio = opt_bed.clamp(0.0, 1.5);
            self.config.bed_vol = opt_bed.clamp(0.0, 1.0);
            if let Some(sess) = &self.session {
                sess.controls.set_bed_vol(self.config.bed_vol);
            }
            self.save_config();
        } else {
            self.config.bed_to_radio_ratio = 0.30;
            self.config.bed_vol = 0.30;
            if let Some(sess) = &self.session {
                sess.controls.set_bed_vol(self.config.bed_vol);
            }
            self.save_config();
            if self.config.selected_bed.is_some() {
                self.trigger_bed_analysis(true);
            }
        }
    }

    fn toggle_bed(&mut self) {
        self.config.bed_enabled = !self.config.bed_enabled;
        if let Some(sess) = &self.session {
            sess.controls.set_bed_enabled(self.config.bed_enabled);
        }
        self.save_config();
    }

    fn refresh_output_devices(&mut self, try_reconnect_saved: bool) {
        self.output_devices = enumerate_output_devices();
        if try_reconnect_saved
            && (self.config.output_device_id.is_some() || self.config.output_device_name.is_some())
        {
            if let Some(sess) = &mut self.session {
                let id = self.config.output_device_id.clone();
                let name = self.config.output_device_name.clone();
                match sess.switch_output_device(id.as_deref(), name.as_deref()) {
                    Ok(_) => self.device_switch_error = None,
                    Err(e) => self.device_switch_error = Some(format!("{:#}", e)),
                }
            }
        }
    }

    fn select_output_device(&mut self, dev: Option<OutputDeviceInfo>) {
        let (new_id, new_name) = match dev {
            Some(d) => (Some(d.id), Some(d.name)),
            None => (None, None),
        };
        if let Some(sess) = &mut self.session {
            match sess.switch_output_device(new_id.as_deref(), new_name.as_deref()) {
                Ok(_) => {
                    self.config.output_device_id = new_id;
                    self.config.output_device_name = new_name;
                    self.device_switch_error = None;
                    self.save_config();
                }
                Err(e) => {
                    self.device_switch_error = Some(format!("Failed to switch output: {:#}", e));
                }
            }
        } else {
            self.config.output_device_id = new_id;
            self.config.output_device_name = new_name;
            self.save_config();
        }
    }

    fn handle_hotkeys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            if let Some(sess) = &self.session {
                sess.controls.toggle_pause();
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::N)) {
            if let Some(sess) = &self.session {
                sess.controls.send(ControlCommand::SkipClip);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::E)) {
            if let Some(sess) = &self.session {
                sess.controls.send(ControlCommand::EscalatePhase);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F)) {
            if let Some(sess) = &self.session {
                sess.controls.send(ControlCommand::TriggerFreqHop);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::B)) {
            self.toggle_bed();
        }
    }

    fn poll_export_job(&mut self) {
        if !self.export_job.running {
            return;
        }
        let finished = self
            .export_job
            .result
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        if let Some(res) = finished {
            self.export_job.running = false;
            match res {
                Ok(rep) => {
                    self.export_job.last_report = Some(rep);
                    self.export_job.last_error = None;
                }
                Err(e) => {
                    self.export_job.last_error = Some(e);
                }
            }
        }
    }

    fn start_background_export(&mut self) {
        let Some(manifest) = self.manifest.clone() else {
            self.export_job.last_error =
                Some("No valid audio pack loaded (assets/manifest.json missing).".to_string());
            return;
        };
        let parsed_seed: u64 = self.export_seed_text.trim().parse().unwrap_or_else(|_| {
            let mut rng = rand::rng();
            rng.random::<u64>()
        });
        let start_phase =
            BattlePhase::from_number(self.export_start_phase).unwrap_or(BattlePhase::Screening);

        let mut out_path = self.export_out_path.clone();
        match self.export_format {
            ExportFormat::Flac => out_path.set_extension("flac"),
            ExportFormat::Opus => out_path.set_extension("opus"),
        };
        self.export_out_path = out_path.clone();

        let bed_path = if self.export_include_bed {
            self.config
                .selected_bed
                .as_deref()
                .map(|s| resolve_bed_path(&self.base_dir, s))
                .filter(|p| p.exists())
        } else {
            None
        };

        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let result_slot = Arc::new(Mutex::new(None));

        self.export_job = ExportJobState {
            running: true,
            progress_permille: Arc::clone(&progress),
            cancel_flag: Arc::clone(&cancel),
            result: Arc::clone(&result_slot),
            last_report: None,
            last_error: None,
        };

        let opts = ExportOptions {
            minutes: self.export_minutes.clamp(0.1, 240.0),
            out_path,
            also_opus: false,
            director_cfg: DirectorConfig {
                seed: parsed_seed,
                arc_minutes: self.config.arc_minutes,
                start_phase,
                no_eas: !self.export_eas_enabled,
            },
            bed_path,
            radio_vol: self.config.radio_vol,
            bed_vol: self.config.bed_vol,
            rf_noise_db: self.config.rf_noise_db,
            rf_noise_muted: self.config.rf_noise_muted,
            progress_permille: Some(progress),
            cancel_flag: Some(cancel),
        };

        thread::spawn(move || {
            let res = run_export(manifest, &opts).map_err(|e| format!("{:#}", e));
            if let Ok(mut g) = result_slot.lock() {
                *g = Some(res);
            }
        });
    }

    fn draw_header(&mut self, ui: &mut egui::Ui, snap: Option<&HudState>) {
        let card = Frame::new()
            .fill(Color32::from_rgb(18, 24, 30))
            .stroke(Stroke::new(1.0, Color32::from_rgb(44, 60, 74)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(12, 9));

        card.show(ui, |ui| {
            ui.horizontal(|ui| {
                // Title & status
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("TACNET DIRECTOR")
                                .strong()
                                .size(19.0)
                                .color(Color32::from_rgb(106, 226, 152)),
                        );
                        ui.add_space(8.0);
                        if let Some(st) = snap {
                            let badge_color = match st.phase {
                                BattlePhase::Screening => Color32::from_rgb(40, 110, 90),
                                BattlePhase::ContactRoe => Color32::from_rgb(140, 110, 32),
                                BattlePhase::HeavySupport => Color32::from_rgb(165, 84, 28),
                                BattlePhase::AttritionBrokenArrow => Color32::from_rgb(165, 42, 42),
                                BattlePhase::EvacHammerdown => Color32::from_rgb(190, 28, 62),
                            };
                            Frame::new()
                                .fill(badge_color)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(st.phase.badge_label())
                                            .strong()
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    );
                                });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "SEC {:02}  |  {}  |  SEED {}",
                                    st.sector,
                                    fmt_hhmmss(st.elapsed_s),
                                    st.seed
                                ))
                                .monospace()
                                .size(11.5)
                                .color(Color32::from_rgb(160, 178, 194)),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!("OFFLINE  |  SEED {}", self.seed))
                                    .monospace()
                                    .size(11.5)
                                    .color(Color32::from_rgb(220, 120, 100)),
                            );
                        }
                    });

                    if let Some(st) = snap {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let mode_prefix = if self.config.output_device_id.is_none()
                                && self.config.output_device_name.is_none()
                            {
                                "Default: "
                            } else {
                                ""
                            };
                            let out_label = format!(
                                "🔊 {}{} ({} Hz · {}ch) ▾",
                                mode_prefix,
                                truncate_chars(&st.device_name, 38),
                                st.device_sr,
                                st.device_channels
                            );
                            if ui
                                .button(
                                    RichText::new(out_label)
                                        .size(11.5)
                                        .color(Color32::from_rgb(176, 214, 236)),
                                )
                                .on_hover_text(
                                    "Select a Windows audio output device (searchable list for large setups). Your choice is saved automatically and remembered across restarts.",
                                )
                                .clicked()
                            {
                                self.device_picker_open = !self.device_picker_open;
                                if self.device_picker_open {
                                    self.output_devices = enumerate_output_devices();
                                }
                            }

                            if ui
                                .button("↻")
                                .on_hover_text(
                                    "Rescan Windows playback devices (e.g. after powering on a wireless headset) and reconnect your saved output device if available.",
                                )
                                .clicked()
                            {
                                self.refresh_output_devices(true);
                            }

                            ui.add_space(6.0);
                            let bar = egui::ProgressBar::new(st.phase_progress as f32)
                                .desired_width(130.0)
                                .desired_height(10.0)
                                .text(format!("Arc {:.0}%", st.phase_progress * 100.0));
                            ui.add(bar);
                        });

                        if let Some(notice) = &st.device_notice {
                            ui.label(
                                RichText::new(format!("⚠ {}", notice))
                                    .size(10.5)
                                    .color(Color32::from_rgb(240, 192, 86)),
                            );
                        }
                    } else {
                        ui.add_space(4.0);
                        let saved_lbl = self
                            .config
                            .output_device_name
                            .as_deref()
                            .unwrap_or("System Default");
                        if ui
                            .button(format!("🔊 Output: {} ▾", truncate_chars(saved_lbl, 38)))
                            .on_hover_text("Select and save your preferred Windows audio output device.")
                            .clicked()
                        {
                            self.device_picker_open = !self.device_picker_open;
                            if self.device_picker_open {
                                self.output_devices = enumerate_output_devices();
                            }
                        }
                    }

                    if let Some(err) = &self.device_switch_error {
                        ui.label(
                            RichText::new(err)
                                .size(10.5)
                                .color(Color32::from_rgb(245, 110, 100)),
                        );
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Stereo VU Meter + Brickwall Limiter LED
                    let (l_db, r_db, lim_on, gr_db) = snap
                        .map(|s| (s.peak_l_dbfs, s.peak_r_dbfs, s.limiter_active, s.limiter_gr_db))
                        .unwrap_or((-60.0, -60.0, false, 0.0));

                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let led_bg = if lim_on {
                                Color32::from_rgb(215, 65, 50)
                            } else {
                                Color32::from_rgb(30, 44, 38)
                            };
                            let led_fg = if lim_on {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(110, 150, 128)
                            };
                            Frame::new()
                                .fill(led_bg)
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    let txt = if lim_on {
                                        format!("LIM -1.5 dBFS (-{:.1} dB)", gr_db)
                                    } else {
                                        "LIM -1.5 dBFS OK".to_string()
                                    };
                                    ui.label(RichText::new(txt).monospace().size(10.5).color(led_fg))
                                        .on_hover_text("Hearing-safe 5 ms lookahead brickwall peak limiter capped at -1.5 dBFS.");
                                });
                        });
                        ui.add_space(4.0);
                        draw_vu_row(ui, "L", l_db);
                        ui.add_space(2.0);
                        draw_vu_row(ui, "R", r_db);
                    });
                });
            });
        });
    }

    fn draw_device_picker_window(&mut self, ctx: &egui::Context, snap: Option<&HudState>) {
        if !self.device_picker_open {
            return;
        }
        let mut open = self.device_picker_open;
        let mut chosen_action: Option<Option<OutputDeviceInfo>> = None;
        let mut do_refresh = false;

        let active_id = snap.map(|s| s.device_id.as_str()).unwrap_or("");
        let using_system_default =
            self.config.output_device_id.is_none() && self.config.output_device_name.is_none();

        egui::Window::new("Select Audio Output Device")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .default_height(430.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Search:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.device_search)
                            .hint_text("Type to filter (e.g. Sonar, Cable, Voicemeeter, Headset...)")
                            .desired_width(320.0),
                    );
                    if ui
                        .button("✕")
                        .on_hover_text("Clear the output device search filter.")
                        .clicked()
                    {
                        self.device_search.clear();
                    }
                    if ui
                        .button("↻ Refresh")
                        .on_hover_text("Rescan Windows playback devices to detect newly connected or powered-on hardware.")
                        .clicked()
                    {
                        do_refresh = true;
                    }
                });

                let needle = self.device_search.trim().to_ascii_lowercase();
                let filtered: Vec<&OutputDeviceInfo> = self
                    .output_devices
                    .iter()
                    .filter(|d| {
                        needle.is_empty() || d.name.to_ascii_lowercase().contains(&needle)
                    })
                    .collect();

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Showing {} of {} playback devices  •  Saved automatically to {}",
                            filtered.len(),
                            self.output_devices.len(),
                            CONFIG_FILENAME
                        ))
                        .size(11.0)
                        .color(Color32::from_rgb(132, 152, 168)),
                    );
                });
                ui.separator();

                // Pinned System Default option
                let sys_bg = if using_system_default {
                    Color32::from_rgb(24, 54, 38)
                } else {
                    Color32::from_rgb(22, 28, 35)
                };
                let sys_btn = egui::Button::new(
                    RichText::new(if using_system_default {
                        "✓ System Default (Follow Windows Default Output)"
                    } else {
                        "  System Default (Follow Windows Default Output)"
                    })
                    .strong()
                    .color(if using_system_default {
                        Color32::from_rgb(112, 238, 158)
                    } else {
                        Color32::from_rgb(215, 224, 232)
                    }),
                )
                .fill(sys_bg)
                .min_size(Vec2::new(ui.available_width(), 28.0));
                if ui
                    .add(sys_btn)
                    .on_hover_text("Always route audio to whatever playback device is currently set as Default in Windows.")
                    .clicked()
                {
                    chosen_action = Some(None);
                }

                ui.add_space(6.0);

                // Scrollable device list (handles 25+ virtual/hardware endpoints smoothly)
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(ui.available_height().max(180.0))
                    .show(ui, |ui| {
                        for dev in filtered {
                            let is_saved_selected = !using_system_default
                                && (self.config.output_device_id.as_deref()
                                    == Some(dev.id.as_str())
                                    || (!active_id.is_empty() && active_id == dev.id));
                            let is_live_active = !active_id.is_empty() && active_id == dev.id;

                            let fill = if is_saved_selected {
                                Color32::from_rgb(22, 52, 38)
                            } else if is_live_active {
                                Color32::from_rgb(26, 38, 48)
                            } else {
                                Color32::from_rgb(18, 24, 30)
                            };
                            let stroke = if is_saved_selected {
                                Stroke::new(1.0, Color32::from_rgb(76, 198, 126))
                            } else {
                                Stroke::new(1.0, Color32::from_rgb(36, 48, 60))
                            };

                            let resp = Frame::new()
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let prefix = if is_saved_selected { "✓ " } else { "" };
                                        let name_col = if is_saved_selected {
                                            Color32::from_rgb(112, 238, 158)
                                        } else {
                                            Color32::WHITE
                                        };
                                        ui.label(
                                            RichText::new(format!("{}{}", prefix, dev.name))
                                                .strong()
                                                .size(12.0)
                                                .color(name_col),
                                        );
                                        if dev.is_default {
                                            ui.label(
                                                RichText::new("[WIN DEFAULT]")
                                                    .monospace()
                                                    .size(10.0)
                                                    .color(Color32::from_rgb(120, 195, 235)),
                                            );
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{:.1} kHz · {}ch",
                                                        dev.sample_rate as f32 / 1000.0,
                                                        dev.channels
                                                    ))
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(Color32::from_rgb(136, 154, 170)),
                                                );
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_text(format!(
                                    "Switch live audio output to '{}' and save it persistently across restarts.",
                                    dev.name
                                ));

                            if resp.clicked() {
                                chosen_action = Some(Some(dev.clone()));
                            }
                            ui.add_space(3.0);
                        }
                    });
            });

        self.device_picker_open = open;
        if do_refresh {
            self.refresh_output_devices(false);
        }
        if let Some(pick) = chosen_action {
            self.select_output_device(pick);
            self.device_picker_open = false;
        }
    }

    fn draw_live_tab(&mut self, ui: &mut egui::Ui, snap: Option<&HudState>) {
        // If no manifest was found, display a clean, actionable setup card
        if let Some(err) = &self.startup_error {
            Frame::new()
                .fill(Color32::from_rgb(46, 24, 24))
                .stroke(Stroke::new(1.0, Color32::from_rgb(180, 72, 72)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("AUDIO PACK NOT LOADED")
                            .strong()
                            .color(Color32::from_rgb(255, 140, 128)),
                    );
                    ui.label(err);
                    ui.label(
                        RichText::new(
                            "Place a valid assets/manifest.json with clips/ and sfx/ next to tacnet-director.exe \
                             (see assets/manifest.example.json and README.md).",
                        )
                        .color(Color32::from_rgb(200, 210, 218)),
                    );
                });
            ui.add_space(8.0);
        }

        // Control Deck: Two columns (Left: Transport & Radio Mix, Right: Dedicated Ambience Bed)
        ui.columns(2, |cols| {
            // Left card: Transport & Radio Mix
            Frame::new()
                .fill(Color32::from_rgb(18, 24, 30))
                .stroke(Stroke::new(1.0, Color32::from_rgb(40, 52, 64)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(10))
                .show(&mut cols[0], |ui| {
                    ui.label(
                        RichText::new("NET TRANSPORT & RADIO MIX")
                            .strong()
                            .size(12.0)
                            .color(Color32::from_rgb(120, 200, 160)),
                    );
                    ui.add_space(6.0);

                    let paused = snap.map(|s| s.paused).unwrap_or(false);
                    ui.horizontal_wrapped(|ui| {
                        let play_label = if paused { "▶ Resume [Space]" } else { "⏸ Pause [Space]" };
                        if ui
                            .button(RichText::new(play_label).strong())
                            .on_hover_text("Pause or resume live radio and ambience audio output (Hotkey: Space).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.toggle_pause();
                            }
                        }
                        if ui
                            .button("⏭ Skip [N]")
                            .on_hover_text("Smoothly fade out and skip the currently playing radio clip, advancing to the next transmission (Hotkey: N).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::SkipClip);
                            }
                        }
                        if ui
                            .button("⬆ Escalate [E]")
                            .on_hover_text("Advance immediately to the next battle phase (1 -> 5), escalating net intensity and chatter type (Hotkey: E).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::EscalatePhase);
                            }
                        }
                        if ui
                            .button("📡 Freq Hop [F]")
                            .on_hover_text("Trigger a SINCGARS frequency-hop static sweep and cycle cleanly into a new tactical sector at Phase 1 (Hotkey: F).")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::TriggerFreqHop);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let live_phase = snap.map(|s| s.phase).unwrap_or_else(|| {
                            BattlePhase::from_number(self.config.start_phase)
                                .unwrap_or(BattlePhase::Screening)
                        });
                        let mut selected_p = live_phase.number();
                        ui.label("Phase:");
                        egui::ComboBox::from_id_salt("start_phase_combo")
                            .selected_text(live_phase.display_name())
                            .width(215.0)
                            .show_ui(ui, |ui| {
                                for p in BattlePhase::ALL {
                                    if ui
                                        .selectable_value(&mut selected_p, p.number(), p.display_name())
                                        .clicked()
                                    {
                                        self.config.start_phase = p.number();
                                        if let Some(sess) = &self.session {
                                            sess.controls.send(ControlCommand::SetPhase(p));
                                        }
                                        self.save_config();
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Shows the live currently playing battle phase (updates automatically as the theater escalates). Click to jump immediately to another phase.");

                        ui.add_space(8.0);
                        let mut eas = self.config.eas_enabled;
                        if ui
                            .checkbox(&mut eas, "EAS Alert (-6 dB)")
                            .on_hover_text("Enable or skip Emergency Alert System klaxon broadcasts (attenuated by -6 dB when enabled).")
                            .changed()
                        {
                            self.config.eas_enabled = eas;
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::SetEasEnabled(eas));
                            }
                            self.save_config();
                        }
                    });

                    ui.add_space(6.0);
                    const MIX_BOX_W: f32 = 84.0;
                    const MIX_SLIDER_W: f32 = 150.0;
                    egui::Grid::new("radio_mix_grid")
                        .num_columns(4)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            // Row 1: Radio Volume (0..150%)
                            ui.label("Radio Vol:");
                            let mut rv_pct = (self.config.radio_vol * 100.0).round() as f64;
                            let box_changed = numeric_input_box(
                                ui,
                                "radio_vol_input",
                                &mut rv_pct,
                                0.0..=150.0,
                                0,
                                "%",
                                MIX_BOX_W,
                                true,
                                "Click to type an exact Radio Volume percentage (0-150%) and press Enter.",
                            );
                            let mut rv_f32 = rv_pct as f32;
                            ui.spacing_mut().slider_width = MIX_SLIDER_W;
                            let sl_changed = ui
                                .add(
                                    egui::Slider::new(&mut rv_f32, 0.0..=150.0)
                                        .show_value(false)
                                        .step_by(1.0),
                                )
                                .on_hover_text("Drag to adjust master radio voice and RF noise volume (0%-150%). When Ratio Lock is ON, Ambience Bed volume scales proportionally.")
                                .changed();
                            ui.label("");
                            ui.end_row();

                            if box_changed || sl_changed {
                                let final_pct = if sl_changed { rv_f32 } else { rv_pct as f32 };
                                self.config.radio_vol = (final_pct / 100.0).clamp(0.0, 1.5);
                                if self.config.volume_ratio_lock {
                                    self.config.bed_vol = (self.config.radio_vol
                                        * self.config.bed_to_radio_ratio)
                                        .clamp(0.0, 1.0);
                                }
                                if let Some(sess) = &self.session {
                                    sess.controls.set_radio_vol(self.config.radio_vol);
                                    if self.config.volume_ratio_lock {
                                        sess.controls.set_bed_vol(self.config.bed_vol);
                                    }
                                }
                                self.save_config();
                            }

                            // Row 2: RF Receiver Noise Floor (-60..-25 dBFS) + Mute
                            ui.label("RF Noise:");
                            let mut rf_db = self.config.rf_noise_db.round() as f64;
                            let mut changed = false;
                            if self.config.rf_noise_muted {
                                ui.add_sized(
                                    Vec2::new(MIX_BOX_W, 20.0),
                                    egui::Label::new(
                                        RichText::new("MUTED")
                                            .monospace()
                                            .color(Color32::from_rgb(200, 140, 120)),
                                    ),
                                );
                            } else if numeric_input_box(
                                ui,
                                "rf_noise_input",
                                &mut rf_db,
                                -60.0..=-25.0,
                                0,
                                " dBFS",
                                MIX_BOX_W,
                                true,
                                "Click to type an exact RF receiver noise floor in dBFS (-60 to -25) and press Enter.",
                            ) {
                                changed = true;
                            }
                            let mut rf_f32 = rf_db as f32;
                            ui.spacing_mut().slider_width = MIX_SLIDER_W;
                            let sl_changed = ui
                                .add_enabled(
                                    !self.config.rf_noise_muted,
                                    egui::Slider::new(&mut rf_f32, -60.0..=-25.0)
                                        .show_value(false)
                                        .step_by(1.0),
                                )
                                .on_hover_text("Drag to adjust the continuous band-limited SINCGARS receiver hiss floor (-60 to -25 dBFS).")
                                .changed();
                            if sl_changed {
                                rf_db = rf_f32 as f64;
                                changed = true;
                            }
                            let mut muted = self.config.rf_noise_muted;
                            if ui
                                .checkbox(&mut muted, "Mute")
                                .on_hover_text("Mute the continuous RF receiver background hiss without affecting voice transmissions.")
                                .changed()
                            {
                                changed = true;
                            }
                            ui.end_row();

                            if changed {
                                self.config.rf_noise_db = (rf_db as f32).clamp(-60.0, -25.0);
                                self.config.rf_noise_muted = muted;
                                if let Some(sess) = &self.session {
                                    sess.controls.send(ControlCommand::SetRfNoise {
                                        db: self.config.rf_noise_db,
                                        muted,
                                    });
                                }
                                self.save_config();
                            }
                        });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let locked = self.config.volume_ratio_lock;
                        let lock_bg = if locked {
                            Color32::from_rgb(30, 96, 66)
                        } else {
                            Color32::from_rgb(32, 40, 50)
                        };
                        let lock_label = if locked {
                            format!(
                                "🔒 Ratio Locked ({:.0}%)",
                                self.config.bed_to_radio_ratio * 100.0
                            )
                        } else {
                            "🔓 Ratio Unlocked".to_string()
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(lock_label)
                                        .size(11.5)
                                        .color(Color32::WHITE),
                                )
                                .fill(lock_bg),
                            )
                            .on_hover_text("Lock the Ambience Bed volume proportionally to Radio Volume so adjusting Radio Volume keeps your exact background balance. Moving Bed Vol while locked updates the locked ratio.")
                            .clicked()
                        {
                            self.config.volume_ratio_lock = !self.config.volume_ratio_lock;
                            if self.config.volume_ratio_lock && self.config.radio_vol > 0.01 {
                                self.config.bed_to_radio_ratio =
                                    (self.config.bed_vol / self.config.radio_vol).clamp(0.0, 1.5);
                            }
                            self.save_config();
                        }

                        if ui
                            .button(RichText::new("↺ Reset Volumes").size(11.5))
                            .on_hover_text("Reset Radio Volume to 100%, RF Noise to -42 dBFS, set Ambience Bed to its analyzed optimal balance, and enable Ratio Lock.")
                            .clicked()
                        {
                            self.apply_optimal_volume_defaults();
                        }
                    });
                });

            // Right card: Dedicated Ambience Bed Panel
            Frame::new()
                .fill(Color32::from_rgb(18, 24, 30))
                .stroke(Stroke::new(1.0, Color32::from_rgb(40, 52, 64)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(10))
                .show(&mut cols[1], |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("AMBIENCE BED (CLICK-FREE 30ms RAMP)")
                                .strong()
                                .size(12.0)
                                .color(Color32::from_rgb(120, 200, 160)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let is_on = self.config.bed_enabled;
                            let btn_color = if is_on {
                                Color32::from_rgb(36, 132, 82)
                            } else {
                                Color32::from_rgb(76, 42, 42)
                            };
                            let btn_text = if is_on { "BED: ON  [B]" } else { "BED: OFF [B]" };
                            let btn = egui::Button::new(
                                RichText::new(btn_text).strong().color(Color32::WHITE),
                            )
                            .fill(btn_color)
                            .min_size(Vec2::new(108.0, 24.0));
                            if ui
                                .add(btn)
                                .on_hover_text("Toggle the background ambience loop ON or OFF with a smooth, click-free 30 ms fade (Hotkey: B).")
                                .clicked()
                            {
                                self.toggle_bed();
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Loop:");
                        let current_label = self.current_bed_label();
                        let mut newly_picked: Option<Option<String>> = None;
                        let combo_w = (ui.available_width() - 120.0).clamp(130.0, 235.0);
                        egui::ComboBox::from_id_salt("bed_selector_combo")
                            .selected_text(current_label)
                            .width(combo_w)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        self.config.selected_bed.is_none(),
                                        "None (Radio Only)",
                                    )
                                    .clicked()
                                {
                                    newly_picked = Some(None);
                                }
                                for opt in &self.beds {
                                    let sel = self.config.selected_bed.as_deref()
                                        == Some(opt.stored_path.as_str());
                                    if ui.selectable_label(sel, &opt.label).clicked() {
                                        newly_picked = Some(Some(opt.stored_path.clone()));
                                    }
                                }
                            })
                            .response
                            .on_hover_text("Select a seamless ambience loop detected in assets/beds/ or switch to Radio Only.");
                        if let Some(pick) = newly_picked {
                            self.apply_bed_selection(pick);
                        }

                        if ui
                            .button("Browse...")
                            .on_hover_text("Browse for any external .opus, .ogg, .flac, .wav, or .mp3 seamless loop and hot-swap it live without restarting playback.")
                            .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Audio Loops", &["opus", "ogg", "flac", "wav", "mp3"])
                                .pick_file()
                            {
                                let stored = to_portable_path(&self.base_dir, &path);
                                self.beds = scan_beds_dir(&self.base_dir, &self.assets_dir);
                                self.apply_bed_selection(Some(stored));
                                if !self.config.bed_enabled {
                                    self.toggle_bed();
                                }
                            }
                        }

                        if ui
                            .button("↻")
                            .on_hover_text("Rescan assets/beds/ to refresh the list of available ambience loop files.")
                            .clicked()
                        {
                            self.beds = scan_beds_dir(&self.base_dir, &self.assets_dir);
                        }
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Bed Vol:");
                        let mut bv_pct = (self.config.bed_vol * 100.0).round() as f64;
                        let box_changed = numeric_input_box(
                            ui,
                            "bed_vol_input",
                            &mut bv_pct,
                            0.0..=100.0,
                            0,
                            "%",
                            84.0,
                            true,
                            "Click to type an exact Ambience Bed volume percentage (0-100%) and press Enter.",
                        );
                        let mut bv_f32 = bv_pct as f32;
                        ui.spacing_mut().slider_width = 150.0;
                        let sl_changed = ui
                            .add(
                                egui::Slider::new(&mut bv_f32, 0.0..=100.0)
                                    .show_value(false)
                                    .step_by(1.0),
                            )
                            .on_hover_text("Drag to adjust the background ambience bed volume (0%-100%). When Ratio Lock is ON, adjusting this updates the locked bed-to-radio ratio.")
                            .changed();
                        if box_changed || sl_changed {
                            let final_pct = if sl_changed { bv_f32 } else { bv_pct as f32 };
                            self.config.bed_vol = (final_pct / 100.0).clamp(0.0, 1.0);
                            if self.config.volume_ratio_lock && self.config.radio_vol > 0.01 {
                                self.config.bed_to_radio_ratio =
                                    (self.config.bed_vol / self.config.radio_vol).clamp(0.0, 1.5);
                            }
                            if let Some(sess) = &self.session {
                                sess.controls.set_bed_vol(self.config.bed_vol);
                            }
                            self.save_config();
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let mut auto_an = self.config.auto_analyze_bed;
                        if ui
                            .checkbox(&mut auto_an, "Auto-Analyze")
                            .on_hover_text("Automatically analyze ambience loudness whenever you load or swap a background loop and apply an optimal bed-to-radio ratio.")
                            .changed()
                        {
                            self.config.auto_analyze_bed = auto_an;
                            self.save_config();
                            if auto_an && self.config.selected_bed.is_some() {
                                self.config.volume_ratio_lock = true;
                                self.trigger_bed_analysis(true);
                            }
                        }

                        let can_analyze =
                            self.config.selected_bed.is_some() && !self.bed_analyzing;
                        if ui
                            .add_enabled(
                                can_analyze,
                                egui::Button::new(RichText::new("⚡ Analyze").size(11.5)),
                            )
                            .on_hover_text("Analyze the current ambience loop's broadband and speech-band loudness, set Bed Volume to the optimal balance relative to radio voices, and lock the ratio.")
                            .clicked()
                        {
                            self.config.volume_ratio_lock = true;
                            self.trigger_bed_analysis(true);
                        }
                    });

                    if self.bed_analyzing {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new("Analyzing ambience loudness...")
                                .monospace()
                                .size(10.5)
                                .color(Color32::from_rgb(236, 196, 88)),
                        );
                    } else if let Some((_, a)) = &self.bed_analysis {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Analyzed ({:.0}s): RMS {:.1} · Speech {:.1} · Peak {:.1} dBFS → Opt {:.0}%",
                                    a.analyzed_s,
                                    a.rms_dbfs,
                                    a.speech_band_dbfs,
                                    a.peak_dbfs,
                                    a.optimal_bed_vol * 100.0
                                ))
                                .monospace()
                                .size(10.5)
                                .color(Color32::from_rgb(138, 176, 158)),
                            )
                            .wrap(),
                        );
                    } else if let Some(err) = &self.bed_analysis_error {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Analysis error: {}", err))
                                    .size(10.5)
                                    .color(Color32::from_rgb(240, 120, 100)),
                            )
                            .wrap(),
                        );
                    }

                    if let Some(err) = snap.and_then(|s| s.bed_error.as_deref()) {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(err)
                                .size(11.0)
                                .color(Color32::from_rgb(240, 120, 100)),
                        );
                    } else if self.beds.is_empty() && self.config.selected_bed.is_none() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Drop seamless .opus/.flac/.ogg loops into assets/beds/ or click Browse...")
                                .size(11.0)
                                .color(Color32::from_rgb(130, 146, 160)),
                        );
                    }
                });
        });

        ui.add_space(8.0);

        // Active Radio Threads Panel
        Frame::new()
            .fill(Color32::from_rgb(18, 24, 30))
            .stroke(Stroke::new(1.0, Color32::from_rgb(40, 52, 64)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("ACTIVE HALF-DUPLEX RADIO THREADS")
                        .strong()
                        .size(12.0)
                        .color(Color32::from_rgb(120, 200, 160)),
                );
                ui.add_space(4.0);
                ui.columns(3, |cols| {
                    for slot in 0..3 {
                        let thread_opt = snap.and_then(|s| s.active_threads.get(slot));
                        let (bg, border, state_txt, state_col) = match thread_opt {
                            Some(t) if t.is_transmitting => (
                                Color32::from_rgb(20, 42, 32),
                                Color32::from_rgb(76, 198, 126),
                                "[ACTIVE]",
                                Color32::from_rgb(106, 236, 154),
                            ),
                            Some(t) if t.waiting_interleave => (
                                Color32::from_rgb(36, 32, 20),
                                Color32::from_rgb(186, 148, 56),
                                "[HOLDING]",
                                Color32::from_rgb(236, 196, 88),
                            ),
                            Some(_) => (
                                Color32::from_rgb(22, 28, 36),
                                Color32::from_rgb(68, 86, 106),
                                "[QUEUED]",
                                Color32::from_rgb(156, 178, 200),
                            ),
                            None => (
                                Color32::from_rgb(15, 19, 24),
                                Color32::from_rgb(32, 42, 52),
                                "[IDLE]",
                                Color32::from_rgb(90, 104, 118),
                            ),
                        };

                        Frame::new()
                            .fill(bg)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(8, 6))
                            .show(&mut cols[slot], |ui| {
                                if let Some(t) = thread_opt {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(state_txt).strong().monospace().size(11.0).color(state_col));
                                        ui.label(
                                            RichText::new(&t.title)
                                                .strong()
                                                .size(12.0)
                                                .color(Color32::WHITE),
                                        );
                                    });
                                    let frac = (t.current_turn as f32) / (t.total_turns.max(1) as f32);
                                    ui.add_space(3.0);
                                    ui.add(
                                        egui::ProgressBar::new(frac)
                                            .desired_height(11.0)
                                            .text(format!("Turn {}/{}", t.current_turn, t.total_turns)),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(format!("{} Channel slot {} standing by", state_txt, slot + 1))
                                            .monospace()
                                            .size(11.0)
                                            .color(state_col),
                                    );
                                }
                            });
                    }
                });
            });

        ui.add_space(8.0);

        // Current Live Transmission Banner + Scrolling Live Comms Log
        Frame::new()
            .fill(Color32::from_rgb(14, 19, 24))
            .stroke(Stroke::new(1.0, Color32::from_rgb(40, 52, 64)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "LIVE COMMS LOG ({})",
                            self.cached_history.len()
                        ))
                        .strong()
                        .size(12.0)
                        .color(Color32::from_rgb(120, 200, 160)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("Clear")
                            .on_hover_text("Clear all displayed entries from the live comms transcript log.")
                            .clicked()
                        {
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::ClearHistory);
                            }
                        }
                        ui.checkbox(&mut self.auto_scroll, "Auto-scroll")
                            .on_hover_text("Automatically keep the comms log scrolled to the newest incoming transmission.");

                        let mut max_lines_f = self.config.log_max_lines as f64;
                        let mut auto_clear = self.config.log_auto_clear;
                        let mut log_cfg_changed = false;

                        if numeric_input_box(
                            ui,
                            "log_max_lines_input",
                            &mut max_lines_f,
                            10.0..=2000.0,
                            0,
                            " lines",
                            92.0,
                            auto_clear,
                            "Click to type the maximum transcript lines retained before oldest lines auto-clear (10-2000) and press Enter.",
                        ) {
                            log_cfg_changed = true;
                        }
                        if ui
                            .checkbox(&mut auto_clear, "Auto-clear")
                            .on_hover_text("Automatically trim oldest transcript lines past the line limit so running continuously for hours never lags or grows memory.")
                            .changed()
                        {
                            log_cfg_changed = true;
                        }
                        if log_cfg_changed {
                            self.config.log_auto_clear = auto_clear;
                            self.config.log_max_lines = (max_lines_f.round() as usize).clamp(10, 2000);
                            if let Some(sess) = &self.session {
                                sess.controls.send(ControlCommand::SetLogLimit {
                                    auto_clear: self.config.log_auto_clear,
                                    max_lines: self.config.log_max_lines,
                                });
                            }
                            self.save_config();
                        }
                    });
                });

                if let Some(st) = snap {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "NOW PLAYING: {}  |  NOW TX: <{}> ({})",
                                st.phase.display_name(),
                                st.current_speaker,
                                st.current_exchange
                            ))
                            .monospace()
                            .size(11.5)
                            .color(Color32::from_rgb(240, 212, 118)),
                        );
                    });
                }

                ui.separator();

                let scroll_height = ui.available_height().max(140.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(scroll_height)
                    .stick_to_bottom(self.auto_scroll)
                    .show(ui, |ui| {
                        for line in &self.cached_history {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("[{}]", fmt_hhmmss(line.timestamp_s)))
                                        .monospace()
                                        .size(12.0)
                                        .color(Color32::from_rgb(112, 134, 152)),
                                );
                                let spk_color = if line.is_system {
                                    Color32::from_rgb(240, 96, 96)
                                } else {
                                    Color32::from_rgb(106, 226, 152)
                                };
                                ui.label(
                                    RichText::new(format!("<{}>", line.speaker))
                                        .strong()
                                        .monospace()
                                        .size(12.0)
                                        .color(spk_color),
                                );
                                ui.label(
                                    RichText::new(&line.text)
                                        .size(12.5)
                                        .color(if line.is_system {
                                            Color32::from_rgb(248, 174, 150)
                                        } else {
                                            Color32::from_rgb(224, 232, 238)
                                        }),
                                );
                            });
                        }
                    });
            });
    }

    fn draw_export_tab(&mut self, ui: &mut egui::Ui) {
        Frame::new()
            .fill(Color32::from_rgb(18, 24, 30))
            .stroke(Stroke::new(1.0, Color32::from_rgb(40, 52, 64)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("OFFLINE SESSION EXPORTER (FASTER-THAN-REALTIME)")
                        .strong()
                        .size(14.0)
                        .color(Color32::from_rgb(106, 226, 152)),
                );
                ui.label(
                    RichText::new(
                        "Renders a unique, deterministic radio session using the exact live DSP, Ambience Bed, and -1.5 dBFS brickwall limiter.",
                    )
                    .color(Color32::from_rgb(156, 174, 188)),
                );
                ui.add_space(12.0);

                egui::Grid::new("export_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Duration (minutes):");
                        numeric_input_box(
                            ui,
                            "export_duration_input",
                            &mut self.export_minutes,
                            0.5..=240.0,
                            1,
                            " min",
                            92.0,
                            true,
                            "Click to type the offline export length in minutes (0.5-240) and press Enter.",
                        );
                        ui.end_row();

                        ui.label("PRNG Seed:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.export_seed_text)
                                    .desired_width(180.0),
                            );
                            if ui
                                .button("Randomize")
                                .on_hover_text("Generate a new random 64-bit PRNG seed so the exported session has a fresh randomized sequence.")
                                .clicked()
                            {
                                let mut rng = rand::rng();
                                self.export_seed_text = rng.random::<u64>().to_string();
                            }
                        });
                        ui.end_row();

                        ui.label("Starting Phase:");
                        egui::ComboBox::from_id_salt("export_phase_combo")
                            .selected_text(
                                BattlePhase::from_number(self.export_start_phase)
                                    .unwrap_or(BattlePhase::Screening)
                                    .display_name(),
                            )
                            .width(260.0)
                            .show_ui(ui, |ui| {
                                for p in BattlePhase::ALL {
                                    ui.selectable_value(
                                        &mut self.export_start_phase,
                                        p.number(),
                                        p.display_name(),
                                    );
                                }
                            })
                            .response
                            .on_hover_text("Choose which battle phase (1-5) the offline exported session begins in.");
                        ui.end_row();

                        ui.label("Output Format:");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.export_format,
                                ExportFormat::Flac,
                                "FLAC (Pure Rust, lossless)",
                            )
                            .on_hover_text("Export lossless 48 kHz 16-bit stereo FLAC natively in pure Rust with zero external dependencies.");
                            ui.radio_value(
                                &mut self.export_format,
                                ExportFormat::Opus,
                                "Opus 128k (mobile, via ffmpeg)",
                            )
                            .on_hover_text("Export compact 128 kbps VBR Opus audio ideal for mobile playback (requires ffmpeg in PATH).");
                        });
                        ui.end_row();

                        ui.label("Audio Options:");
                        let bed_lbl = self.current_bed_label();
                        ui.horizontal(|ui| {
                            let has_bed = self.config.selected_bed.is_some();
                            ui.add_enabled(
                                has_bed,
                                egui::Checkbox::new(
                                    &mut self.export_include_bed,
                                    format!("Include Ambience Bed ({})", bed_lbl),
                                ),
                            )
                            .on_hover_text("Mix the currently selected seamless ambience loop underneath the exported radio session.");
                            ui.checkbox(&mut self.export_eas_enabled, "Include EAS Alert Tone")
                                .on_hover_text("Include or skip Emergency Alert System klaxon broadcasts in the exported session.");
                        });
                        ui.end_row();

                        ui.label("Save Path:");
                        ui.horizontal(|ui| {
                            let mut path_str = self.export_out_path.to_string_lossy().to_string();
                            if ui
                                .add(egui::TextEdit::singleline(&mut path_str).desired_width(380.0))
                                .changed()
                            {
                                self.export_out_path = PathBuf::from(path_str);
                            }
                            if ui
                                .button("Save As...")
                                .on_hover_text("Choose the output folder and filename for the exported audio (a matching .transcript.txt is also created).")
                                .clicked()
                            {
                                let (label, ext) = match self.export_format {
                                    ExportFormat::Flac => ("FLAC Audio", "flac"),
                                    ExportFormat::Opus => ("Opus Audio", "opus"),
                                };
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter(label, &[ext])
                                    .set_file_name(format!(
                                        "tacnet_session_{}m.{}",
                                        self.export_minutes.round() as u32,
                                        ext
                                    ))
                                    .save_file()
                                {
                                    self.export_out_path = p;
                                }
                            }
                        });
                        ui.end_row();
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let can_start = !self.export_job.running && self.manifest.is_some();
                    if ui
                        .add_enabled(
                            can_start,
                            egui::Button::new(RichText::new("Render Session").strong())
                                .fill(Color32::from_rgb(36, 128, 78))
                                .min_size(Vec2::new(150.0, 30.0)),
                        )
                        .on_hover_text("Render the configured session faster-than-realtime on a background thread using the exact live DSP and -1.5 dBFS limiter.")
                        .clicked()
                    {
                        self.start_background_export();
                    }

                    if self.export_job.running {
                        if ui
                            .button("Cancel")
                            .on_hover_text("Abort the currently running offline export job.")
                            .clicked()
                        {
                            self.export_job.cancel_flag.store(true, Ordering::Relaxed);
                        }
                        let pm = self.export_job.progress_permille.load(Ordering::Relaxed);
                        let frac = (pm as f32) / 1000.0;
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(280.0)
                                .show_percentage(),
                        );
                    }
                });

                if let Some(err) = &self.export_job.last_error {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("Export failed: {}", err))
                            .color(Color32::from_rgb(245, 110, 100)),
                    );
                }

                if let Some(rep) = &self.export_job.last_report {
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(Color32::from_rgb(18, 38, 28))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(66, 168, 110)))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("EXPORT COMPLETE")
                                    .strong()
                                    .color(Color32::from_rgb(112, 238, 158)),
                            );
                            ui.label(format!("Audio file : {}", rep.out_path.display()));
                            ui.label(format!("Transcript : {}", rep.transcript_path.display()));
                            ui.label(format!(
                                "Metrics    : {:.1}s | {} transmissions | RMS {:.2} dBFS | Peak {:.2} dBFS",
                                rep.duration_s, rep.transmissions, rep.rms_dbfs, rep.peak_dbfs
                            ));
                        });
                }
            });
    }
}

impl eframe::App for TacnetApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_hotkeys(ctx);
        self.poll_bed_analysis();
        self.poll_export_job();

        // Keep VU meters, clocks, and transcript log updating smoothly at ~25 FPS
        ctx.request_repaint_after(Duration::from_millis(40));

        let snap = self.session.as_ref().and_then(|s| {
            s.hud_state.lock().ok().map(|g| {
                if g.history_version != self.cached_history_ver {
                    self.cached_history_ver = g.history_version;
                    self.cached_history = g.history.iter().cloned().collect();
                }
                g.clone_without_history()
            })
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.draw_header(ui, snap.as_ref());
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::LiveNet, "📻 LIVE NET")
                    .on_hover_text("Switch to the live real-time tactical radio net player, mixer, and scrolling comms log.");
                ui.selectable_value(&mut self.tab, ActiveTab::OfflineExport, "💾 OFFLINE EXPORT")
                    .on_hover_text("Switch to the faster-than-realtime offline renderer to export standalone FLAC or Opus audio sessions.");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("Config: {}", CONFIG_FILENAME))
                            .size(10.5)
                            .color(Color32::from_rgb(100, 118, 134)),
                    );
                });
            });
            ui.add_space(4.0);

            match self.tab {
                ActiveTab::LiveNet => self.draw_live_tab(ui, snap.as_ref()),
                ActiveTab::OfflineExport => self.draw_export_tab(ui),
            }
        });

        self.draw_device_picker_window(ctx, snap.as_ref());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_config();
        if let Some(sess) = &mut self.session {
            sess.shutdown();
        }
    }
}

fn draw_vu_row(ui: &mut egui::Ui, label: &str, dbfs: f32) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .monospace()
                .size(10.5)
                .color(Color32::from_rgb(150, 170, 185)),
        );
        let norm = ((dbfs + 48.0) / 48.0).clamp(0.0, 1.0);
        let desired = Vec2::new(128.0, 8.0);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 2.0, Color32::from_rgb(10, 14, 18));
        let fill_w = rect.width() * norm;
        if fill_w > 0.5 {
            let color = if dbfs > -3.0 {
                Color32::from_rgb(235, 76, 62)
            } else if dbfs > -10.0 {
                Color32::from_rgb(236, 190, 62)
            } else {
                Color32::from_rgb(66, 212, 128)
            };
            let fill_rect = egui::Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            painter.rect_filled(fill_rect, 2.0, color);
        }
        ui.label(
            RichText::new(format!("{:5.1}", dbfs.max(-60.0)))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(142, 160, 176)),
        );
    });
}

fn fmt_hhmmss(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars <= 3 {
        ".".repeat(max_chars)
    } else {
        let cut: String = s.chars().take(max_chars - 3).collect();
        format!("{}...", cut)
    }
}

fn parse_numeric_input(raw: &str, range: &std::ops::RangeInclusive<f64>) -> Option<f64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-' || *c == '+' || *c == '.')
        .collect();
    let v = cleaned.parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(v.clamp(*range.start(), *range.end()))
}

/// Click-to-type numeric box backed by `TextEdit::singleline` (shows standard text I-beam cursor
/// instead of horizontal drag arrows, selects all text on focus, and commits on Enter or blur).
#[allow(clippy::too_many_arguments)]
fn numeric_input_box(
    ui: &mut egui::Ui,
    id_salt: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    decimals: usize,
    suffix: &str,
    width: f32,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let id = ui.make_persistent_id(id_salt);
    let buf_id = id.with("edit_buf");

    let mut text = ui
        .memory(|m| m.data.get_temp::<String>(buf_id))
        .unwrap_or_else(|| format!("{:.*}{}", decimals, *value, suffix));

    let resp = ui
        .add_enabled_ui(enabled, |ui| {
            ui.add_sized(
                Vec2::new(width, 20.0),
                egui::TextEdit::singleline(&mut text)
                    .id(id)
                    .desired_width(width)
                    .horizontal_align(egui::Align::Center),
            )
        })
        .inner
        .on_hover_text(tooltip);

    if resp.gained_focus() {
        let bare = format!("{:.*}", decimals, *value);
        let char_len = bare.chars().count();
        ui.memory_mut(|m| m.data.insert_temp(buf_id, bare));
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(char_len),
            )));
            state.store(ui.ctx(), id);
        }
        return false;
    }

    let mut committed = false;
    if resp.has_focus() {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            ui.memory_mut(|m| m.data.remove::<String>(buf_id));
            resp.surrender_focus();
            return false;
        }
        ui.memory_mut(|m| m.data.insert_temp(buf_id, text.clone()));
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(parsed) = parse_numeric_input(&text, &range) {
                if (parsed - *value).abs() > 1e-6 {
                    *value = parsed;
                    committed = true;
                }
            }
            ui.memory_mut(|m| m.data.remove::<String>(buf_id));
            resp.surrender_focus();
            return committed;
        }
    } else if resp.lost_focus() {
        if let Some(parsed) = parse_numeric_input(&text, &range) {
            if (parsed - *value).abs() > 1e-6 {
                *value = parsed;
                committed = true;
            }
        }
        ui.memory_mut(|m| m.data.remove::<String>(buf_id));
    }

    committed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_numeric_input_handles_units_and_clamping() {
        assert_eq!(parse_numeric_input("75%", &(0.0..=150.0)), Some(75.0));
        assert_eq!(parse_numeric_input(" 220% ", &(0.0..=150.0)), Some(150.0));
        assert_eq!(parse_numeric_input("-45 dBFS", &(-60.0..=-25.0)), Some(-45.0));
        assert_eq!(parse_numeric_input("-10", &(-60.0..=-25.0)), Some(-25.0));
        assert_eq!(parse_numeric_input("250 lines", &(10.0..=2000.0)), Some(250.0));
        assert_eq!(parse_numeric_input("30.5 min", &(0.5..=240.0)), Some(30.5));
        assert_eq!(parse_numeric_input("not a number", &(0.0..=100.0)), None);
    }
}
