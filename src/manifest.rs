use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
pub enum BattlePhase {
    #[serde(rename = "1_screening")]
    Screening,
    #[serde(rename = "2_contact_roe")]
    ContactRoe,
    #[serde(rename = "3_heavy_support")]
    HeavySupport,
    #[serde(rename = "4_attrition_broken_arrow")]
    AttritionBrokenArrow,
    #[serde(rename = "5_evac_hammerdown")]
    EvacHammerdown,
}

impl BattlePhase {
    #[allow(dead_code)]
    pub const ALL: [BattlePhase; 5] = [
        BattlePhase::Screening,
        BattlePhase::ContactRoe,
        BattlePhase::HeavySupport,
        BattlePhase::AttritionBrokenArrow,
        BattlePhase::EvacHammerdown,
    ];

    pub fn index(self) -> usize {
        match self {
            BattlePhase::Screening => 0,
            BattlePhase::ContactRoe => 1,
            BattlePhase::HeavySupport => 2,
            BattlePhase::AttritionBrokenArrow => 3,
            BattlePhase::EvacHammerdown => 4,
        }
    }

    pub fn number(self) -> u8 {
        (self.index() + 1) as u8
    }

    pub fn from_number(n: u8) -> Option<Self> {
        match n {
            1 => Some(BattlePhase::Screening),
            2 => Some(BattlePhase::ContactRoe),
            3 => Some(BattlePhase::HeavySupport),
            4 => Some(BattlePhase::AttritionBrokenArrow),
            5 => Some(BattlePhase::EvacHammerdown),
            _ => None,
        }
    }

    pub fn prev(self) -> Option<Self> {
        match self {
            BattlePhase::Screening => None,
            BattlePhase::ContactRoe => Some(BattlePhase::Screening),
            BattlePhase::HeavySupport => Some(BattlePhase::ContactRoe),
            BattlePhase::AttritionBrokenArrow => Some(BattlePhase::HeavySupport),
            BattlePhase::EvacHammerdown => Some(BattlePhase::AttritionBrokenArrow),
        }
    }

    pub fn next(self) -> Option<Self> {
        match self {
            BattlePhase::Screening => Some(BattlePhase::ContactRoe),
            BattlePhase::ContactRoe => Some(BattlePhase::HeavySupport),
            BattlePhase::HeavySupport => Some(BattlePhase::AttritionBrokenArrow),
            BattlePhase::AttritionBrokenArrow => Some(BattlePhase::EvacHammerdown),
            BattlePhase::EvacHammerdown => None,
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            BattlePhase::Screening => "1_SCREENING",
            BattlePhase::ContactRoe => "2_CONTACT_ROE",
            BattlePhase::HeavySupport => "3_HEAVY_SUPPORT",
            BattlePhase::AttritionBrokenArrow => "4_ATTRITION_BROKEN_ARROW",
            BattlePhase::EvacHammerdown => "5_EVAC_HAMMERDOWN",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            BattlePhase::Screening => "Phase 1: Screening & Recon",
            BattlePhase::ContactRoe => "Phase 2: Contact & ROE",
            BattlePhase::HeavySupport => "Phase 3: Heavy Support (Arty / CAS)",
            BattlePhase::AttritionBrokenArrow => "Phase 4: Attrition & Broken Arrow",
            BattlePhase::EvacHammerdown => "Phase 5: Evac & Climax",
        }
    }

    /// Fraction of a full theater arc allocated to this phase (proportional to pool depth
    /// so smaller phases advance naturally without repeating before transitioning).
    pub fn arc_weight(self) -> f64 {
        match self {
            BattlePhase::Screening => 0.11,
            BattlePhase::ContactRoe => 0.24,
            BattlePhase::HeavySupport => 0.33,
            BattlePhase::AttritionBrokenArrow => 0.21,
            BattlePhase::EvacHammerdown => 0.11,
        }
    }

    /// Intensity multiplier for dead-air gaps (lower = faster/hotter net).
    pub fn gap_scale(self) -> f64 {
        match self {
            BattlePhase::Screening => 1.05,
            BattlePhase::ContactRoe => 0.95,
            BattlePhase::HeavySupport => 0.85,
            BattlePhase::AttritionBrokenArrow => 0.75,
            BattlePhase::EvacHammerdown => 0.70,
        }
    }

    /// Desired concurrent active exchange thread count range (min, max).
    pub fn target_threads(self) -> (usize, usize) {
        match self {
            BattlePhase::Screening => (1, 2),
            BattlePhase::ContactRoe => (2, 2),
            BattlePhase::HeavySupport => (2, 3),
            BattlePhase::AttritionBrokenArrow => (2, 3),
            BattlePhase::EvacHammerdown => (2, 3),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExchangeCategory {
    ReconSalute,
    RoeRequest,
    ContactAmbush,
    ArtilleryFireMission,
    #[serde(rename = "cas_9line")]
    Cas9line,
    CasTalkon,
    CasualtyCasevac,
    BrokenArrow,
    EvacCollapse,
    Hammerdown,
    FreqHop,
    AmbientCheckin,
}

impl ExchangeCategory {
    pub fn short_label(self) -> &'static str {
        match self {
            ExchangeCategory::ReconSalute => "SALUTE/RECON",
            ExchangeCategory::RoeRequest => "ROE AUTH",
            ExchangeCategory::ContactAmbush => "CONTACT",
            ExchangeCategory::ArtilleryFireMission => "FIRE MISSION",
            ExchangeCategory::Cas9line => "CAS 9-LINE",
            ExchangeCategory::CasTalkon => "CAS TALK-ON",
            ExchangeCategory::CasualtyCasevac => "CASEVAC",
            ExchangeCategory::BrokenArrow => "BROKEN ARROW",
            ExchangeCategory::EvacCollapse => "EVAC/RETREAT",
            ExchangeCategory::Hammerdown => "CLIMAX PROTOCOL",
            ExchangeCategory::FreqHop => "FREQ HOP",
            ExchangeCategory::AmbientCheckin => "NET CHECK-IN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SfxKind {
    PttOpen,
    SquelchTail,
    StaticBurst,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct SfxEntry {
    pub name: String,
    pub kind: SfxKind,
    pub path: String,
    pub duration_s: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Turn {
    pub turn_index: usize,
    pub clip_path: String,
    pub duration_s: f64,
    pub speaker_callsign: String,
    pub transcript: String,
    pub allow_interleave_after: bool,
    pub min_gap_ms: u32,
    pub max_gap_ms: u32,
}

impl Turn {
    pub fn is_eas_broadcast(&self) -> bool {
        self.speaker_callsign.eq_ignore_ascii_case("EAS BROADCAST")
    }

    pub fn is_countdown_mark(&self) -> bool {
        self.allow_interleave_after
            && self
                .transcript
                .to_ascii_lowercase()
                .contains("weapons release")
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Exchange {
    pub id: String,
    pub source_video: String,
    pub category: ExchangeCategory,
    pub phase: BattlePhase,
    pub primary_callsigns: Vec<String>,
    pub turns: Vec<Turn>,
    /// Precomputed normalized root unit families across primary_callsigns + every turn's
    /// speaker_callsign, excluding HQ/TOC exemptions (`overlord`, `goliath`).
    #[serde(skip)]
    pub collision_families: BTreeSet<String>,
}

impl Exchange {
    pub fn shares_callsign_family(&self, other: &Exchange) -> bool {
        self.collision_families
            .iter()
            .any(|f| other.collision_families.contains(f))
    }

    pub fn display_title(&self) -> String {
        let lead = self
            .primary_callsigns
            .first()
            .map(String::as_str)
            .unwrap_or(&self.id);
        format!("{} {}", lead, self.category.short_label())
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub sfx: Vec<SfxEntry>,
    pub exchanges: Vec<Exchange>,
    #[serde(skip)]
    pub assets_dir: PathBuf,
}

/// Normalize a tactical callsign string into its root unit family.
pub fn normalize_root_family(callsign: &str) -> Option<String> {
    let lower = callsign.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    let tokens: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ',' || c == '/')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }

    let first = tokens[0];
    if first == "sector" && tokens.len() >= 2 {
        return Some(format!("sector_{}", tokens[1]));
    }
    if first == "whiskey" && tokens.get(1) == Some(&"hotel") {
        return Some("whiskey_hotel".to_string());
    }
    if first == "war" && tokens.get(1) == Some(&"pig") {
        return Some("warpig".to_string());
    }

    if first.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        let cleaned: String = first
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }

    let num_token: String = first
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    if !num_token.is_empty() {
        return Some(num_token);
    }

    Some(first.to_string())
}

/// Headquarters / Tactical Operations Center callsigns exempted from collision blocking
/// so HQ can realistically coordinate multiple field units concurrently.
pub fn is_hq_exempt(root_family: &str) -> bool {
    matches!(root_family, "overlord" | "goliath" | "eas")
}

impl Manifest {
    pub fn load(assets_dir: &Path) -> Result<Self> {
        let manifest_path = assets_dir.join("manifest.json");
        Self::load_file(&manifest_path, assets_dir)
    }

    pub fn load_file(manifest_path: &Path, assets_dir: &Path) -> Result<Self> {
        let raw = fs::read_to_string(manifest_path)
            .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
        let mut manifest: Manifest = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse {}", manifest_path.display()))?;
        manifest.assets_dir = assets_dir.to_path_buf();
        manifest.validate_and_index()?;
        Ok(manifest)
    }

    pub fn validate_and_index(&mut self) -> Result<()> {
        if self.exchanges.is_empty() {
            bail!("Manifest contains zero exchanges");
        }
        if self.sample_rate != 48_000 {
            bail!(
                "Expected 48000 Hz asset manifest, found {} Hz",
                self.sample_rate
            );
        }

        for ex in &mut self.exchanges {
            if ex.turns.is_empty() {
                bail!("Exchange {} has no turns", ex.id);
            }
            let mut families = BTreeSet::new();
            for cs in &ex.primary_callsigns {
                if let Some(fam) = normalize_root_family(cs) {
                    if !is_hq_exempt(&fam) {
                        families.insert(fam);
                    }
                }
            }
            for (i, turn) in ex.turns.iter().enumerate() {
                if turn.turn_index != i {
                    bail!(
                        "Exchange {} has non-sequential turn_index {} at position {}",
                        ex.id,
                        turn.turn_index,
                        i
                    );
                }
                if let Some(fam) = normalize_root_family(&turn.speaker_callsign) {
                    if !is_hq_exempt(&fam) {
                        families.insert(fam);
                    }
                }
            }
            ex.collision_families = families;
        }
        Ok(())
    }

    pub fn clip_full_path(&self, rel: &str) -> PathBuf {
        self.assets_dir.join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_family_normalization_and_hq_exemptions() {
        assert_eq!(normalize_root_family("Grizzly Actual").as_deref(), Some("grizzly"));
        assert_eq!(normalize_root_family("Grizzly 2-2").as_deref(), Some("grizzly"));
        assert_eq!(normalize_root_family("Cujo 5-1").as_deref(), Some("cujo"));
        assert_eq!(normalize_root_family("Cujo 5-2").as_deref(), Some("cujo"));
        assert_eq!(normalize_root_family("Wolverine 3-2 Bravo").as_deref(), Some("wolverine"));
        assert_eq!(normalize_root_family("War Pig 2-1").as_deref(), Some("warpig"));
        assert_eq!(normalize_root_family("Overlord FAC").as_deref(), Some("overlord"));
        assert_eq!(normalize_root_family("Goliath").as_deref(), Some("goliath"));
        assert_eq!(normalize_root_family("2-1 Alpha").as_deref(), Some("2-1"));

        assert!(is_hq_exempt("overlord"));
        assert!(is_hq_exempt("goliath"));
        assert!(!is_hq_exempt("grizzly"));
        assert!(!is_hq_exempt("cujo"));
        assert!(!is_hq_exempt("warhammer"));
    }

    #[test]
    fn example_manifest_parses_and_validates() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let ex_path = dir.join("manifest.example.json");
        let m = Manifest::load_file(&ex_path, &dir).expect("manifest.example.json should load");
        assert_eq!(m.exchanges.len(), 2);
        assert!(m.exchanges[0].collision_families.contains("scout"));
        assert!(!m.exchanges[0].collision_families.contains("overlord"));
    }

    #[test]
    fn local_manifest_validates_if_present() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mp = dir.join("manifest.json");
        if !mp.exists() {
            return;
        }
        let m = Manifest::load(&dir).expect("local assets/manifest.json should load cleanly");
        assert!(!m.exchanges.is_empty());
        for ex in &m.exchanges {
            for t in &ex.turns {
                assert!(
                    m.clip_full_path(&t.clip_path).exists(),
                    "Missing clip {}",
                    t.clip_path
                );
                assert!(!t.transcript.trim().is_empty());
            }
        }
    }

    #[test]
    fn stress_decode_all_346_clips_and_sfx_if_present() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mp = dir.join("manifest.json");
        if !mp.exists() {
            return;
        }
        let m = Manifest::load(&dir).unwrap();
        let mut decoded_clips = 0usize;
        let mut decoded_sfx = 0usize;

        for ex in &m.exchanges {
            for t in &ex.turns {
                let p = m.clip_full_path(&t.clip_path);
                let samples = crate::dsp::decode_flac_mono(&p)
                    .unwrap_or_else(|e| panic!("Failed to decode {}: {}", t.clip_path, e));
                assert!(!samples.is_empty(), "Empty clip {}", t.clip_path);
                let mut sum_sq = 0.0_f64;
                let mut peak = 0.0_f32;
                for &s in &samples {
                    assert!(s.is_finite(), "Non-finite sample in {}", t.clip_path);
                    peak = peak.max(s.abs());
                    sum_sq += (s as f64) * (s as f64);
                }
                let rms_db = crate::dsp::lin_to_db((sum_sq / samples.len() as f64).sqrt() as f32);
                assert!(rms_db > -45.0, "Clip {} appears silent ({:.2} dBFS)", t.clip_path, rms_db);
                assert!(peak <= 1.001, "Clip {} exceeds 0 dBFS ({:.3})", t.clip_path, peak);
                let actual_s = samples.len() as f64 / 48_000.0;
                assert!(
                    (actual_s - t.duration_s).abs() <= 0.25,
                    "Duration mismatch in {}: manifest={:.2}s actual={:.2}s",
                    t.clip_path,
                    t.duration_s,
                    actual_s
                );
                decoded_clips += 1;
            }
        }

        for s in &m.sfx {
            let p = m.clip_full_path(&s.path);
            let samples = crate::dsp::decode_flac_mono(&p)
                .unwrap_or_else(|e| panic!("Failed to decode SFX {}: {}", s.path, e));
            assert!(!samples.is_empty());
            assert!(samples.iter().all(|x| x.is_finite()));
            decoded_sfx += 1;
        }

        println!(
            "Full FLAC stress decode passed: {} speech clips + {} SFX clips verified (0 corrupt, 0 silent, 0 NaN)",
            decoded_clips, decoded_sfx
        );
    }
}
