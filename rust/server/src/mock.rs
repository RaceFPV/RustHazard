//! Mock signal providers, ported from src/interface/MockSignal.py.
//!
//! The 'MOCK_NODE_SIGNAL' setting names a provider: '0' none, '1' CSV
//! replay (mock_data_<n>.csv in the data directory), '2' simulated random
//! crossings, '3'/'4' pass-peak-only variants.  The setting may hold the
//! number or the provider name; an unknown name falls back to 'none'.

use crate::db;
use crate::state::{MockNodeState, SharedState};
use serde_json::json;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct SignalSample {
    pub lap_id: i64,
    pub rssi: i64,
    pub cross_flag: bool,
    pub node_peak_rssi: i64,
    pub pass_peak_rssi: i64,
    pub pass_nadir_rssi: i64,
    pub node_nadir_rssi: i64,
    pub loop_time: i64,
    pub history_flag: bool,
    /// peak and nadir since the previous reading, recorded as RSSI
    /// history; times are ms before this reading (MockSignal.py)
    pub peak_rssi: i64,
    pub peak_first_time: i64,
    pub peak_last_time: i64,
    pub nadir_rssi: i64,
    pub nadir_first_time: i64,
    pub nadir_last_time: i64,
    /// monotonic time of the reading, when not the time it is read
    pub read_time: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ReplayRecord {
    pub read_time: Option<f64>,
    pub sample: SignalSample,
}

#[derive(Debug, Clone)]
pub struct ReplayState {
    pub records: Vec<ReplayRecord>,
    pub timed: bool,
    pub pos: usize,
    pub base_now: Option<f64>,
    pub base_time: f64,
}

#[derive(Debug, Clone)]
pub struct SimulatedState {
    pub pass_peak_only: bool,
    pub history_flag: bool,
    /// Per-seat crossing state, held by the provider across readings
    /// (as in MockSignal.SimulatedSignal._state).
    pub state: std::collections::HashMap<usize, SimState>,
}

#[derive(Debug, Clone, Copy)]
pub struct SimState {
    pub lap_number: i64,
    pub is_crossing: bool,
    pub pass_peak_rssi: i64,
    pub pass_nadir_rssi: i64,
}



#[derive(Debug, Clone)]
pub enum MockProvider {
    NoSignal,
    ReplayCsv(Vec<Option<ReplayState>>),
    Simulated(SimulatedState),
}

pub const MAX_READINGS_PER_UPDATE: usize = 200;

/// Parses one CSV line in the hardware-interface log format:
/// read_time, lap_id, ms_val, rssi, node_peak, pass_peak, loop_time,
/// cross_flag(T/F), pass_nadir, node_nadir, peak, peakFirst, peakLast,
/// nadir, nadirFirst, nadirLast
pub fn parse_csv_line(line: &str) -> Option<ReplayRecord> {
    let cols: Vec<&str> = line.trim().split(',').collect();
    if cols.len() < 16 {
        return None;
    }
    let num = |i: usize| -> Option<i64> { cols[i].trim().parse::<i64>().ok() };
    let sample = SignalSample {
        lap_id: num(1)?,
        rssi: num(3)?,
        cross_flag: cols[7].trim() == "T",
        node_peak_rssi: num(4)?,
        pass_peak_rssi: num(5)?,
        pass_nadir_rssi: num(8)?,
        node_nadir_rssi: num(9)?,
        loop_time: num(6)?,
        history_flag: true,
        peak_rssi: num(10)?,
        peak_first_time: num(11)?,
        peak_last_time: num(12)?,
        nadir_rssi: num(13)?,
        nadir_first_time: num(14)?,
        nadir_last_time: num(15)?,
        read_time: None,
    };
    let read_time = cols[0].trim().parse::<f64>().ok();
    Some(ReplayRecord {
        read_time,
        sample,
    })
}

/// Loads a replay file; None when missing or empty.
pub fn load_replay(path: &str) -> Option<ReplayState> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut records = Vec::new();
    let mut bad = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_csv_line(line) {
            Some(rec) => records.push(rec),
            None => bad += 1,
        }
    }
    if bad > 0 {
        tracing::warn!("Skipped {} malformed line(s) in {}", bad, path);
    }
    if records.is_empty() {
        return None;
    }
    let times: Vec<Option<f64>> = records.iter().map(|r| r.read_time).collect();
    let timed = times.iter().all(|t| t.is_some())
        && times
            .windows(2)
            .all(|w| w[1].unwrap() > w[0].unwrap());
    tracing::info!(
        "Loaded {} ({} readings{})",
        path,
        records.len(),
        if timed { ", at recorded times" } else { "" }
    );
    Some(ReplayState {
        records,
        timed,
        pos: 0,
        base_now: None,
        base_time: 0.0,
    })
}

/// The display entries for the Advanced Settings signal selector.
pub fn signal_entries() -> Value {
    json!([
        {"name": "0", "label": "None", "provider": {"label_detail": ""}},
        {"name": "1", "label": "Replay", "provider": {"label_detail": "mock_data_[n].csv"}},
        {"name": "2", "label": "Simulated", "provider": {"label_detail": ""}},
        {"name": "3", "label": "Simulated - Pass Peak Only", "provider": {"label_detail": ""}},
        {"name": "4", "label": "Simulated - Pass Peak Only (+RSSI)", "provider": {"label_detail": ""}},
    ])
}

/// Resolves the 'MOCK_NODE_SIGNAL' setting to a provider; unknown names
/// fall back to none (matching MockInterface.get_signal_provider).
pub fn provider_from_setting(value: &str) -> MockProvider {
    match value {
        "1" | "replay" | "Replay" => MockProvider::ReplayCsv(Vec::new()),
        "2" | "simulated" | "Simulated" => MockProvider::Simulated(SimulatedState {
            pass_peak_only: false,
            history_flag: true,
            state: std::collections::HashMap::new(),
        }),
        "3" => MockProvider::Simulated(SimulatedState {
            pass_peak_only: true,
            history_flag: false,
            state: std::collections::HashMap::new(),
        }),
        "4" => MockProvider::Simulated(SimulatedState {
            pass_peak_only: true,
            history_flag: true,
            state: std::collections::HashMap::new(),
        }),
        _ => MockProvider::NoSignal,
    }
}

impl MockProvider {
    /// The marshal type this provider presents (MarshalType values from
    /// BaseHardwareInterface).
    pub fn marshal_type(&self) -> i64 {
        match self {
            MockProvider::NoSignal => 0,
            MockProvider::ReplayCsv(_) => 0,
            MockProvider::Simulated(sim) => {
                if sim.pass_peak_only && sim.history_flag {
                    1 // HYBRID_PASS_PEAK_RSSI
                } else if sim.pass_peak_only {
                    2 // PASS_PEAK_ONLY
                } else {
                    0 // FULL_RSSI
                }
            }
        }
    }

    /// Produces the next sample for a seat, advancing provider state.
    /// `data_dir` locates mock_data_<n>.csv files for the replay provider.
    pub fn read(&mut self, node: &mut MockNodeState, node_index: usize, now: f64,
                data_dir: &str) -> Option<SignalSample> {
        match self {
            MockProvider::NoSignal => None,
            MockProvider::Simulated(sim) => {
                let crossing_pct: i64 = std::env::var("RH_MOCK_CROSSING_PCT")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(5);
                let sim_state = sim
                    .state
                    .entry(node_index)
                    .or_insert(SimState {
                        lap_number: node.lap_number,
                        is_crossing: node.crossing_flag,
                        pass_peak_rssi: node.pass_peak_rssi,
                        pass_nadir_rssi: node.pass_nadir_rssi,
                    });
                let mut seed = seed_from_now(now);
                // mix the node index in so seats diverge
                seed = seed.wrapping_add((node_index as u64 + 1).wrapping_mul(0x9E3779B9));
                let sample = simulated_read(sim_state, &mut seed, crossing_pct, sim.history_flag);
                node.lap_number = sim_state.lap_number;
                Some(sample)
            }
            MockProvider::ReplayCsv(replays) => {
                while replays.len() <= node_index {
                    replays.push(None);
                }
                if replays[node_index].is_none() {
                    replays[node_index] = load_replay(&format!(
                        "{}/mock_data_{}.csv", data_dir, node_index + 1));
                }
                let replay = replays[node_index].as_mut()?;
                if !replay.timed {
                    let fields = replay.records[replay.pos].sample.clone();
                    replay.pos = (replay.pos + 1) % replay.records.len();
                    return Some(fields);
                }
                // timed replay: emit readings at their recorded times
                let mut samples: Vec<SignalSample> = Vec::new();
                let mut last_sample = None;
                while samples.len() < MAX_READINGS_PER_UPDATE {
                    if replay.pos >= replay.records.len() {
                        replay.pos = 0;
                        replay.base_now = None;
                    }
                    let (read_time, fields) = {
                        let rec = &replay.records[replay.pos];
                        (rec.read_time, rec.sample.clone())
                    };
                    if replay.base_now.is_none() {
                        replay.base_now = Some(now);
                        replay.base_time = read_time.unwrap_or(0.0);
                    }
                    let due = replay.base_now.unwrap() + read_time.unwrap_or(0.0) - replay.base_time;
                    if due > now {
                        break;
                    }
                    let mut fields = fields;
                    fields.read_time = Some(due);
                    last_sample = Some(fields.clone());
                    samples.push(fields);
                    replay.pos += 1;
                }
                samples.last().cloned().or(last_sample)
            }
        }
    }
}

fn seed_from_now(now: f64) -> u64 {
    (now * 1000.0) as u64 | 1
}

/// SimulatedSignal.read: random crossings; a pass starts on about 5% of
/// readings and ends on about half.
fn simulated_read(state: &mut SimState, seed: &mut u64, crossing_pct: i64,
                  history_flag: bool) -> SignalSample {
    if state.is_crossing {
        let new_rssi = mock_rand(seed, 60, 150);
        let pass_peak = std::cmp::max(state.pass_peak_rssi, new_rssi);
        state.pass_peak_rssi = pass_peak;
        let sample = SignalSample {
            lap_id: state.lap_number,
            rssi: new_rssi,
            cross_flag: true,
            node_peak_rssi: 100,
            pass_peak_rssi: pass_peak,
            pass_nadir_rssi: state.pass_nadir_rssi,
            node_nadir_rssi: 20,
            loop_time: 1,
            history_flag: true,
            peak_rssi: new_rssi,
            peak_first_time: 0,
            peak_last_time: 0,
            nadir_rssi: new_rssi,
            nadir_first_time: 0,
            nadir_last_time: 0,
            read_time: None,
        };
        if mock_rand_pct(seed) < 50 {
            state.is_crossing = false;
            state.pass_nadir_rssi = 100;
        }
        let mut s = sample;
        s.history_flag = history_flag;
        s
    } else {
        let new_rssi = mock_rand(seed, 20, 40);
        if new_rssi < state.pass_nadir_rssi {
            state.pass_nadir_rssi = new_rssi;
        }
        let sample = SignalSample {
            lap_id: state.lap_number,
            rssi: new_rssi,
            cross_flag: false,
            node_peak_rssi: 100,
            pass_peak_rssi: state.pass_peak_rssi,
            pass_nadir_rssi: state.pass_nadir_rssi,
            node_nadir_rssi: 20,
            loop_time: 1,
            history_flag: true,
            peak_rssi: new_rssi,
            peak_first_time: 0,
            peak_last_time: 0,
            nadir_rssi: new_rssi,
            nadir_first_time: 0,
            nadir_last_time: 0,
            read_time: None,
        };
        if mock_rand_pct(seed) < crossing_pct {
            state.lap_number += 1;
            state.is_crossing = true;
            state.pass_peak_rssi = 0;
        }
        let mut s = sample;
        s.history_flag = history_flag;
        s
    }
}

pub fn mock_rand(seed: &mut u64, lo: i64, hi: i64) -> i64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    lo + ((*seed >> 33) as i64).rem_euclid(hi - lo)
}

pub fn mock_rand_pct(seed: &mut u64) -> i64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 33) as i64).rem_euclid(100)
}


// ---------------------------------------------------------------------------
// Runtime mock node add/remove (MockInterface.py + server.py + RaceContext.py)
// ---------------------------------------------------------------------------

/// MockInterface.add_mock_nodes: appends `count` mock nodes after the ones
/// already present (each a fresh MockInterface._new_node state) and returns
/// the number added.  The seats already present keep their state.
pub fn add_mock_nodes(nodes: &mut Vec<MockNodeState>, count: usize) -> usize {
    nodes.reserve(count);
    for _ in 0..count {
        nodes.push(MockNodeState::new());
    }
    count
}

/// MockInterface.remove_mock_nodes: removes up to `count` mock nodes from the
/// end and returns the number removed.  The seats that remain keep their state.
pub fn remove_mock_nodes(nodes: &mut Vec<MockNodeState>, count: usize) -> usize {
    let removed = count.min(nodes.len());
    nodes.truncate(nodes.len() - removed);
    removed
}

/// Parses a config value the way Python's `int(data['value'] or 0)` does:
/// null/false/empty -> 0, bools -> 1/0, numbers -> truncating integer, numeric
/// strings -> integer; anything else -> None.
pub fn parse_int_value(value: &Value) -> Option<i64> {
    match value {
        Value::Null => Some(0),
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(0)
            } else {
                trimmed.parse::<i64>().ok()
            }
        }
        _ => None,
    }
}

/// The raw GENERAL.MOCK_NODES value from a parsed config.json (0 if absent).
pub fn config_mock_nodes_from_json(config: &Value) -> i64 {
    config
        .get("GENERAL")
        .and_then(|g| g.get("MOCK_NODES"))
        .and_then(parse_int_value)
        .unwrap_or(0)
}

/// The saved GENERAL.MOCK_NODES setting (0 when unset or invalid).
pub fn configured_mock_nodes(state: &SharedState) -> i64 {
    if let Some(v) = state
        .config_items
        .lock()
        .unwrap()
        .get("GENERAL_MOCK_NODES")
        .cloned()
    {
        return parse_int_value(&v).unwrap_or(0);
    }
    db::get_config_value(state, "GENERAL", "MOCK_NODES")
        .and_then(|v| parse_int_value(&v))
        .unwrap_or(0)
}

/// RaceContext.get_num_mock_nodes: the largest of the 'MOCK_NODES' setting
/// (or the given value), the minimum set at startup and the RH_NODES
/// environment variable, never below zero.
pub fn resolve_num_mock_nodes(config_value: i64, mock_nodes_min: usize, env_value: i64) -> usize {
    config_value
        .max(mock_nodes_min as i64)
        .max(env_value)
        .max(0) as usize
}

/// RaceContext.get_num_mock_nodes: reads 'config_value' (or the saved
/// 'MOCK_NODES' setting when None) and the 'RH_NODES' environment variable.
pub fn get_num_mock_nodes(state: &SharedState, config_value: Option<i64>) -> usize {
    let config_value = config_value.unwrap_or_else(|| configured_mock_nodes(state));
    let env_value = std::env::var("RH_NODES")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    resolve_num_mock_nodes(config_value, state.mock_nodes_min, env_value)
}

/// Number of mock nodes currently registered.  Real hardware nodes take the
/// leading seats (interface_mapper order); the remaining seats are mock nodes.
pub fn mock_node_count(state: &SharedState) -> usize {
    let hw_count = state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|hw| hw.num_nodes())
        .unwrap_or(0);
    state.node_count().saturating_sub(hw_count)
}

/// server.py apply_mock_nodes_change: adds or removes mock nodes to match the
/// mock-node count, without a restart; returns the number of mock nodes.
/// Other pages are refreshed to show the change, except the client with the
/// session id 'skip_sid' (if given).
pub fn apply_mock_nodes_change(
    state: &SharedState,
    skip_sid: Option<socketioxide::socket::Sid>,
) -> usize {
    let target_count = get_num_mock_nodes(state, None);
    let current_count = mock_node_count(state);
    if target_count == current_count {
        return current_count;
    }
    let added = target_count.saturating_sub(current_count);
    let removed = current_count.saturating_sub(target_count);
    let old_total = state.node_count();
    let new_total = old_total.saturating_add(added).saturating_sub(removed);

    // interface_mapper.set_mock_node_count + MockInterface.add_mock_nodes /
    // remove_mock_nodes: seats are added or removed at the end; the state of
    // the kept seats is preserved.
    {
        let mut mock = state.mock.lock().unwrap();
        if added > 0 {
            add_mock_nodes(&mut mock, added);
        } else {
            remove_mock_nodes(&mut mock, removed);
        }
        if mock.len() < new_total {
            mock.resize_with(new_total, MockNodeState::new);
        } else if mock.len() > new_total {
            mock.truncate(new_total);
        }
    }
    {
        let mut scan = state.scan.lock().unwrap();
        if scan.len() < new_total {
            scan.resize_with(new_total, crate::state::ScanState::default);
        } else {
            scan.truncate(new_total);
        }
    }
    {
        let mut race = state.race.lock().unwrap();
        if race.node_laps.len() < new_total {
            race.node_laps.resize_with(new_total, Vec::new);
        } else {
            race.node_laps.truncate(new_total);
        }
        if race.node_pilots.len() < new_total {
            race.node_pilots.resize(new_total, None);
        } else {
            race.node_pilots.truncate(new_total);
        }
    }
    state.set_node_count(new_total);

    apply_nodes_change(state, added, removed);
    tracing::info!(
        "Mock nodes changed from {} to {}; number of nodes now {}",
        current_count,
        target_count,
        state.node_count()
    );
    crate::socket::emit_refresh_page(state, skip_sid);
    target_count
}

/// server.py apply_nodes_change: updates the seats, race state and server
/// info after nodes were added or removed at runtime.
pub fn apply_nodes_change(state: &SharedState, added: usize, removed: usize) {
    // interface.add_callbacks()/reindex_nodes(): seats are the vector positions
    // in this build, and callbacks are wired to the plugin bridge events
    init_race_state(state);

    let payload = json!({
        "num_nodes": state.node_count(),
        "added": added,
        "removed": removed,
    });
    // Evt.NODES_CHANGE ('nodesChange'); socket clients receive it as
    // 'nodes_change'.
    crate::socket::broadcast(state, "nodes_change", payload.clone());
    crate::socket::emit_plugin_event(state, "nodesChange", &payload);
}

/// server.py init_race_state: expand the heats for the current node count,
/// resend the profile values, reset the current laps and rebuild the current
/// heat's seat assignments.
fn init_race_state(state: &SharedState) {
    expand_heats(state);

    // Send profile values to the nodes (on_set_profile(profile, emit_vals=False))
    let profile_id = db::with_db(state, |conn| db::current_profile_id(conn));
    crate::socket::apply_profile_for_nodes(state, profile_id);

    // Python: set_heat(initial_heat_id, force=True) rebuilds the seat pilots
    // from the heat_node rows for the current heat.
    let num_nodes = state.node_count();
    let current_heat = state.race.lock().unwrap().current_heat;
    let pilots = match current_heat {
        Some(heat_id) => {
            db::with_db(state, |conn| crate::socket::heat_node_pilots(conn, heat_id, num_nodes))
        }
        None => vec![None; num_nodes],
    };
    {
        let mut race = state.race.lock().unwrap();
        race.node_laps = vec![Vec::new(); num_nodes];
        race.node_pilots = pilots;
    }
}

/// server.py expand_heats: ensure every heat has enough slots for the current
/// number of nodes.
fn expand_heats(state: &SharedState) {
    let num_nodes = state.node_count();
    db::with_db(state, |conn| {
        let mut heats: Vec<i64> = Vec::new();
        if let Ok(mut stmt) = conn.prepare("SELECT id FROM heat") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, i64>(0)) {
                heats.extend(rows.flatten());
            }
        }
        for heat_id in heats {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM heat_node WHERE heat_id = ?1",
                    [heat_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            for _ in count..num_nodes as i64 {
                let id = db::next_heat_node_id(conn);
                let _ = conn.execute(
                    "INSERT INTO heat_node (id, heat_id, node_index, pilot_id, color, method, seed_rank, seed_id)
                     VALUES (?1, ?2, NULL, NULL, NULL, 0, NULL, NULL)",
                    rusqlite::params![id, heat_id],
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_csv_line_full_format() {
        // the hardware-interface log format incl. peak/nadir history columns
        let line = "12.5,3,1400,87,100,95,1000,T,80,20,91,60,55,25,80,75";
        let rec = parse_csv_line(line).expect("parses");
        let s = &rec.sample;
        assert_eq!(rec.read_time, Some(12.5));
        assert_eq!(s.lap_id, 3);
        assert_eq!(s.rssi, 87);
        assert!(s.cross_flag);
        assert_eq!(s.node_peak_rssi, 100);
        assert_eq!(s.pass_peak_rssi, 95);
        assert_eq!(s.loop_time, 1000);
        assert_eq!(s.pass_nadir_rssi, 80);
        assert_eq!(s.node_nadir_rssi, 20);
        assert_eq!(s.peak_rssi, 91);
        assert_eq!(s.peak_first_time, 60);
        assert_eq!(s.peak_last_time, 55);
        assert_eq!(s.nadir_rssi, 25);
        assert_eq!(s.nadir_first_time, 80);
        assert_eq!(s.nadir_last_time, 75);
        assert!(s.history_flag);
        // malformed lines are rejected
        assert!(parse_csv_line("bad,line").is_none());
        assert!(parse_csv_line("1,2,3,nope,5,6,7,F,8,9,10,11,12,13,14,15").is_none());
        // missing read time still parses (untimed replay)
        let rec = parse_csv_line(",3,1400,87,100,95,1000,T,80,20,91,60,55,25,80,75").unwrap();
        assert_eq!(rec.read_time, None);
    }

    #[test]
    fn provider_selection_from_setting() {
        // numbered settings and names both resolve; unknown falls back to none
        assert!(matches!(provider_from_setting("0"), MockProvider::NoSignal));
        assert!(matches!(provider_from_setting("junk"), MockProvider::NoSignal));
        match provider_from_setting("2") {
            MockProvider::Simulated(sim) => {
                assert!(!sim.pass_peak_only);
                assert!(sim.history_flag);
            }
            _ => panic!("setting 2 must be simulated"),
        }
        match provider_from_setting("3") {
            MockProvider::Simulated(sim) => {
                assert!(sim.pass_peak_only);
                assert!(!sim.history_flag); // pass-peak-only: no history
            }
            _ => panic!("setting 3 must be simulated pass-peak-only"),
        }
        match provider_from_setting("4") {
            MockProvider::Simulated(sim) => {
                assert!(sim.pass_peak_only);
                assert!(sim.history_flag);
            }
            _ => panic!("setting 4 must be simulated pass-peak-only+history"),
        }
    }

    #[test]
    fn marshal_types_match_python() {
        assert_eq!(MockProvider::NoSignal.marshal_type(), 0); // FULL_RSSI
        assert_eq!(MockProvider::ReplayCsv(Vec::new()).marshal_type(), 0);
        let sim_full = MockProvider::Simulated(SimulatedState {
            pass_peak_only: false,
            history_flag: true,
            state: std::collections::HashMap::new(),
        });
        assert_eq!(sim_full.marshal_type(), 0);
        let sim_hybrid = MockProvider::Simulated(SimulatedState {
            pass_peak_only: true,
            history_flag: true,
            state: std::collections::HashMap::new(),
        });
        assert_eq!(sim_hybrid.marshal_type(), 1); // HYBRID_PASS_PEAK_RSSI
        let sim_ppo = MockProvider::Simulated(SimulatedState {
            pass_peak_only: true,
            history_flag: false,
            state: std::collections::HashMap::new(),
        });
        assert_eq!(sim_ppo.marshal_type(), 2); // PASS_PEAK_ONLY
    }

    #[test]
    fn simulated_read_generates_history_and_lap_advances() {
        let _sim = SimulatedState {
            pass_peak_only: false,
            history_flag: true,
            state: std::collections::HashMap::new(),
        };
        let mut state = SimState {
            lap_number: 0,
            is_crossing: false,
            pass_peak_rssi: 0,
            pass_nadir_rssi: 100,
        };
        let mut seed = 12345u64;
        let mut saw_pass_start = false;
        for _ in 0..2000 {
            let s = simulated_read(&mut state, &mut seed, 5, true);
            // history events ride every reading (peak == current rssi)
            if s.history_flag {
                assert_eq!(s.peak_rssi, s.rssi);
                assert_eq!(s.nadir_rssi, s.rssi);
            }
            if s.cross_flag {
                saw_pass_start = true;
                assert!(s.rssi >= 60 && s.rssi < 150);
            } else {
                assert!(s.rssi >= 20 && s.rssi < 40);
            }
        }
        assert!(saw_pass_start, "crossings must occur within 2000 readings");
        assert!(state.lap_number > 0, "laps must advance within 2000 readings");
        // pass-peak-only provider: no history flag
        let s = simulated_read(&mut state, &mut seed, 5, false);
        assert!(!s.history_flag);
    }

    #[test]
    fn load_replay_missing_file_is_none() {
        assert!(load_replay("/nonexistent/mock_data_1.csv").is_none());
    }

    #[test]
    fn add_and_remove_mock_nodes_keep_kept_seat_state() {
        let mut nodes = vec![
            MockNodeState::new(),
            MockNodeState::new(),
            MockNodeState::new(),
        ];
        nodes[0].current_rssi = 77;
        nodes[0].loop_time = 42;
        nodes[0].lap_number = 5;
        nodes[1].crossing_flag = true;
        nodes[1].pass_peak_rssi = 91;
        nodes[2].pass_nadir_rssi = 33;

        // add_mock_nodes appends new seats at the end; existing state stays
        assert_eq!(add_mock_nodes(&mut nodes, 2), 2);
        assert_eq!(nodes.len(), 5);
        assert_eq!(nodes[0].current_rssi, 77);
        assert_eq!(nodes[0].loop_time, 42);
        assert_eq!(nodes[0].lap_number, 5);
        assert!(nodes[1].crossing_flag);
        assert_eq!(nodes[1].pass_peak_rssi, 91);
        assert_eq!(nodes[2].pass_nadir_rssi, 33);
        // new nodes have fresh MockNodeState defaults
        assert_eq!(nodes[3].current_rssi, 0);
        assert_eq!(nodes[3].loop_time, 1);
        assert_eq!(nodes[4].current_rssi, 0);
        assert_eq!(nodes[4].pass_nadir_rssi, 100);

        // remove_mock_nodes removes from the end; the kept seats keep state
        assert_eq!(remove_mock_nodes(&mut nodes, 2), 2);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].current_rssi, 77);
        assert!(nodes[1].crossing_flag);
        assert_eq!(nodes[2].pass_nadir_rssi, 33);

        // removing more than are present removes what is there
        assert_eq!(remove_mock_nodes(&mut nodes, 10), 3);
        assert!(nodes.is_empty());

        // adding zero is a no-op
        assert_eq!(add_mock_nodes(&mut nodes, 0), 0);
        assert!(nodes.is_empty());
    }

    #[test]
    fn get_num_mock_nodes_is_largest_of_config_minimum_and_env() {
        // RaceContext.get_num_mock_nodes: config value, startup minimum and
        // RH_NODES are floored; the result is never negative.
        assert_eq!(resolve_num_mock_nodes(12, 8, 8), 12);
        assert_eq!(resolve_num_mock_nodes(3, 8, 8), 8);
        assert_eq!(resolve_num_mock_nodes(0, 8, 0), 8);
        assert_eq!(resolve_num_mock_nodes(0, 0, 0), 0);
        assert_eq!(resolve_num_mock_nodes(5, 0, 8), 8);
        assert_eq!(resolve_num_mock_nodes(-4, 0, 0), 0);
    }

    #[test]
    fn config_int_parsing_matches_python_int() {
        assert_eq!(parse_int_value(&json!(12)), Some(12));
        assert_eq!(parse_int_value(&json!("3")), Some(3));
        assert_eq!(parse_int_value(&json!(" 4 ")), Some(4));
        assert_eq!(parse_int_value(&json!(3.9)), Some(3));
        assert_eq!(parse_int_value(&json!(null)), Some(0));
        assert_eq!(parse_int_value(&json!("")), Some(0));
        assert_eq!(parse_int_value(&json!(false)), Some(0));
        assert_eq!(parse_int_value(&json!(true)), Some(1));
        assert_eq!(parse_int_value(&json!("junk")), None);
        assert_eq!(
            config_mock_nodes_from_json(&json!({"GENERAL": {"MOCK_NODES": 12}})),
            12
        );
        assert_eq!(config_mock_nodes_from_json(&json!({"GENERAL": {}})), 0);
    }
}