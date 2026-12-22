use crate::manifest::{BattlePhase, ExchangeCategory, Manifest};
use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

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
    /// Global monotonic start counter across all phases & sectors (prevents cross-phase repeats).
    global_play_seq: u64,
    /// Last global sequence index when each exchange started (`None` = never played yet).
    last_played_seq: Vec<Option<u64>>,
    /// Simulated timestamp (seconds) when each exchange last started.
    last_played_time_s: Vec<f64>,
    /// Total play count per exchange across the entire session (fair shuffle-bag guarantee).
    play_counts: Vec<u32>,
    last_exchange_idx: Option<usize>,

    climax_played_this_arc: bool,
    phase5_exchanges_started: usize,
    pending_freq_hop: bool,
    freq_hop_exchange_queued: bool,
}

impl Director {
    pub fn new(manifest: Manifest, cfg: DirectorConfig) -> Self {
        let rng = ChaCha8Rng::seed_from_u64(cfg.seed);
        let n_ex = manifest.exchanges.len();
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
            global_play_seq: 0,
            last_played_seq: vec![None; n_ex],
            last_played_time_s: vec![-1e9; n_ex],
            play_counts: vec![0; n_ex],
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
            .filter_map(|(idx, ex)| {
                if ex.category == ExchangeCategory::Hammerdown
                    || ex.category == ExchangeCategory::FreqHop
                {
                    return None;
                }
                match phase {
                    BattlePhase::EvacHammerdown => {
                        if ex.phase == BattlePhase::EvacHammerdown {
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
                        if ex.phase == phase {
                            Some(idx)
                        } else {
                            None
                        }
                    }
                }
            })
            .collect()
    }

    /// Adjacent-phase spillover pool (`phase - 1` and `phase + 1`, excluding climax & freq_hop)
    /// so smaller phases stay organically varied instead of looping a tiny handful of clips.
    fn adjacent_pool(&self, phase: BattlePhase) -> Vec<usize> {
        let prev = phase.prev();
        let next = phase.next();
        self.manifest
            .exchanges
            .iter()
            .enumerate()
            .filter_map(|(idx, ex)| {
                if ex.category == ExchangeCategory::Hammerdown
                    || ex.category == ExchangeCategory::FreqHop
                {
                    return None;
                }
                if ex.phase == phase {
                    return None;
                }
                if prev == Some(ex.phase) || next == Some(ex.phase) {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    fn all_regular_pool(&self) -> Vec<usize> {
        self.manifest
            .exchanges
            .iter()
            .enumerate()
            .filter_map(|(idx, ex)| {
                if ex.category != ExchangeCategory::Hammerdown
                    && ex.category != ExchangeCategory::FreqHop
                {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    fn is_globally_on_cooldown(&self, ex_idx: usize, total_regular: usize) -> bool {
        let Some(last_seq) = self.last_played_seq[ex_idx] else {
            return false;
        };
        let min_seq_gap = ((total_regular as f64) * 0.65)
            .floor()
            .max(1.0)
            .min(total_regular.saturating_sub(1) as f64) as u64;
        let seq_since = self.global_play_seq.saturating_sub(last_seq);
        let time_since = self.sim_time_s - self.last_played_time_s[ex_idx];
        // Require BOTH sufficient exchange separation AND >= 8 min wall time when pool is large
        if total_regular >= 12 {
            seq_since < min_seq_gap || time_since < 480.0
        } else {
            seq_since < min_seq_gap
        }
    }

    fn record_play(&mut self, ex_idx: usize) {
        self.global_play_seq += 1;
        self.last_played_seq[ex_idx] = Some(self.global_play_seq);
        self.last_played_time_s[ex_idx] = self.sim_time_s;
        self.play_counts[ex_idx] = self.play_counts[ex_idx].saturating_add(1);
        self.last_exchange_idx = Some(ex_idx);
    }

    /// Pick fairly from a candidate slice: strictly prioritize lowest play count, then
    /// pick randomly among the stalest (least-recently-played) subset so sessions stay
    /// unpredictable while guaranteeing near-zero repeats until the full pool cycles.
    fn pick_least_recent_fair(&mut self, cands: &[usize]) -> Option<usize> {
        if cands.is_empty() {
            return None;
        }
        let min_plays = cands
            .iter()
            .map(|&idx| self.play_counts[idx])
            .min()
            .unwrap_or(0);

        let mut tier: Vec<usize> = cands
            .iter()
            .copied()
            .filter(|&idx| self.play_counts[idx] == min_plays)
            .collect();

        // Sort stalest first (never played = 0, then lowest last_played_seq)
        tier.sort_by_key(|&idx| self.last_played_seq[idx].unwrap_or(0));

        // If multiple exchanges are completely unplayed (`None`), pick randomly across ALL unplayed
        let unplayed_count = tier
            .iter()
            .take_while(|&&idx| self.last_played_seq[idx].is_none())
            .count();
        if unplayed_count > 0 {
            return Some(tier[self.rng.random_range(0..unplayed_count)]);
        }

        // Otherwise pick randomly among the top-3 stalest exchanges (never the most recent!)
        let window = tier.len().min(3);
        Some(tier[self.rng.random_range(0..window)])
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

    fn spawn_thread_from_pool(&mut self, phase: BattlePhase) -> bool {
        let all_reg = self.all_regular_pool();
        let total_reg = all_reg.len();
        if total_reg == 0 {
            return false;
        }

        let primary_pool = self.phase_pool(phase);
        let adj_pool = self.adjacent_pool(phase);

        let primary_fresh: Vec<usize> = primary_pool
            .iter()
            .copied()
            .filter(|&idx| {
                !self.collides_with_active(idx)
                    && self.last_exchange_idx != Some(idx)
                    && !self.is_globally_on_cooldown(idx, total_reg)
            })
            .collect();

        let adj_fresh: Vec<usize> = adj_pool
            .iter()
            .copied()
            .filter(|&idx| {
                !self.collides_with_active(idx)
                    && self.last_exchange_idx != Some(idx)
                    && !self.is_globally_on_cooldown(idx, total_reg)
            })
            .collect();

        let min_primary_plays = primary_fresh
            .iter()
            .map(|&idx| self.play_counts[idx])
            .min()
            .unwrap_or(u32::MAX);
        let min_adj_plays = adj_fresh
            .iter()
            .map(|&idx| self.play_counts[idx])
            .min()
            .unwrap_or(u32::MAX);

        // Organic cross-phase blending (25% when mid/late in phase) OR balance override when
        // an adjacent phase has strictly less-played fresh exchanges (prevents small phases
        // from over-playing their 2-7 exchanges across multi-hour runs).
        let prefer_adj = !adj_fresh.is_empty()
            && (min_adj_plays < min_primary_plays
                || (self.phase_progress() >= 0.35 && self.rng.random_bool(0.25)));

        let chosen_opt = if !primary_fresh.is_empty() && !prefer_adj {
            self.pick_least_recent_fair(&primary_fresh)
        } else if !adj_fresh.is_empty() {
            self.pick_least_recent_fair(&adj_fresh)
        } else if !primary_fresh.is_empty() {
            self.pick_least_recent_fair(&primary_fresh)
        } else {
            // Current + adjacent phases are on cooldown: check ANY globally-fresh exchange across
            // the theater before ever replaying a recent clip!
            let global_fresh: Vec<usize> = all_reg
                .iter()
                .copied()
                .filter(|&idx| {
                    !self.collides_with_active(idx)
                        && self.last_exchange_idx != Some(idx)
                        && !self.is_globally_on_cooldown(idx, total_reg)
                })
                .collect();

            if !global_fresh.is_empty() {
                self.pick_least_recent_fair(&global_fresh)
            } else {
                // Entire theater has played recently (e.g. tiny pack or >40m continuous play):
                // gracefully choose strictly among the least-played / stalest non-colliding clips.
                let mut fallback: Vec<usize> = primary_pool
                    .iter()
                    .chain(adj_pool.iter())
                    .copied()
                    .filter(|&idx| {
                        !self.collides_with_active(idx) && self.last_exchange_idx != Some(idx)
                    })
                    .collect();
                if fallback.is_empty() {
                    fallback = all_reg
                        .iter()
                        .copied()
                        .filter(|&idx| {
                            !self.collides_with_active(idx) && self.last_exchange_idx != Some(idx)
                        })
                        .collect();
                }
                if fallback.is_empty() {
                    fallback = all_reg
                        .iter()
                        .copied()
                        .filter(|&idx| !self.collides_with_active(idx))
                        .collect();
                }
                self.pick_least_recent_fair(&fallback)
            }
        };

        let Some(chosen) = chosen_opt else {
            return false;
        };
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
        self.record_play(chosen);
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
                    if let Some(idx) = self.pick_least_recent_fair(&hops) {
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
                            self.record_play(idx);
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

        let lo = min_gap_ms.clamp(350, 1400);
        let hi = max_gap_ms.clamp(lo + 100, 2200);
        let raw_gap = self.rng.random_range(lo..=hi) as f64;
        let next_valid = self.next_valid_turn_idx(ex_idx, turn_idx);

        // Keep inter-transmission gaps crisp and natural (0.35s - 2.3s max) with zero awkward 5s dead-air stalls:
        // - Tight call/response (!allow_interleave): 0.35s - 1.1s
        // - Handoff / interleave pause (allow_interleave): 0.55s - 1.8s
        // - End of exchange (channel clear): 0.9s - 2.3s
        let mut post_gap_ms = if next_valid.is_none() {
            let base = self.rng.random_range(950.0..=2100.0) * self.phase.gap_scale();
            base.round().clamp(850.0, 2300.0) as u32
        } else if allow_interleave {
            (raw_gap * self.phase.gap_scale()).round().clamp(550.0, 1800.0) as u32
        } else {
            (raw_gap * self.phase.gap_scale()).round().clamp(350.0, 1100.0) as u32
        };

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

    #[test]
    fn anti_repetition_multi_seed_ten_hour_stress_test_on_local_manifest_if_present() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let mp = dir.join("manifest.json");
        if !mp.exists() {
            return;
        }
        let manifest = Manifest::load(&dir).unwrap();
        let seeds = [20261221_u64, 42, 777777, 1337001, 987654321];

        for &seed in &seeds {
            let mut director = Director::new(
                manifest.clone(),
                DirectorConfig {
                    seed,
                    arc_minutes: 25.0,
                    start_phase: BattlePhase::Screening,
                    no_eas: false,
                },
            );

            let mut last_start_s: HashMap<usize, f64> = HashMap::new();
            let mut counts: HashMap<usize, usize> = HashMap::new();
            let mut min_repeat_gap_s = f64::MAX;
            let mut first_repeat_at_s: Option<f64> = None;
            let mut total_exchanges_started = 0usize;

            while director.sim_time_s() < 7200.0 {
                let t_now = director.sim_time_s();
                if let ScheduledEvent::Transmit {
                    exchange_idx,
                    category,
                    turn_index,
                    post_gap_ms,
                    ..
                } = director.next_event()
                {
                    if category != ExchangeCategory::Hammerdown {
                        assert!(
                            post_gap_ms <= 2300,
                            "Seed {}: excessive dead-air gap {}ms on regular turn",
                            seed,
                            post_gap_ms
                        );
                    }
                    if turn_index == 0
                        && category != ExchangeCategory::Hammerdown
                        && category != ExchangeCategory::FreqHop
                    {
                        total_exchanges_started += 1;
                        *counts.entry(exchange_idx).or_insert(0) += 1;
                        if let Some(&prev) = last_start_s.get(&exchange_idx) {
                            let gap = t_now - prev;
                            if first_repeat_at_s.is_none() {
                                first_repeat_at_s = Some(t_now);
                            }
                            if gap < min_repeat_gap_s {
                                min_repeat_gap_s = gap;
                            }
                        }
                        last_start_s.insert(exchange_idx, t_now);
                    }
                }
            }

            let min_c = counts.values().copied().min().unwrap_or(0);
            let max_c = counts.values().copied().max().unwrap_or(0);
            println!(
                "Seed {:>9} (2h): started={} unique={} min={} max={} first_repeat={:.1}m min_gap={:.1}m",
                seed,
                total_exchanges_started,
                counts.len(),
                min_c,
                max_c,
                first_repeat_at_s.unwrap_or(0.0) / 60.0,
                min_repeat_gap_s / 60.0
            );
            assert!(
                counts.len() >= 37,
                "Seed {}: expected >=37 unique exchanges, got {}",
                seed,
                counts.len()
            );
            assert!(
                first_repeat_at_s.unwrap_or(9999.0) >= 1500.0,
                "Seed {}: first repeat too early at {:.1}s",
                seed,
                first_repeat_at_s.unwrap_or(0.0)
            );
            assert!(
                min_repeat_gap_s >= 960.0,
                "Seed {}: minimum repeat gap too short: {:.1}s",
                seed,
                min_repeat_gap_s
            );
            assert!(
                max_c - min_c <= 2,
                "Seed {}: unfair play distribution: min={} max={}",
                seed,
                min_c,
                max_c
            );
        }
    }

    #[test]
    fn stress_director_rapid_user_command_fuzzing() {
        let dir_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let manifest = if dir_path.join("manifest.json").exists() {
            Manifest::load(&dir_path).unwrap()
        } else {
            synthetic_manifest()
        };

        let mut director = Director::new(
            manifest,
            DirectorConfig {
                seed: 555_1234,
                arc_minutes: 10.0,
                start_phase: BattlePhase::Screening,
                no_eas: false,
            },
        );
        let mut rng = ChaCha8Rng::seed_from_u64(0xDEAD_BEEF);
        let mut eas_blocked = false;
        let mut transmits = 0usize;
        let mut hops = 0usize;

        for step in 0..2000 {
            if step % 7 == 0 {
                match rng.random_range(0..5) {
                    0 => director.escalate_phase(),
                    1 => director.trigger_freq_hop(),
                    2 => {
                        let p = BattlePhase::ALL[rng.random_range(0..5)];
                        director.set_phase(p);
                    }
                    3 => {
                        eas_blocked = !eas_blocked;
                        director.set_no_eas(eas_blocked);
                    }
                    _ => {}
                }
            }
            match director.next_event() {
                ScheduledEvent::Transmit {
                    category,
                    is_eas,
                    post_gap_ms,
                    ..
                } => {
                    transmits += 1;
                    if eas_blocked {
                        assert!(!is_eas, "EAS broadcast leaked while no_eas=true");
                    }
                    if category != ExchangeCategory::Hammerdown {
                        assert!(post_gap_ms <= 2300, "Excessive gap {}ms", post_gap_ms);
                    }
                }
                ScheduledEvent::FreqHopSweep { sweep_ms, .. } => {
                    hops += 1;
                    assert!((1000..=3000).contains(&sweep_ms));
                }
            }
        }
        assert!(transmits > 1500);
        assert!(hops >= 1);
    }
}
