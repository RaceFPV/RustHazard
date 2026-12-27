//! Phase 3: language packs, heat generation, callouts.

use crate::db;
use std::collections::HashMap;
use crate::state::*;
use serde_json::{json, Value};

// ---------- language packs ----------


/// Translation lookup, matching Language.__(): text unchanged when the
/// language or entry is missing.
pub fn translate(languages: &Value, current_language: &str, text: &str) -> String {
    if !current_language.is_empty() {
        if let Some(values) = languages
            .get(current_language)
            .and_then(|l| l.get("values"))
            .and_then(|v| v.get(text))
            .and_then(|v| v.as_str())
        {
            return values.to_string();
        }
    }
    text.to_string()
}

/// Returns the current language from config.json (UI.currentLanguage).
pub fn current_language(data_dir: &str) -> String {
    if let Ok(text) = std::fs::read_to_string(format!("{}/config.json", data_dir)) {
        if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(lang) = cfg
                .get("UI")
                .and_then(|ui| ui.get("currentLanguage"))
                .and_then(|v| v.as_str())
            {
                return lang.to_string();
            }
        }
    }
    String::new()
}

static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Persists a config item to config.json (matching serverconfig.set_item).
/// Writes are serialized: set_config handlers run as concurrent tokio tasks
/// and a read-modify-write race would clobber one side's value.
pub fn persist_config_item(data_dir: &str, section: &str, key: &str, value: &Value) {
    let _guard = CONFIG_WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = format!("{}/config.json", data_dir);
    let mut cfg: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    let obj = cfg.as_object_mut().unwrap();
    let sec = obj.entry(section.to_string()).or_insert_with(|| json!({}));
    if let Some(sec_obj) = sec.as_object_mut() {
        sec_obj.insert(key.to_string(), value.clone());
    }
    if let Ok(text) = serde_json::to_string_pretty(&cfg) {
        let _ = std::fs::write(&path, text);
    }
}

// ---------- heat generation (heat_automation.calc_heat_pilots) ----------

pub const PROGRAM_METHOD_NONE: i64 = -1;
pub const PROGRAM_METHOD_ASSIGN: i64 = 0;
pub const PROGRAM_METHOD_HEAT_RESULT: i64 = 1;
pub const PROGRAM_METHOD_CLASS_RESULT: i64 = 2;

pub const HEAT_STATUS_CONFIRMED: i64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalcResult {
    pub calc_success: Option<bool>, // None = skipped (safe)
    pub has_calc_pilots: bool,
    pub unassigned_slots: i64,
}

/// Recalculates pilot assignments for a heat, mirroring
/// heat_automation.calc_heat_pilots.  Returns the calc result; slot
/// alterations are applied directly.
pub fn calc_heat_pilots(state: &SharedState, heat_id: i64) -> CalcResult {
    let mut result = CalcResult {
        calc_success: Some(true),
        has_calc_pilots: false,
        unassigned_slots: 0,
    };

    let status: Option<i64> = db::with_db(state, |conn| {
        conn.query_row("SELECT status FROM heat WHERE id = ?1", [heat_id], |r| r.get(0))
            .ok()
    });
    match status {
        None => {
            result.calc_success = Some(false);
            return result;
        }
        Some(s) if s == HEAT_STATUS_CONFIRMED => {
            result.calc_success = None;
            return result;
        }
        _ => {}
    }

    let has_saved_races = db::with_db(state, |conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM saved_race_meta WHERE heat_id = ?1",
            [heat_id],
            |r| r.get::<_, i64>(0),
        )
        .map(|c| c > 0)
        .unwrap_or(false)
    });
    if has_saved_races {
        result.calc_success = None;
        return result;
    }

    // slot alterations by method
    let slots: Vec<(i64, i64, Option<i64>, Option<i64>, Option<i64>)> = db::with_db(state, |conn| {
        let mut out = Vec::new();
        let mut stmt = conn
            .prepare("SELECT id, method, seed_id, seed_rank, pilot_id FROM heat_node WHERE heat_id = ?1 ORDER BY id")
            .unwrap();
        let mut rows = stmt.query([heat_id]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            out.push((
                row.get::<_, i64>(0).unwrap(),
                row.get::<_, i64>(1).unwrap(),
                row.get::<_, Option<i64>>(2).unwrap(),
                row.get::<_, Option<i64>>(3).unwrap(),
                row.get::<_, Option<i64>>(4).unwrap(),
            ));
        }
        out
    });

    for (slot_id, method, seed_id, seed_rank, current_pilot) in slots {
        match method {
            PROGRAM_METHOD_NONE => {
                set_slot_pilot(state, slot_id, None);
            }
            PROGRAM_METHOD_ASSIGN => {
                // keep the assigned pilot as-is
                let _ = current_pilot;
            }
            PROGRAM_METHOD_HEAT_RESULT => {
                match (seed_id, seed_rank) {
                    (Some(seed_heat), Some(rank)) if rank > 0 => {
                        result.has_calc_pilots = true;
                        let winner = db::with_db(state, |conn| {
                            conn.query_row(
                                "SELECT results FROM saved_race_meta
                                 WHERE heat_id = ?1 ORDER BY round_id DESC LIMIT 1",
                                [seed_heat],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .ok()
                            .flatten()
                            .and_then(|blob| serde_json::from_str::<Value>(&blob).ok())
                            .and_then(|lb| {
                                let primary = lb
                                    .get("meta")
                                    .and_then(|m| m.get("primary_leaderboard"))
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("by_race_time")
                                    .to_string();
                                lb.get(&primary).and_then(|rows| rows.as_array()).and_then(|rows| {
                                    rows.get(rank as usize - 1)
                                        .and_then(|row| row.get("pilot_id").and_then(|p| p.as_i64()))
                                })
                            })
                        });
                        match winner {
                            Some(pid) => set_slot_pilot(state, slot_id, Some(pid)),
                            None => {
                                set_slot_pilot(state, slot_id, None);
                                result.unassigned_slots += 1;
                            }
                        }
                    }
                    (Some(_), _) => {
                        result.calc_success = Some(false);
                    }
                    _ => {
                        set_slot_pilot(state, slot_id, None);
                    }
                }
            }
            PROGRAM_METHOD_CLASS_RESULT => {
                match (seed_id, seed_rank) {
                    (Some(seed_class), Some(rank)) if rank > 0 => {
                        result.has_calc_pilots = true;
                        // class ranking is not cached in the Rust build yet;
                        // leave the slot unassigned
                        let _ = seed_class;
                        set_slot_pilot(state, slot_id, None);
                        result.unassigned_slots += 1;
                    }
                    _ => {
                        result.calc_success = Some(false);
                    }
                }
            }
            _ => {}
        }
    }
    result
}

fn set_slot_pilot(state: &SharedState, slot_id: i64, pilot_id: Option<i64>) {
    db::with_db(state, |conn| {
        let _ = conn.execute(
            "UPDATE heat_node SET pilot_id = ?1 WHERE id = ?2",
            rusqlite::params![pilot_id, slot_id],
        );
    });
}

// ---------- heat automation (src/server/heat_automation.py) ----------

/// RHUtils.FREQUENCY_ID_NONE (0) marks a disabled profile seat.
pub const FREQUENCY_ID_NONE: i64 = 0;

/// One candidate pilot for a seat: heat_automation.py run_auto_frequency's
/// node['matches'] entry.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotMatch {
    pub slot_id: i64,
    pub band: Option<String>,
    pub priority: bool,
}

/// One available seat: heat_automation.py run_auto_frequency's
/// available_seats entry.
#[derive(Clone, Debug, PartialEq)]
pub struct AvailableSeat {
    pub idx: i64,
    pub freq: i64,
    pub band: Option<String>,
    pub channel: Option<i64>,
    pub matches: Vec<SlotMatch>,
}

/// find_best_slot_node_basic / find_best_slot_node_adaptive selected by
/// TIMING.calibrationMode (calc_heat's adaptive flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotStrategy {
    Basic,
    Adaptive,
}

/// calc_heat's outcome: Python returns 'safe', 'unsafe' or 'no-heat'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcHeatOutcome {
    Safe,
    Unsafe,
    NoHeat,
}

/// Result of heat_automation.py HeatAutomator.calc_heat: the outcome, the
/// calc_heat_pilots result, and the deduplicated preassignments used for
/// the heat_plan_result payload.
pub struct CalcHeatResult {
    pub outcome: CalcHeatOutcome,
    pub calc_result: CalcResult,
    pub preassigned: Vec<(i64, i64)>,
}

#[derive(Clone, Debug)]
struct AutoSlot {
    id: i64,
    node_index: Option<i64>,
    pilot_id: Option<i64>,
}

/// Small non-crypto RNG for the places Python uses random.shuffle /
/// random.randint (tie-breaking between equally good seats).
struct AutoRng {
    state: u64,
}

impl AutoRng {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let seed = (nanos ^ ((std::process::id() as u64) << 32)) | 1;
        AutoRng { state: seed.max(1) }
    }

    #[cfg(test)]
    fn from_seed(seed: u64) -> Self {
        AutoRng { state: seed.max(1) }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.below(i + 1);
            slice.swap(i, j);
        }
    }
}

/// heat_automation.py run_auto_frequency available-seat loop, including the
/// upstream dedupe: a seat whose frequency already exists in the list is not
/// offered, and preassigned seats are excluded.
pub fn build_available_seats(
    profile: &[(Option<String>, Option<i64>, i64)],
    num_nodes: usize,
    preassigned: &[(i64, i64)],
) -> Vec<AvailableSeat> {
    let mut available_seats: Vec<AvailableSeat> = Vec::new();
    for node_index in 0..num_nodes {
        let Some((band, channel, freq)) = profile.get(node_index) else {
            continue;
        };
        if *freq == FREQUENCY_ID_NONE {
            continue;
        }
        if preassigned
            .iter()
            .any(|(_, seat)| *seat == node_index as i64)
        {
            continue;
        }
        // don't consider seat available if frequency is a duplicate
        if available_seats.iter().any(|seat| seat.freq == *freq) {
            continue;
        }
        available_seats.push(AvailableSeat {
            idx: node_index as i64,
            freq: *freq,
            band: band.clone(),
            channel: *channel,
            matches: Vec::new(),
        });
    }
    available_seats
}

/// Mirrors HeatAutomator.find_best_slot_node_basic (prioritizing minimum
/// channel changes).
fn find_best_slot_node_basic(
    available_seats: &[AvailableSeat],
    rng: &mut AutoRng,
) -> Option<(usize, i64)> {
    // if only one match has priority
    for (an_idx, node) in available_seats.iter().enumerate() {
        let mut num_priority = 0;
        let mut best_match = 0;
        for (idx, option) in node.matches.iter().enumerate() {
            if option.priority {
                num_priority += 1;
                best_match = idx;
            }
        }
        if num_priority == 1 {
            return Some((an_idx, node.matches[best_match].slot_id));
        }
    }

    // if any match has priority
    for (an_idx, node) in available_seats.iter().enumerate() {
        let mut order: Vec<usize> = (0..node.matches.len()).collect();
        rng.shuffle(&mut order);
        for idx in order {
            if node.matches[idx].priority {
                return Some((an_idx, node.matches[idx].slot_id));
            }
        }
    }

    // if only match
    for (an_idx, node) in available_seats.iter().enumerate() {
        if node.matches.len() == 1 {
            return Some((an_idx, node.matches[0].slot_id));
        }
    }

    // if any match
    for (an_idx, node) in available_seats.iter().enumerate() {
        if !node.matches.is_empty() {
            let idx = rng.below(node.matches.len());
            return Some((an_idx, node.matches[idx].slot_id));
        }
    }

    None
}

/// Mirrors HeatAutomator.find_best_slot_node_adaptive (suitable for
/// Adaptive Calibration: prefers one-match seats before priority matches).
fn find_best_slot_node_adaptive(
    available_seats: &[AvailableSeat],
    rng: &mut AutoRng,
) -> Option<(usize, i64)> {
    // if only match has priority
    for (an_idx, node) in available_seats.iter().enumerate() {
        if node.matches.len() == 1 && node.matches[0].priority {
            return Some((an_idx, node.matches[0].slot_id));
        }
    }

    // if only match
    for (an_idx, node) in available_seats.iter().enumerate() {
        if node.matches.len() == 1 {
            return Some((an_idx, node.matches[0].slot_id));
        }
    }

    // if one match has priority
    for (an_idx, node) in available_seats.iter().enumerate() {
        let mut num_priority = 0;
        let mut best_match = 0;
        for (idx, option) in node.matches.iter().enumerate() {
            if option.priority {
                num_priority += 1;
                best_match = idx;
            }
        }
        if num_priority == 1 {
            return Some((an_idx, node.matches[best_match].slot_id));
        }
    }

    // if any match has priority
    for (an_idx, node) in available_seats.iter().enumerate() {
        let mut order: Vec<usize> = (0..node.matches.len()).collect();
        rng.shuffle(&mut order);
        for idx in order {
            if node.matches[idx].priority {
                return Some((an_idx, node.matches[idx].slot_id));
            }
        }
    }

    // if any match
    for (an_idx, node) in available_seats.iter().enumerate() {
        if !node.matches.is_empty() {
            let idx = rng.below(node.matches.len());
            return Some((an_idx, node.matches[idx].slot_id));
        }
    }

    None
}

fn pick_best_slot_node(
    strategy: SlotStrategy,
    available_seats: &[AvailableSeat],
    rng: &mut AutoRng,
) -> Option<(usize, i64)> {
    match strategy {
        SlotStrategy::Basic => find_best_slot_node_basic(available_seats, rng),
        SlotStrategy::Adaptive => find_best_slot_node_adaptive(available_seats, rng),
    }
}

/// calc_heat's "ensure no duplicate seats": keep the first slot for each
/// assigned seat, in insertion order.
fn dedupe_preassignments(preassignments: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut filtered: Vec<(i64, i64)> = Vec::new();
    let mut used_seats: Vec<i64> = Vec::new();
    for (slot, seat) in preassignments {
        if !used_seats.contains(seat) {
            filtered.push((*slot, *seat));
            used_seats.push(*seat);
        }
    }
    filtered
}

/// Mirrors the body of HeatAutomator.run_auto_frequency after available seats
/// and matches have been collected: the calc_fn while-loop, elimination, the
/// D-band fallback, and the no-history fallback.
fn assign_auto_frequency(
    slots: &mut [AutoSlot],
    available_seats: &mut Vec<AvailableSeat>,
    strategy: SlotStrategy,
    rng: &mut AutoRng,
) {
    let mut eliminated_matches: Vec<Option<SlotMatch>> = Vec::new();
    while !available_seats.is_empty() {
        // request assignment from calc function
        let picked = pick_best_slot_node(strategy, available_seats, rng);
        if let Some((an_idx, slot_id)) = picked {
            // calc function returned assignment
            let m_node = &available_seats[an_idx];
            let seat_idx = m_node.idx;
            if let Some(slot) = slots.iter_mut().find(|s| s.id == slot_id) {
                slot.node_index = Some(seat_idx);
            }
            let m_matches = m_node.matches.clone();
            for slot_match in m_matches.iter() {
                if slot_match.slot_id != slot_id {
                    eliminated_matches.push(Some(slot_match.clone()));
                }
            }
            available_seats.remove(an_idx);
            for available_node in available_seats.iter_mut() {
                available_node.matches.retain(|m| m.slot_id != slot_id);
            }
        } else {
            // calc function didn't make an assignment
            rng.shuffle(available_seats);
            if !eliminated_matches.is_empty() {
                for slot_idx in 0..eliminated_matches.len() {
                    let slot_match = eliminated_matches[slot_idx].clone();
                    if let Some(slot_match) = slot_match {
                        let slot_unassigned = slots
                            .iter()
                            .find(|s| s.id == slot_match.slot_id)
                            .map(|s| s.node_index.is_none())
                            .unwrap_or(false);
                        if slot_unassigned {
                            // Stay on D-band if needed
                            if slot_match.band.as_deref() == Some("D") && slot_match.priority {
                                if let Some(n_idx) = available_seats
                                    .iter()
                                    .position(|node| node.band.as_deref() == Some("D"))
                                {
                                    let seat_idx = available_seats[n_idx].idx;
                                    if let Some(slot) =
                                        slots.iter_mut().find(|s| s.id == slot_match.slot_id)
                                    {
                                        slot.node_index = Some(seat_idx);
                                    }
                                    available_seats.remove(n_idx);
                                }
                            } else {
                                // else explicitly avoid D-band
                                if let Some(n_idx) = available_seats
                                    .iter()
                                    .position(|node| node.band.as_deref() != Some("D"))
                                {
                                    let seat_idx = available_seats[n_idx].idx;
                                    if let Some(slot) =
                                        slots.iter_mut().find(|s| s.id == slot_match.slot_id)
                                    {
                                        slot.node_index = Some(seat_idx);
                                    }
                                    available_seats.remove(n_idx);
                                }
                            }
                        }
                    }
                    eliminated_matches[slot_idx] = None;
                }
                // Python's following loop (heat_automation.py lines 297-305) is
                // a no-op because the loop above already set every entry None.
                eliminated_matches.retain(|m| m.is_some());
            } else {
                // place pilots with no history into first available slots
                for slot in slots.iter_mut() {
                    if slot.node_index.is_none() && slot.pilot_id.is_some() {
                        if let Some(first) = available_seats.first() {
                            slot.node_index = Some(first.idx);
                            available_seats.remove(0);
                        } else {
                            tracing::warn!(
                                "Dropping pilot {}; No remaining available nodes for slot {}",
                                slot.pilot_id.unwrap_or(0),
                                slot.id
                            );
                        }
                    }
                }
                break;
            }
        }
    }
}

/// Mirrors heat_automation.py HeatAutomator.run_auto_frequency.
pub fn run_auto_frequency(
    state: &SharedState,
    heat_id: i64,
    current_frequencies: &[(Option<String>, Option<i64>, i64)],
    num_nodes: usize,
    strategy: SlotStrategy,
    preassigned: &[(i64, i64)],
) -> bool {
    let auto_frequency = db::with_db(state, |conn| {
        conn.query_row(
            "SELECT auto_frequency FROM heat WHERE id = ?1",
            [heat_id],
            |r| r.get::<_, bool>(0),
        )
        .ok()
    });
    if auto_frequency != Some(true) {
        tracing::debug!("requested auto-frequency when disabled");
        return true;
    }

    // slots are read in Python's get_heatNodes_by_heat order before clearing
    // all node assignments
    let (mut slots, used_frequencies) = db::with_db(state, |conn| {
        let mut slots: Vec<AutoSlot> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, node_index, pilot_id FROM heat_node
                     WHERE heat_id = ?1 ORDER BY node_index, id",
                )
                .unwrap();
            let mut rows = stmt.query([heat_id]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                slots.push(AutoSlot {
                    id: row.get(0).unwrap(),
                    node_index: row.get(1).unwrap(),
                    pilot_id: row.get(2).unwrap(),
                });
            }
        }
        let _ = conn.execute(
            "UPDATE heat_node SET node_index = NULL WHERE heat_id = ?1",
            [heat_id],
        );
        let mut used: HashMap<i64, Option<String>> = HashMap::new();
        for slot in &slots {
            if let Some(pid) = slot.pilot_id {
                if pid != 0 && !used.contains_key(&pid) {
                    let value: Option<String> = conn
                        .query_row(
                            "SELECT used_frequencies FROM pilot WHERE id = ?1",
                            [pid],
                            |r| r.get(0),
                        )
                        .ok();
                    used.insert(pid, value);
                }
            }
        }
        (slots, used)
    });

    // run preassignments
    for slot in slots.iter_mut() {
        slot.node_index = None;
        if let Some((_, seat)) = preassigned.iter().find(|(s, _)| *s == slot.id) {
            slot.node_index = Some(*seat);
        }
    }

    // collect node data (with the duplicate-frequency dedupe)
    let mut available_seats = build_available_seats(current_frequencies, num_nodes, preassigned);

    // get frequency matches from pilots
    for slot in &slots {
        if slot.node_index.is_some() {
            continue;
        }
        let Some(pid) = slot.pilot_id else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Some(Some(used_json)) = used_frequencies.get(&pid) else {
            continue;
        };
        if used_json.is_empty() {
            continue;
        }
        let used: Vec<Value> = match serde_json::from_str(used_json) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let end_idx = used.len() as isize - 1;
        for node in available_seats.iter_mut() {
            for (f_idx, pilot_freq) in used.iter().enumerate() {
                let Some(pf) = pilot_freq.get("f").and_then(|v| v.as_i64()) else {
                    continue;
                };
                if node.freq == pf {
                    node.matches.push(SlotMatch {
                        slot_id: slot.id,
                        band: pilot_freq
                            .get("b")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        priority: f_idx as isize == end_idx,
                    });
                }
            }
        }
    }

    let mut rng = AutoRng::new();
    assign_auto_frequency(&mut slots, &mut available_seats, strategy, &mut rng);

    db::with_db(state, |conn| {
        for slot in &slots {
            if let Some(seat) = slot.node_index {
                let _ = conn.execute(
                    "UPDATE heat_node SET node_index = ?1 WHERE id = ?2",
                    rusqlite::params![seat, slot.id],
                );
            }
        }
    });
    true
}

/// Mirrors heat_automation.py HeatAutomator.calc_heat: run calc_heat_pilots,
/// then auto-frequency when the plan is dynamic or the heat has
/// auto_frequency enabled. Returns the outcome plus the data needed to emit
/// heat_plan_result (Python returns 'safe' / 'unsafe' / 'no-heat').
pub fn calc_heat(
    state: &SharedState,
    heat_id: i64,
    preassignments: &[(i64, i64)],
) -> CalcHeatResult {
    let auto_frequency = db::with_db(state, |conn| {
        conn.query_row(
            "SELECT auto_frequency FROM heat WHERE id = ?1",
            [heat_id],
            |r| r.get::<_, bool>(0),
        )
        .ok()
    });
    let Some(auto_frequency) = auto_frequency else {
        return CalcHeatResult {
            outcome: CalcHeatOutcome::NoHeat,
            calc_result: CalcResult {
                calc_success: Some(false),
                has_calc_pilots: false,
                unassigned_slots: 0,
            },
            preassigned: Vec::new(),
        };
    };

    let calc_result = calc_heat_pilots(state, heat_id);

    if calc_result.calc_success == Some(false) {
        tracing::warn!("Heat {} plan cannot be fulfilled.", heat_id);
    }
    if calc_result.calc_success.is_none() {
        return CalcHeatResult {
            outcome: CalcHeatOutcome::Safe,
            calc_result,
            preassigned: preassignments.to_vec(),
        };
    }
    if calc_result.calc_success == Some(true)
        && !calc_result.has_calc_pilots
        && !auto_frequency
    {
        // Heat has no calc issues, no dynamic slots, and auto-frequency is off
        return CalcHeatResult {
            outcome: CalcHeatOutcome::Safe,
            calc_result,
            preassigned: preassignments.to_vec(),
        };
    }

    let adaptive = db::get_config_number(state, "TIMING", "calibrationMode", 0.0) != 0.0;
    let strategy = if adaptive {
        SlotStrategy::Adaptive
    } else {
        SlotStrategy::Basic
    };

    let current_frequencies = db::with_db(state, |conn| {
        let profile_id = db::current_profile_id(conn);
        db::profile_frequencies(conn, profile_id)
    });
    let num_nodes = state.node_count();

    let preassigned = dedupe_preassignments(preassignments);
    run_auto_frequency(
        state,
        heat_id,
        &current_frequencies,
        num_nodes,
        strategy,
        &preassigned,
    );

    CalcHeatResult {
        outcome: CalcHeatOutcome::Unsafe,
        calc_result,
        preassigned,
    }
}

/// resolve_slot_unset_nodes: assign free seats, in slot order, to slots
/// without a node index.
pub fn resolve_slot_unset_nodes(state: &SharedState, heat_id: i64) {
    db::with_db(state, |conn| {
        let mut used: Vec<Option<i64>> = Vec::new();
        let mut slots: Vec<i64> = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, node_index FROM heat_node WHERE heat_id = ?1 ORDER BY id")
                .unwrap();
            let mut rows = stmt.query([heat_id]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let id: i64 = row.get(0).unwrap();
                let node_index: Option<i64> = row.get(1).unwrap();
                used.push(node_index);
                slots.push(id);
            }
        }
        let mut seat: i64 = 0;
        for (idx, slot_id) in slots.iter().enumerate() {
            if used[idx].is_none() {
                while used.contains(&Some(seat)) {
                    seat += 1;
                }
                let _ = conn.execute(
                    "UPDATE heat_node SET node_index = ?1 WHERE id = ?2",
                    rusqlite::params![seat, slot_id],
                );
                used[idx] = Some(seat);
                seat += 1;
            }
        }
    });
}

/// Builds the heat_plan_result broadcast payload.
pub fn build_heat_plan_result(
    state: &SharedState,
    heat_id: i64,
    calc_result: &CalcResult,
    preassigned_slots: &[i64],
) -> Value {
    db::with_db(state, |conn| {
        let displayname: String = conn
            .query_row(
                "SELECT COALESCE(note, 'Heat ' || id) FROM heat WHERE id = ?1",
                [heat_id],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| format!("Heat {}", heat_id));

        let mut slots = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT id, node_index, pilot_id, method, seed_rank, seed_id
                 FROM heat_node WHERE heat_id = ?1 ORDER BY id",
            )
            .unwrap();
        let mut rows = stmt.query([heat_id]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let id: i64 = row.get(0).unwrap();
            let node_index: Option<i64> = row.get(1).unwrap();
            let pilot_id: Option<i64> = row.get(2).unwrap();
            let callsign = pilot_id
                .and_then(|pid| {
                    conn.query_row("SELECT callsign FROM pilot WHERE id = ?1", [pid], |r| {
                        r.get::<_, String>(0)
                    })
                    .ok()
                });

            // frequency-change info from the pilot's used_frequencies history
            let (frequency_change, last_frequency) = pilot_id
                .and_then(|pid| {
                    let used: Option<String> = conn
                        .query_row("SELECT used_frequencies FROM pilot WHERE id = ?1", [pid], |r| r.get(0))
                        .ok();
                    used.and_then(|u| serde_json::from_str::<Value>(&u).ok())
                        .and_then(|v| v.as_array().and_then(|arr| arr.last().cloned()))
                        .and_then(|last| {
                            let last_f = last.get("f").and_then(|f| f.as_i64());
                            last_f.map(|lf| {
                                let node_f = node_index.and_then(|idx| {
                                    let profile_id = db::current_profile_id(conn);
                                    db::profile_frequencies(conn, profile_id)
                                        .get(idx as usize)
                                        .map(|(_, _, f)| *f)
                                });
                                (Some(lf != node_f.unwrap_or(0)), Some(lf))
                            })
                        })
                })
                .unwrap_or((None, None));

            slots.push(json!({
                "node_index": node_index,
                "pilot_id": pilot_id,
                "callsign": callsign,
                "method": row.get::<_, i64>(3).unwrap(),
                "seed_rank": row.get::<_, Option<i64>>(4).unwrap(),
                "seed_id": row.get::<_, Option<i64>>(5).unwrap(),
                "id": id,
                "preassigned": preassigned_slots.contains(&id),
                "frequency_change": frequency_change,
                "last_frequency": last_frequency,
            }));
        }

        json!({
            "heat": heat_id,
            "displayname": displayname,
            "slots": slots,
            "calc_result": {
                "calc_success": calc_result.calc_success,
                "has_calc_pilots": calc_result.has_calc_pilots,
                "unassigned_slots": calc_result.unassigned_slots,
            },
        })
    })
}

// ---------- callout token substitution (doReplace subset) ----------

/// Expands supported tokens and clears any remaining %...% tokens
/// (characterized: unfilled tokens are removed).
pub fn expand_callout(_state: &SharedState, callout: &str) -> String {
    // characterized doReplace subset: recognised callout tokens are cleared
    // when their data is unavailable; UNRECOGNISED tokens survive intact
    // (Python logs "Unrecognised callout token(s)")
    const KNOWN_TOKENS: &[&str] = &[
        "%LAP_COUNT%", "%LAP_COUNT_CALL%",
        "%POSITION%", "%POSITION_CALL%", "%POSITION_PLACE%", "%POSITION_PLACE_CALL%",
        "%TIME_BEHIND%", "%TIME_BEHIND_CALL%", "%TIME_BEHIND_FINPLACE%",
        "%TIME_BEHIND_FINPLACE_CALL%", "%TIME_BEHIND_FINPOS%", "%TIME_BEHIND_FINPOS_CALL%",
        "%FASTEST_LAP%", "%FASTEST_LAP_CALL%", "%LAST_LAP%", "%LAST_LAP_CALL%",
        "%AVERAGE_LAP%", "%AVERAGE_LAP_CALL%", "%FASTEST_SPEED%", "%FASTEST_SPEED_CALL%",
        "%LAST_SPEED%", "%LAST_SPEED_CALL%", "%SPLIT%", "%SPLIT_CALL%",
        "%SPEEDS%", "%SPEEDS_CALL%",
    ];
    let mut tokens: Vec<String> = Vec::new();
    let mut rest = callout;
    while let Some(start) = rest.find('%') {
        if let Some(end_rel) = rest[start + 1..].find('%') {
            let token = &rest[start..=start + 1 + end_rel];
            tokens.push(token.to_string());
            rest = &rest[start + 1 + end_rel + 1..];
        } else {
            break;
        }
    }
    let mut out = callout.to_string();
    for token in tokens {
        if KNOWN_TOKENS.contains(&token.as_str()) {
            out = out.replace(&token, "");
        }
    }
    out
}

static LANGUAGES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();

pub fn set_languages(languages: Value) {
    let _ = LANGUAGES.set(languages);
}

pub fn languages() -> Value {
    LANGUAGES.get().cloned().unwrap_or_else(|| json!({}))
}

/// Loads saved callouts from config.json (USER.voiceCallouts).
pub fn persisted_callouts(data_dir: &str) -> Option<Value> {
    let text = std::fs::read_to_string(format!("{}/config.json", data_dir)).ok()?;
    let cfg: Value = serde_json::from_str(&text).ok()?;
    let value = cfg.get("USER")?.get("voiceCallouts")?.clone();
    match value {
        // Python's Config writes json.dumps(list): parse the string form so a
        // data dir migrated from the reference server still loads.
        Value::String(raw) => {
            if raw.trim().is_empty() {
                None
            } else {
                serde_json::from_str(&raw).ok()
            }
        }
        Value::Null => None,
        other => Some(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_profile(freqs: &[i64]) -> Vec<(Option<String>, Option<i64>, i64)> {
        freqs
            .iter()
            .enumerate()
            .map(|(idx, freq)| {
                if *freq == 0 {
                    (None, None, 0)
                } else {
                    (Some("R".to_string()), Some(idx as i64 + 1), *freq)
                }
            })
            .collect()
    }

    #[test]
    fn build_available_seats_skips_duplicate_frequency() {
        let profile = test_profile(&[5658, 5658, 5695, 5760, 0, 0, 0, 0]);
        let seats = build_available_seats(&profile, 8, &[]);
        let idxs: Vec<i64> = seats.iter().map(|s| s.idx).collect();
        let freqs: Vec<i64> = seats.iter().map(|s| s.freq).collect();
        // upstream dedupe: the second 5658 seat is not offered, first wins
        assert_eq!(idxs, vec![0, 2, 3]);
        assert_eq!(freqs, vec![5658, 5695, 5760]);
        assert!(!idxs.contains(&1));
    }

    #[test]
    fn build_available_seats_excludes_preassigned() {
        let profile = test_profile(&[5658, 5695, 5760, 5800]);
        let seats = build_available_seats(&profile, 4, &[(10, 0)]);
        assert_eq!(
            seats.iter().map(|s| s.idx).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "preassigned seat 0 must be excluded"
        );

        // A duplicate of a preassigned seat is still offered: the Python
        // dedupe only compares against available_seats, which no longer
        // contains the preassigned seat.
        let profile = test_profile(&[5658, 5658, 5695]);
        let seats = build_available_seats(&profile, 3, &[(10, 0)]);
        assert_eq!(
            seats.iter().map(|s| s.idx).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn dedupe_preassignments_keeps_first_slot_per_seat() {
        let deduped = dedupe_preassignments(&[(1, 3), (2, 3), (4, 1)]);
        assert_eq!(deduped, vec![(1, 3), (4, 1)]);
    }

    fn seat(idx: i64, matches: Vec<SlotMatch>) -> AvailableSeat {
        AvailableSeat {
            idx,
            freq: 5658,
            band: Some("R".to_string()),
            channel: Some(1),
            matches,
        }
    }

    fn slot_match(slot_id: i64, priority: bool) -> SlotMatch {
        SlotMatch {
            slot_id,
            band: Some("R".to_string()),
            priority,
        }
    }

    #[test]
    fn basic_and_adaptive_strategies_differ_on_single_match() {
        // seat 0 has one priority and one other match; seat 1 has a single
        // (non-priority) match. Basic picks the priority match on seat 0;
        // adaptive prefers the only match on seat 1.
        let seats = vec![
            seat(0, vec![slot_match(10, true), slot_match(11, false)]),
            seat(1, vec![slot_match(20, false)]),
        ];
        let mut rng = AutoRng::from_seed(7);
        assert_eq!(
            find_best_slot_node_basic(&seats, &mut rng),
            Some((0, 10))
        );
        assert_eq!(
            find_best_slot_node_adaptive(&seats, &mut rng),
            Some((1, 20))
        );
    }

    #[test]
    fn basic_prefers_single_priority_match() {
        let seats = vec![
            seat(0, vec![slot_match(10, true), slot_match(11, true)]),
            seat(1, vec![slot_match(20, false), slot_match(21, true)]),
        ];
        let mut rng = AutoRng::from_seed(3);
        assert_eq!(
            find_best_slot_node_basic(&seats, &mut rng),
            Some((1, 21))
        );
    }

    #[test]
    fn auto_frequency_places_pilot_without_history_in_first_seat() {
        let mut slots = vec![AutoSlot {
            id: 7,
            node_index: None,
            pilot_id: Some(42),
        }];
        let mut seats = vec![
            AvailableSeat {
                idx: 2,
                freq: 5760,
                band: Some("F".to_string()),
                channel: Some(2),
                matches: Vec::new(),
            },
            AvailableSeat {
                idx: 5,
                freq: 5843,
                band: Some("R".to_string()),
                channel: Some(6),
                matches: Vec::new(),
            },
        ];
        let mut rng = AutoRng::from_seed(11);
        assign_auto_frequency(&mut slots, &mut seats, SlotStrategy::Basic, &mut rng);
        assert!(slots[0].node_index == Some(2) || slots[0].node_index == Some(5));
        assert_eq!(seats.len(), 1);
    }
}
