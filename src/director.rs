use crate::manifest::{BattlePhase, ExchangeCategory, Manifest};
use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct DirectorConfig {
    pub seed: u64,
    pub arc_minutes: f64,
    pub start_phase: BattlePhase,
    pub no_eas: bool,
}

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            arc_minutes: 25.0,
            start_phase: BattlePhase::Screening,
            no_eas: false,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ActiveThreadSnapshot {
    pub slot_id: usize,
    pub exchange_id: String,
    pub title: String,
    pub category: ExchangeCategory,
    pub current_turn: usize,
    pub total_turns: usize,
    pub is_transmitting: bool,
    pub waiting_interleave: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum ScheduledEvent {
    Transmit {
        sector: u32,
        phase: BattlePhase,
        thread_slot: usize,
        exchange_idx: usize,
        exchange_id: String,
        exchange_title: String,
        category: ExchangeCategory,
        turn_index: usize,
        total_turns: usize,
        clip_path: String,
        speaker_callsign: String,
        transcript: String,
        duration_s: f64,
        is_eas: bool,
        rf_profile: RfProfile,
        pre_gap_ms: u32,
        post_gap_ms: u32,
    },
    FreqHopSweep {
        new_sector: u32,
        sweep_ms: u32,
    },
}

/// Subtle per-exchange RF character (constant across all turns of a given exchange instance).
#[derive(Debug, Clone, Copy)]
pub struct RfProfile {
    pub hp_hz: f32,
    pub lp_hz: f32,
    pub gain_db: f32,
    pub pan: f32,
}

#[derive(Debug, Clone)]
struct ActiveThread {
    slot_id: usize,
    exchange_idx: usize,
    next_turn_idx: usize,
    holds_channel: bool,
    rf_profile: RfProfile,
    ready_at_s: f64,
    want_other_turns: usize,
    fallback_ready_at_s: f64,
}

pub struct Director {
    manifest: Manifest,
    cfg: DirectorConfig,
    rng: ChaCha8Rng,

    sector: u32,
    phase: BattlePhase,
    sim_time_s: f64,
    phase_start_s: f64,

    next_slot_id: usize,
    threads: Vec<ActiveThread>,
    phase_lru: [VecDeque<usize>; 5],
    last_exchange_idx: Option<usize>,

    climax_played_this_arc: bool,
    phase5_exchanges_started: usize,
    pending_freq_hop: bool,
    freq_hop_exchange_queued: bool,
}

impl Director {
    pub fn new(manifest: Manifest, cfg: DirectorConfig) -> Self {
        let rng = ChaCha8Rng::seed_from_u64(cfg.seed);
        Self {
            manifest,
            phase: cfg.start_phase,
            cfg,
            rng,
            sector: 1,
            sim_time_s: 0.0,
            phase_start_s: 0.0,
            next_slot_id: 1,
            threads: Vec::new(),
            phase_lru: Default::default(),
            last_exchange_idx: None,
            climax_played_this_arc: false,
            phase5_exchanges_started: 0,
            pending_freq_hop: false,
            freq_hop_exchange_queued: false,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    #[allow(dead_code)]
    pub fn sector(&self) -> u32 {
        self.sector
    }

    pub fn phase(&self) -> BattlePhase {
        self.phase
    }

    pub fn phase_progress(&self) -> f64 {
        let dur = self.phase_duration_s(self.phase);
        if dur <= 0.0 {
            1.0
        } else {
            ((self.sim_time_s - self.phase_start_s) / dur).clamp(0.0, 1.0)
        }
    }

    #[allow(dead_code)]
    pub fn sim_time_s(&self) -> f64 {
        self.sim_time_s
    }

    fn phase_duration_s(&self, phase: BattlePhase) -> f64 {
        (self.cfg.arc_minutes.max(1.0) * 60.0) * phase.arc_weight()
    }

    /// Live-toggle EAS alert broadcast filtering.
    pub fn set_no_eas(&mut self, no_eas: bool) {
        self.cfg.no_eas = no_eas;
    }

    /// Live jump to a specific battle phase (used by GUI start-phase selector).
    pub fn set_phase(&mut self, phase: BattlePhase) {
        self.phase = phase;
        self.phase_start_s = self.sim_time_s;
        self.pending_freq_hop = false;
        self.freq_hop_exchange_queued = false;
        if phase == BattlePhase::EvacHammerdown {
            self.phase5_exchanges_started = 0;
        }
    }

    /// Manually escalate to the next battle phase (or trigger freq hop from Phase 5).
    pub fn escalate_phase(&mut self) {
        if let Some(next_p) = self.phase.next() {
            self.set_phase(next_p);
        } else {
            self.trigger_freq_hop();
        }
    }

    /// Trigger a frequency hop bridge into a fresh sector back at Phase 1.
    pub fn trigger_freq_hop(&mut self) {
        self.pending_freq_hop = true;
    }

    pub fn active_thread_snapshots(&self, transmitting_slot: Option<usize>) -> Vec<ActiveThreadSnapshot> {
        self.threads
            .iter()
            .map(|t| {
                let ex = &self.manifest.exchanges[t.exchange_idx];
                ActiveThreadSnapshot {
                    slot_id: t.slot_id,
                    exchange_id: ex.id.clone(),
                    title: ex.display_title(),
                    category: ex.category,
                    current_turn: t.next_turn_idx.min(ex.turns.len()),
                    total_turns: ex.turns.len(),
                    is_transmitting: transmitting_slot == Some(t.slot_id),
                    waiting_interleave: !t.holds_channel && t.next_turn_idx > 0,
                }
            })
            .collect()
    }

    fn phase_pool(&self, phase: BattlePhase) -> Vec<usize> {
        self.manifest
            .exchanges
            .iter()
            .enumerate()
            .filter_map(|(idx, ex)| match phase {
                BattlePhase::EvacHammerdown => {
                    if ex.category == ExchangeCategory::Hammerdown {
                        None
                    } else if ex.phase == BattlePhase::EvacHammerdown {
                        Some(idx)
                    } else if ex.phase == BattlePhase::AttritionBrokenArrow
                        && matches!(
                            ex.category,
                            ExchangeCategory::BrokenArrow
                                | ExchangeCategory::EvacCollapse
                                | ExchangeCategory::CasualtyCasevac
                        )
                    {
                        Some(idx)
                    } else {
                        None
                    }
                }
                _ => {
                    if ex.phase == phase && ex.category != ExchangeCategory::Hammerdown {
                        Some(idx)
                    } else {
                        None
                    }
                }
            })
            .collect()
    }

    fn climax_exchange_idx(&self) -> Option<usize> {
        self.manifest
            .exchanges
            .iter()
            .position(|e| e.category == ExchangeCategory::Hammerdown)
    }

    fn freq_hop_pool(&self) -> Vec<usize> {
        self.manifest
            .exchanges
            .iter()
            .enumerate()
            .filter_map(|(idx, ex)| {
                if ex.category == ExchangeCategory::FreqHop {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    fn collides_with_active(&self, candidate_idx: usize) -> bool {
        let cand = &self.manifest.exchanges[candidate_idx];
        self.threads.iter().any(|t| {
            t.exchange_idx == candidate_idx
                || cand.shares_callsign_family(&self.manifest.exchanges[t.exchange_idx])
        })
    }

    fn make_rf_profile(&mut self) -> RfProfile {
        RfProfile {
            hp_hz: self.rng.random_range(260.0..340.0),
            lp_hz: self.rng.random_range(3050.0..3550.0),
            gain_db: self.rng.random_range(-1.5..1.5),
            pan: self.rng.random_range(-0.14..0.14),
        }
    }

    fn first_valid_turn_idx(&self, exchange_idx: usize) -> Option<usize> {
        let ex = &self.manifest.exchanges[exchange_idx];
        ex.turns
            .iter()
            .position(|t| !(self.cfg.no_eas && t.is_eas_broadcast()))
    }

    fn next_valid_turn_idx(&self, exchange_idx: usize, after: usize) -> Option<usize> {
        let ex = &self.manifest.exchanges[exchange_idx];
        ((after + 1)..ex.turns.len())
            .find(|&i| !(self.cfg.no_eas && ex.turns[i].is_eas_broadcast()))
    }

    fn record_lru(&mut self, phase: BattlePhase, ex_idx: usize, pool_len: usize) {
        let lru = &mut self.phase_lru[phase.index()];
        lru.retain(|&x| x != ex_idx);
        lru.push_back(ex_idx);
        let cooldown = ((pool_len as f64) * 0.75).floor() as usize;
        let max_keep = cooldown.min(pool_len.saturating_sub(1));
        while lru.len() > max_keep {
            lru.pop_front();
        }
        self.last_exchange_idx = Some(ex_idx);
    }

    fn spawn_thread_from_pool(&mut self, phase: BattlePhase) -> bool {
        let mut pool = self.phase_pool(phase);
        if pool.is_empty() {
            // For tiny custom/demo packs that don't populate all 5 phases, fall back to all non-climax exchanges.
            pool = self
                .manifest
                .exchanges
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    if e.category != ExchangeCategory::Hammerdown {
                        Some(i)
                    } else {
                        None
                    }
                })
                .collect();
        }
        if pool.is_empty() {
            return false;
        }
        let cooldown =
            (((pool.len() as f64) * 0.75).floor() as usize).min(pool.len().saturating_sub(1));
        let lru = &self.phase_lru[phase.index()];
        let blocked: Vec<usize> = lru.iter().rev().take(cooldown).copied().collect();

        let mut cands: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|&idx| {
                !self.collides_with_active(idx)
                    && !blocked.contains(&idx)
                    && self.last_exchange_idx != Some(idx)
            })
            .collect();

        if cands.is_empty() {
            cands = pool
                .iter()
                .copied()
                .filter(|&idx| {
                    !self.collides_with_active(idx) && self.last_exchange_idx != Some(idx)
                })
                .collect();
        }

        if cands.is_empty() {
            cands = pool
                .iter()
                .copied()
                .filter(|&idx| !self.collides_with_active(idx))
                .collect();
        }

        if cands.is_empty() {
            return false;
        }

        let chosen = cands[self.rng.random_range(0..cands.len())];
        let Some(first_turn) = self.first_valid_turn_idx(chosen) else {
            return false;
        };

        let slot = self.next_slot_id;
        self.next_slot_id += 1;
        let rf = self.make_rf_profile();
        self.threads.push(ActiveThread {
            slot_id: slot,
            exchange_idx: chosen,
            next_turn_idx: first_turn,
            holds_channel: false,
            rf_profile: rf,
            ready_at_s: self.sim_time_s,
            want_other_turns: 0,
            fallback_ready_at_s: self.sim_time_s,
        });
        self.record_lru(phase, chosen, pool.len());
        if phase == BattlePhase::EvacHammerdown {
            self.phase5_exchanges_started += 1;
        }
        true
    }

    fn maybe_spawn_climax(&mut self) -> bool {
        if self.phase != BattlePhase::EvacHammerdown || self.climax_played_this_arc {
            return false;
        }
        if self.phase5_exchanges_started == 0 && self.phase_progress() < 0.20 {
            return false;
        }
        let Some(hd_idx) = self.climax_exchange_idx() else {
            return false;
        };
        if self.collides_with_active(hd_idx) {
            return false;
        }
        let Some(first_turn) = self.first_valid_turn_idx(hd_idx) else {
            return false;
        };
        let slot = self.next_slot_id;
        self.next_slot_id += 1;
        let rf = self.make_rf_profile();
        self.threads.push(ActiveThread {
            slot_id: slot,
            exchange_idx: hd_idx,
            next_turn_idx: first_turn,
            holds_channel: false,
            rf_profile: rf,
            ready_at_s: self.sim_time_s,
            want_other_turns: 0,
            fallback_ready_at_s: self.sim_time_s,
        });
        self.climax_played_this_arc = true;
        true
    }

    fn has_active_climax(&self) -> bool {
        self.threads
            .iter()
            .any(|t| self.manifest.exchanges[t.exchange_idx].category == ExchangeCategory::Hammerdown)
    }

    fn check_phase_progression(&mut self) {
        if self.pending_freq_hop {
            return;
        }
        let elapsed = self.sim_time_s - self.phase_start_s;
        let target = self.phase_duration_s(self.phase);
        if elapsed >= target {
            if let Some(next_p) = self.phase.next() {
                self.phase = next_p;
                self.phase_start_s = self.sim_time_s;
                if next_p == BattlePhase::EvacHammerdown {
                    self.phase5_exchanges_started = 0;
                }
            } else if !self.has_active_climax() {
                self.pending_freq_hop = true;
            }
        }
    }

    fn maybe_replenish_threads(&mut self) {
        if self.pending_freq_hop {
            return;
        }
        let (min_t, max_t) = self.phase.target_threads();
        let climax_active = self.has_active_climax();

        if self.phase == BattlePhase::EvacHammerdown
            && !self.climax_played_this_arc
            && self.threads.len() < max_t
        {
            self.maybe_spawn_climax();
        }

        let desired_min = if climax_active { min_t.max(2) } else { min_t };

        while self.threads.len() < desired_min {
            if !self.spawn_thread_from_pool(self.phase) {
                break;
            }
        }

        if self.threads.len() < max_t && self.rng.random_bool(0.55) {
            self.spawn_thread_from_pool(self.phase);
        }
    }

    pub fn next_event(&mut self) -> ScheduledEvent {
        self.check_phase_progression();

        if self.pending_freq_hop {
            let locked = self.threads.iter().position(|t| t.holds_channel);
            if locked.is_none() {
                if !self.freq_hop_exchange_queued {
                    self.threads.clear();
                    let hops = self.freq_hop_pool();
                    if !hops.is_empty() {
                        let idx = hops[self.rng.random_range(0..hops.len())];
                        if let Some(first_t) = self.first_valid_turn_idx(idx) {
                            let slot = self.next_slot_id;
                            self.next_slot_id += 1;
                            let rf = self.make_rf_profile();
                            self.threads.push(ActiveThread {
                                slot_id: slot,
                                exchange_idx: idx,
                                next_turn_idx: first_t,
                                holds_channel: true,
                                rf_profile: rf,
                                ready_at_s: self.sim_time_s,
                                want_other_turns: 0,
                                fallback_ready_at_s: self.sim_time_s,
                            });
                            self.freq_hop_exchange_queued = true;
                        }
                    }
                }

                if self.threads.is_empty() {
                    self.pending_freq_hop = false;
                    self.freq_hop_exchange_queued = false;
                    self.sector += 1;
                    self.phase = BattlePhase::Screening;
                    self.phase_start_s = self.sim_time_s;
                    self.climax_played_this_arc = false;
                    self.phase5_exchanges_started = 0;
                    let sweep_ms = self.rng.random_range(1200..=2200);
                    self.sim_time_s += (sweep_ms as f64) / 1000.0;
                    return ScheduledEvent::FreqHopSweep {
                        new_sector: self.sector,
                        sweep_ms,
                    };
                }
            }
        }

        self.maybe_replenish_threads();
        if self.threads.is_empty() {
            if !self.spawn_thread_from_pool(self.phase) {
                self.spawn_thread_from_pool(BattlePhase::Screening);
            }
        }

        let chosen_pos = if let Some(pos) = self.threads.iter().position(|t| t.holds_channel) {
            pos
        } else {
            let non_waiting_others: Vec<usize> = self
                .threads
                .iter()
                .enumerate()
                .filter(|(_, t)| t.want_other_turns == 0 && t.ready_at_s <= self.sim_time_s + 0.001)
                .map(|(i, _)| i)
                .collect();

            if !non_waiting_others.is_empty() {
                let climax_wants_wait = self.threads.iter().any(|t| t.want_other_turns > 0);
                if climax_wants_wait {
                    let non_climax: Vec<usize> = non_waiting_others
                        .iter()
                        .copied()
                        .filter(|&i| {
                            self.manifest.exchanges[self.threads[i].exchange_idx].category
                                != ExchangeCategory::Hammerdown
                        })
                        .collect();
                    if !non_climax.is_empty() {
                        non_climax[self.rng.random_range(0..non_climax.len())]
                    } else {
                        non_waiting_others[self.rng.random_range(0..non_waiting_others.len())]
                    }
                } else {
                    non_waiting_others[self.rng.random_range(0..non_waiting_others.len())]
                }
            } else {
                self.threads
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        let ta = if a.want_other_turns > 0 {
                            a.fallback_ready_at_s
                        } else {
                            a.ready_at_s
                        };
                        let tb = if b.want_other_turns > 0 {
                            b.fallback_ready_at_s
                        } else {
                            b.ready_at_s
                        };
                        ta.total_cmp(&tb)
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            }
        };

        // If live EAS toggle was flipped off while an EAS turn was queued, advance past it cleanly
        if self.cfg.no_eas {
            let ex_idx = self.threads[chosen_pos].exchange_idx;
            let cur_t = self.threads[chosen_pos].next_turn_idx;
            if self.manifest.exchanges[ex_idx].turns[cur_t].is_eas_broadcast() {
                if let Some(next_i) = self.next_valid_turn_idx(ex_idx, cur_t) {
                    self.threads[chosen_pos].next_turn_idx = next_i;
                }
            }
        }

        let extra_fallback_gap_ms: u32 = {
            let t = &self.threads[chosen_pos];
            if t.want_other_turns > 0 && t.fallback_ready_at_s > self.sim_time_s {
                ((t.fallback_ready_at_s - self.sim_time_s) * 1000.0).round() as u32
            } else {
                0
            }
        };
        if extra_fallback_gap_ms > 0 {
            self.sim_time_s += (extra_fallback_gap_ms as f64) / 1000.0;
        }

        let (
            slot_id,
            ex_idx,
            turn_idx,
            rf_profile,
            ex_id,
            ex_title,
            category,
            total_turns,
            clip_path,
            speaker,
            transcript,
            duration_s,
            is_eas,
            allow_interleave,
            min_gap_ms,
            max_gap_ms,
            is_countdown_mark,
        ) = {
            let t = &self.threads[chosen_pos];
            let ex = &self.manifest.exchanges[t.exchange_idx];
            let turn = &ex.turns[t.next_turn_idx];
            (
                t.slot_id,
                t.exchange_idx,
                turn.turn_index,
                t.rf_profile,
                ex.id.clone(),
                ex.display_title(),
                ex.category,
                ex.turns.len(),
                turn.clip_path.clone(),
                turn.speaker_callsign.clone(),
                turn.transcript.clone(),
                turn.duration_s,
                turn.is_eas_broadcast(),
                turn.allow_interleave_after,
                turn.min_gap_ms,
                turn.max_gap_ms,
                ex.category == ExchangeCategory::Hammerdown && turn.is_countdown_mark(),
            )
        };

        if category != ExchangeCategory::Hammerdown {
            for other in &mut self.threads {
                if other.want_other_turns > 0 {
                    other.want_other_turns -= 1;
                }
            }
        }

        let lo = min_gap_ms.max(350);
        let hi = max_gap_ms.max(lo + 100);
        let raw_gap = self.rng.random_range(lo..=hi) as f64;
        let scaled_gap = (raw_gap * self.phase.gap_scale()).clamp(350.0, 4500.0) as u32;

        let mut post_gap_ms = scaled_gap;
        let next_valid = self.next_valid_turn_idx(ex_idx, turn_idx);

        self.sim_time_s += duration_s + (post_gap_ms as f64) / 1000.0;

        if let Some(next_i) = next_valid {
            let mut fallback_opt: Option<f64> = None;
            {
                let t = &mut self.threads[chosen_pos];
                t.next_turn_idx = next_i;
                t.holds_channel = !allow_interleave;
                t.ready_at_s = self.sim_time_s;
                t.want_other_turns = 0;
                t.fallback_ready_at_s = self.sim_time_s;

                if is_countdown_mark {
                    let want = self.rng.random_range(1..=2);
                    let fallback_s = self.rng.random_range(8.0..=15.0);
                    t.want_other_turns = want;
                    t.fallback_ready_at_s = self.sim_time_s + fallback_s;
                    t.holds_channel = false;
                    fallback_opt = Some(fallback_s);
                }
            }

            if let Some(fallback_s) = fallback_opt {
                if self.threads.len() < 2 {
                    if !self.spawn_thread_from_pool(BattlePhase::EvacHammerdown) {
                        post_gap_ms = (fallback_s * 1000.0).round() as u32;
                        let target_t = self.threads[chosen_pos].fallback_ready_at_s;
                        self.sim_time_s = target_t;
                        self.threads[chosen_pos].want_other_turns = 0;
                    }
                }
            }
        } else {
            self.threads.remove(chosen_pos);
        }

        ScheduledEvent::Transmit {
            sector: self.sector,
            phase: self.phase,
            thread_slot: slot_id,
            exchange_idx: ex_idx,
            exchange_id: ex_id,
            exchange_title: ex_title,
            category,
            turn_index: turn_idx,
            total_turns,
            clip_path,
            speaker_callsign: speaker,
            transcript,
            duration_s,
            is_eas,
            rf_profile,
            pre_gap_ms: extra_fallback_gap_ms,
            post_gap_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Exchange, Turn};
    use std::collections::{BTreeSet, HashMap};
    use std::path::PathBuf;

    fn mk_exchange(
        id: &str,
        phase: BattlePhase,
        category: ExchangeCategory,
        callsigns: &[&str],
        turns: Vec<(&str, &str, bool)>,
    ) -> Exchange {
        Exchange {
            id: id.to_string(),
            source_video: "synthetic".to_string(),
            category,
            phase,
            primary_callsigns: callsigns.iter().map(|s| s.to_string()).collect(),
            turns: turns
                .into_iter()
                .enumerate()
                .map(|(i, (spk, txt, inter))| Turn {
                    turn_index: i,
                    clip_path: format!("clips/{}_t{:02}.flac", id, i),
                    duration_s: 3.0,
                    speaker_callsign: spk.to_string(),
                    transcript: txt.to_string(),
                    allow_interleave_after: inter,
                    min_gap_ms: 450,
                    max_gap_ms: 950,
                })
                .collect(),
            collision_families: BTreeSet::new(),
        }
    }

    fn synthetic_manifest() -> Manifest {
        let mut m = Manifest {
            version: 1,
            sample_rate: 48_000,
            channels: 1,
            sfx: vec![],
            exchanges: vec![
                mk_exchange("p1_a", BattlePhase::Screening, ExchangeCategory::ReconSalute, &["Overlord", "Alpha 1-1"], vec![
                    ("Alpha 1-1", "Check in", false),
                    ("Overlord", "Copy", false),
                ]),
                mk_exchange("p1_b", BattlePhase::Screening, ExchangeCategory::AmbientCheckin, &["Overlord", "Bravo 2-1"], vec![
                    ("Bravo 2-1", "Radio check", true),
                    ("Overlord", "Loud and clear", false),
                ]),
                mk_exchange("p1_hop", BattlePhase::Screening, ExchangeCategory::FreqHop, &["Net Control"], vec![
                    ("Net Control", "Rolling freqs", false),
                ]),
                mk_exchange("p2_a", BattlePhase::ContactRoe, ExchangeCategory::RoeRequest, &["Goliath", "Charlie 3-1"], vec![
                    ("Charlie 3-1", "Request ROE", true),
                    ("Goliath", "Cleared", false),
                ]),
                mk_exchange("p2_b", BattlePhase::ContactRoe, ExchangeCategory::ContactAmbush, &["Delta 4-1"], vec![
                    ("Delta 4-1", "Contact left", false),
                    ("Delta 4-2", "Suppressing", false),
                ]),
                mk_exchange("p3_a", BattlePhase::HeavySupport, ExchangeCategory::ArtilleryFireMission, &["Anvil", "Echo 5-1"], vec![
                    ("Echo 5-1", "Fire mission", false),
                    ("Anvil", "Shot over", true),
                    ("Anvil", "Splash over", false),
                ]),
                mk_exchange("p3_b", BattlePhase::HeavySupport, ExchangeCategory::Cas9line, &["Overlord", "Falcon 6-1"], vec![
                    ("Falcon 6-1", "Checking in", true),
                    ("Overlord", "Push IP", false),
                ]),
                mk_exchange("p4_a", BattlePhase::AttritionBrokenArrow, ExchangeCategory::BrokenArrow, &["Hotel 7-1"], vec![
                    ("Hotel 7-1", "Broken Arrow", true),
                    ("Overlord", "Copy Broken Arrow", false),
                ]),
                mk_exchange("p4_b", BattlePhase::AttritionBrokenArrow, ExchangeCategory::CasualtyCasevac, &["India 8-1"], vec![
                    ("India 8-1", "Request CASEVAC", false),
                    ("Goliath", "Negative CASEVAC", false),
                ]),
                mk_exchange("p5_a", BattlePhase::EvacHammerdown, ExchangeCategory::EvacCollapse, &["Juliet 9-1"], vec![
                    ("Juliet 9-1", "Pulling out", true),
                    ("Juliet 9-2", "Moving", false),
                ]),
                mk_exchange("p5_climax", BattlePhase::EvacHammerdown, ExchangeCategory::Hammerdown, &["Eagle 5-1", "Overlord"], vec![
                    ("EAS BROADCAST", "[ALERT TONES]", false),
                    ("Eagle 5-1", "Protocol active", false),
                    ("Eagle 5-1", "Two minutes to weapons release.", true),
                    ("Eagle 5-1", "90 seconds to weapons release.", true),
                    ("Eagle 5-1", "One minute to weapons release.", true),
                    ("Eagle 5-1", "30 seconds to weapons release.", true),
                    ("Eagle 5-1", "Aborting mission.", false),
                ]),
            ],
            assets_dir: PathBuf::from("assets"),
        };
        m.validate_and_index().unwrap();
        m
    }

    #[test]
    fn zero_causal_inversions_and_zero_callsign_collisions_across_arcs() {
        let manifest = synthetic_manifest();
        let mut dir = Director::new(
            manifest.clone(),
            DirectorConfig {
                seed: 42,
                arc_minutes: 2.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
        );

        let mut last_turn_per_slot: HashMap<usize, (usize, usize)> = HashMap::new();
        let mut saw_freq_hop = false;
        let mut saw_climax = false;

        for _ in 0..400 {
            let ev = dir.next_event();

            for i in 0..dir.threads.len() {
                for j in (i + 1)..dir.threads.len() {
                    let a = &manifest.exchanges[dir.threads[i].exchange_idx];
                    let b = &manifest.exchanges[dir.threads[j].exchange_idx];
                    assert!(
                        !a.shares_callsign_family(b),
                        "Callsign family collision between {} and {}",
                        a.id,
                        b.id
                    );
                }
            }

            match ev {
                ScheduledEvent::Transmit {
                    thread_slot,
                    exchange_idx,
                    category,
                    turn_index,
                    total_turns,
                    ..
                } => {
                    if category == ExchangeCategory::Hammerdown {
                        saw_climax = true;
                    }
                    if let Some(&(prev_ex, prev_t)) = last_turn_per_slot.get(&thread_slot) {
                        assert_eq!(prev_ex, exchange_idx);
                        assert!(turn_index > prev_t);
                    } else {
                        assert_eq!(turn_index, 0);
                    }
                    if turn_index + 1 == total_turns {
                        last_turn_per_slot.remove(&thread_slot);
                    } else {
                        last_turn_per_slot.insert(thread_slot, (exchange_idx, turn_index));
                    }
                }
                ScheduledEvent::FreqHopSweep { new_sector, .. } => {
                    assert!(new_sector >= 2);
                    saw_freq_hop = true;
                }
            }
        }

        assert!(saw_freq_hop);
        assert!(saw_climax);
    }

    #[test]
    fn no_eas_skips_eas_broadcast_and_climax_interleaves_countdown() {
        let manifest = synthetic_manifest();
        let mut dir = Director::new(
            manifest,
            DirectorConfig {
                seed: 1337,
                arc_minutes: 5.0,
                start_phase: BattlePhase::EvacHammerdown,
                no_eas: true,
            },
        );

        let mut saw_climax = false;
        let mut marks = Vec::new();
        let mut other_turns = 0usize;
        let mut counting = false;
        let mut between = Vec::new();

        for _ in 0..80 {
            if let ScheduledEvent::Transmit {
                category,
                turn_index,
                is_eas,
                ..
            } = dir.next_event()
            {
                assert!(!is_eas);
                if category == ExchangeCategory::Hammerdown {
                    saw_climax = true;
                    if matches!(turn_index, 2 | 3 | 4 | 5) {
                        if counting {
                            between.push(other_turns);
                        }
                        marks.push(turn_index);
                        other_turns = 0;
                        counting = true;
                    } else if turn_index > 5 {
                        counting = false;
                    }
                } else if counting {
                    other_turns += 1;
                }
            }
        }

        assert!(saw_climax);
        assert_eq!(marks, vec![2, 3, 4, 5]);
        assert!(between.iter().all(|&n| n >= 1));
    }

    #[test]
    fn deterministic_with_same_seed() {
        let m1 = synthetic_manifest();
        let m2 = m1.clone();
        let mut d1 = Director::new(
            m1,
            DirectorConfig {
                seed: 99999,
                arc_minutes: 10.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
        );
        let mut d2 = Director::new(
            m2,
            DirectorConfig {
                seed: 99999,
                arc_minutes: 10.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
        );
        for _ in 0..60 {
            assert_eq!(format!("{:?}", d1.next_event()), format!("{:?}", d2.next_event()));
        }
    }
}
