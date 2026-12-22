use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILENAME: &str = "tacnet_config.json";
const BED_EXTENSIONS: &[&str] = &["opus", "ogg", "flac", "wav", "mp3"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TacnetConfig {
    pub radio_vol: f32,
    pub bed_vol: f32,
    pub bed_enabled: bool,
    /// Relative path (e.g. "assets/beds/loop.opus") when inside app dir, or absolute for external browse.
    pub selected_bed: Option<String>,
    pub rf_noise_db: f32,
    pub rf_noise_muted: bool,
    pub eas_enabled: bool,
    pub start_phase: u8,
    pub arc_minutes: f64,
    /// Stable WASAPI/CPAL output device ID (None = System Default).
    pub output_device_id: Option<String>,
    /// Human-readable output device name fallback if OS re-enumerates endpoint IDs.
    pub output_device_name: Option<String>,
    /// Keep Ambience Bed volume locked proportionally to Radio Volume.
    pub volume_ratio_lock: bool,
    /// Locked ratio `bed_vol / radio_vol` applied whenever Radio Volume moves while locked.
    pub bed_to_radio_ratio: f32,
    /// Automatically analyze ambience loudness when loading/swapping a bed loop.
    pub auto_analyze_bed: bool,
    /// Automatically trim oldest live comms transcript lines after `log_max_lines`.
    pub log_auto_clear: bool,
    /// Maximum number of lines retained in the live comms transcript log (10..=2000).
    pub log_max_lines: usize,
}

impl Default for TacnetConfig {
    fn default() -> Self {
        Self {
            radio_vol: 1.0,
            bed_vol: 0.30,
            bed_enabled: true,
            selected_bed: None,
            rf_noise_db: -42.0,
            rf_noise_muted: false,
            eas_enabled: true,
            start_phase: 1,
            arc_minutes: 25.0,
            output_device_id: None,
            output_device_name: None,
            volume_ratio_lock: true,
            bed_to_radio_ratio: 0.30,
            auto_analyze_bed: true,
            log_auto_clear: true,
            log_max_lines: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedOption {
    /// Stored config value (portable relative path like "assets/beds/foo.opus" if under base_dir).
    pub stored_path: String,
    /// Resolved full path on disk for opening.
    pub full_path: PathBuf,
    /// Clean human-readable display name.
    pub label: String,
}

/// Convert a filename stem like `Ambient_Loop_01.opus` into `Ambient Loop 01`.
pub fn format_bed_label(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Ambience Loop");
    let cleaned = stem.replace(['_', '-'], " ");
    let collapsed: Vec<&str> = cleaned.split_whitespace().collect();
    if collapsed.is_empty() {
        "Ambience Loop".to_string()
    } else {
        collapsed.join(" ")
    }
}

/// Determine the portable base directory (executable's folder, falling back to CWD).
pub fn resolve_app_base_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("assets").exists() || dir.join(CONFIG_FILENAME).exists() {
                return dir.to_path_buf();
            }
            // Cargo `target/debug` or `target/release` layout -> project root
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                if root.join("assets").exists() || root.join(CONFIG_FILENAME).exists() {
                    return root.to_path_buf();
                }
            }
            // Fallback to exe directory for standalone unzipped portable folder
            if !dir.ends_with("debug") && !dir.ends_with("release") && !dir.ends_with("deps") {
                return dir.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve `assets/` relative to executable directory first, then CWD, then target/* ancestor.
pub fn resolve_assets_dir(cli_path: &Path) -> PathBuf {
    if cli_path.is_absolute() && cli_path.exists() {
        return cli_path.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join(cli_path);
            if beside.join("manifest.json").exists() || beside.join("beds").exists() {
                return beside;
            }
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let from_root = root.join(cli_path);
                if from_root.join("manifest.json").exists() || from_root.join("beds").exists() {
                    return from_root;
                }
            }
        }
    }
    if cli_path.exists() {
        return cli_path.to_path_buf();
    }
    resolve_app_base_dir().join(cli_path)
}

/// Convert a full path into a portable forward-slash relative path if inside `base_dir`.
pub fn to_portable_path(base_dir: &Path, full_path: &Path) -> String {
    if let Ok(rel) = full_path.strip_prefix(base_dir) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if let (Ok(c_base), Ok(c_full)) = (fs::canonicalize(base_dir), fs::canonicalize(full_path)) {
        if let Ok(rel) = c_full.strip_prefix(&c_base) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    full_path.to_string_lossy().to_string()
}

/// Resolve a stored config bed path (relative to `base_dir` or absolute).
pub fn resolve_bed_path(base_dir: &Path, stored: &str) -> PathBuf {
    let p = PathBuf::from(stored);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

/// Scan `assets/beds/` for supported audio loops (`.opus`, `.ogg`, `.flac`, `.wav`, `.mp3`).
pub fn scan_beds_dir(base_dir: &Path, assets_dir: &Path) -> Vec<BedOption> {
    let beds_dir = assets_dir.join("beds");
    let mut results = Vec::new();
    let Ok(entries) = fs::read_dir(&beds_dir) else {
        return results;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_supported = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| BED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false);
        if !is_supported {
            continue;
        }
        let stored_path = to_portable_path(base_dir, &path);
        let label = format_bed_label(&path);
        results.push(BedOption {
            stored_path,
            full_path: path,
            label,
        });
    }

    results.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    results
}

impl TacnetConfig {
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<TacnetConfig>(&raw)
                .map(|c| c.sanitized())
                .unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let clean = self.clone().sanitized();
        let json = serde_json::to_string_pretty(&clean)?;
        let tmp_path = path.with_extension("json.tmp");
        if fs::write(&tmp_path, &json).is_ok() {
            if fs::rename(&tmp_path, path).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(&tmp_path);
        }
        fs::write(path, json)
            .with_context(|| format!("Failed to save config to {}", path.display()))?;
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        if !self.radio_vol.is_finite() {
            self.radio_vol = 1.0;
        }
        if !self.bed_vol.is_finite() {
            self.bed_vol = 0.30;
        }
        if !self.rf_noise_db.is_finite() {
            self.rf_noise_db = -42.0;
        }
        if !self.arc_minutes.is_finite() {
            self.arc_minutes = 25.0;
        }
        if !self.bed_to_radio_ratio.is_finite() {
            self.bed_to_radio_ratio = 0.30;
        }
        self.radio_vol = self.radio_vol.clamp(0.0, 1.5);
        self.bed_vol = self.bed_vol.clamp(0.0, 1.0);
        self.rf_noise_db = self.rf_noise_db.clamp(-60.0, -25.0);
        self.start_phase = self.start_phase.clamp(1, 5);
        self.arc_minutes = self.arc_minutes.clamp(1.0, 240.0);
        self.bed_to_radio_ratio = self.bed_to_radio_ratio.clamp(0.0, 1.5);
        self.log_max_lines = self.log_max_lines.clamp(10, 2000);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_portable_paths() {
        let tmp = std::env::temp_dir().join("tacnet_director_cfg_test");
        let _ = fs::remove_dir_all(&tmp);
        let beds_dir = tmp.join("assets").join("beds");
        fs::create_dir_all(&beds_dir).unwrap();
        let sample_bed = beds_dir.join("Urban_Ambience_Loop.opus");
        fs::write(&sample_bed, b"dummy").unwrap();

        let scanned = scan_beds_dir(&tmp, &tmp.join("assets"));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].stored_path, "assets/beds/Urban_Ambience_Loop.opus");
        assert_eq!(scanned[0].label, "Urban Ambience Loop");

        let cfg = TacnetConfig {
            radio_vol: 1.15,
            bed_vol: 0.42,
            bed_enabled: false,
            selected_bed: Some(scanned[0].stored_path.clone()),
            rf_noise_db: -46.0,
            rf_noise_muted: true,
            eas_enabled: false,
            start_phase: 3,
            arc_minutes: 30.0,
            output_device_id: Some("wasapi:{0.0.0.00000000}.{test-guid}".to_string()),
            output_device_name: Some("Virtual Audio Output".to_string()),
            volume_ratio_lock: true,
            bed_to_radio_ratio: 0.365,
            auto_analyze_bed: true,
            log_auto_clear: true,
            log_max_lines: 120,
        };
        let cfg_path = tmp.join(CONFIG_FILENAME);
        cfg.save_to(&cfg_path).unwrap();
        let loaded = TacnetConfig::load_from(&cfg_path);
        assert_eq!(loaded, cfg);

        let resolved = resolve_bed_path(&tmp, loaded.selected_bed.as_deref().unwrap());
        assert!(resolved.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn config_handles_nan_infinity_corrupt_json_and_legacy_files() {
        let dirty = TacnetConfig {
            radio_vol: f32::NAN,
            bed_vol: f32::INFINITY,
            bed_enabled: true,
            selected_bed: None,
            rf_noise_db: f32::NEG_INFINITY,
            rf_noise_muted: false,
            eas_enabled: true,
            start_phase: 99,
            arc_minutes: f64::NAN,
            output_device_id: None,
            output_device_name: None,
            volume_ratio_lock: true,
            bed_to_radio_ratio: f32::NAN,
            auto_analyze_bed: true,
            log_auto_clear: true,
            log_max_lines: 0,
        }
        .sanitized();

        assert!(dirty.radio_vol.is_finite() && (0.0..=1.5).contains(&dirty.radio_vol));
        assert!(dirty.bed_vol.is_finite() && (0.0..=1.0).contains(&dirty.bed_vol));
        assert!(dirty.rf_noise_db.is_finite() && (-60.0..=-25.0).contains(&dirty.rf_noise_db));
        assert!(dirty.arc_minutes.is_finite() && (1.0..=240.0).contains(&dirty.arc_minutes));
        assert!(dirty.bed_to_radio_ratio.is_finite() && (0.0..=1.5).contains(&dirty.bed_to_radio_ratio));
        assert_eq!(dirty.start_phase, 5);
        assert_eq!(dirty.log_max_lines, 10);

        // Corrupt JSON falls back cleanly to defaults
        let tmp = std::env::temp_dir().join("tacnet_corrupt_cfg_test.json");
        fs::write(&tmp, "{not valid json!!!").unwrap();
        let fallback = TacnetConfig::load_from(&tmp);
        assert_eq!(fallback, TacnetConfig::default());

        // Legacy partial JSON preserves existing fields and fills new defaults
        fs::write(&tmp, r#"{"radio_vol": 0.65, "bed_vol": 0.20}"#).unwrap();
        let legacy = TacnetConfig::load_from(&tmp);
        assert!((legacy.radio_vol - 0.65).abs() < 1e-6);
        assert!((legacy.bed_vol - 0.20).abs() < 1e-6);
        assert!(legacy.volume_ratio_lock);
        assert!(legacy.log_auto_clear);
        assert_eq!(legacy.log_max_lines, 150);

        let _ = fs::remove_file(&tmp);
    }
}
