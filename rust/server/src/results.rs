//! Leaderboard calculation, ported from Results.py.
//!
//! Row and meta structures match the captured reference payload
//! (rust/tests/reference_payloads.json) generated from the Python server.

use crate::db;
use serde::Serialize;
use serde_json::{json, Map, Value};

pub struct FormatInfo {
    pub win_condition: i64,
    pub start_behavior: i64,
    pub team_racing_mode: i64,
}

impl FormatInfo {
    pub fn from_conn(conn: &rusqlite::Connection, format_id: i64) -> Self {
        let (wc, sb, trm) = conn
            .query_row(
                "SELECT win_condition, start_behavior, team_racing_mode FROM race_format WHERE id = ?1",
                [format_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            )
            .unwrap_or((1, 0, 0));
        FormatInfo {
            win_condition: wc,
            start_behavior: sb,
            team_racing_mode: trm,
        }
    }
}


/// One pilot's crossing data for leaderboard calculation.
pub struct PilotLaps {
    pub pilot_id: Option<i64>,
    pub callsign: String,
    pub team_name: Option<String>,
    pub node: usize,
    /// All crossings, including the initial crossing (lap 0).
    /// (lap_time ms, lap_time_stamp ms since race start)
    pub crossings: Vec<(f64, f64)>,
}

const START_BEHAVIOR_FIRST_LAP: i64 = 1;

/// Calculates the full leaderboard structure for the given pilot laps.
pub fn calc_leaderboard(
    pilots: &[PilotLaps],
    format: &FormatInfo,
    round_num: i64,
    heat_id: Option<i64>,
    heat_displayname: &str,
    consecutives_count: i64,
) -> Value {
    let start_behavior_first_lap = format.start_behavior == START_BEHAVIOR_FIRST_LAP;

    let mut rows: Vec<Value> = Vec::new();
    for p in pilots {
        let crossings = &p.crossings;
        let (total_laps, lap_times): (i64, Vec<f64>) = if !crossings.is_empty() {
            if start_behavior_first_lap {
                (crossings.len() as i64, crossings.iter().map(|c| c.0).collect())
            } else {
                (
                    crossings.len() as i64 - 1,
                    crossings.iter().skip(1).map(|c| c.0).collect(),
                )
            }
        } else {
            (0, Vec::new())
        };

        let total_time: f64 = crossings.iter().map(|c| c.0).sum();
        let mut total_time_laps = total_time;
        if crossings.len() != lap_times.len() && !crossings.is_empty() {
            total_time_laps -= crossings[0].0;
        }

        let mut row = Map::new();
        row.insert("pilot_id".into(), json!(p.pilot_id));
        row.insert("callsign".into(), json!(p.callsign));
        row.insert("team_name".into(), json!(p.team_name));
        row.insert("laps".into(), json!(total_laps));
        row.insert(
            "starts".into(),
            json!(if !crossings.is_empty() { 1 } else { 0 }),
        );
        row.insert("node".into(), json!(p.node as i64));

        let source = json!({
            "round": round_num,
            "heat": heat_id,
            "displayname": heat_displayname,
        });

        if total_laps > 0 {
            let last_lap = lap_times[lap_times.len() - 1];
            let average_lap = total_time_laps / total_laps as f64;
            let fastest_lap = lap_times.iter().cloned().fold(f64::INFINITY, f64::min);

            // best consecutive-lap window of up to consecutives_count laps:
            // candidate windows sorted by (-laps, time); the winner's time is
            // the SUM of its lap times (matching Results.py)
            let mut all_consecutives: Vec<(i64, f64, Option<i64>)> = Vec::new(); // (laps, time, lap_index)
            let n = lap_times.len() as i64;
            if n <= consecutives_count {
                all_consecutives.push((n, total_time_laps, None));
            } else {
                for start in 0..=(n - consecutives_count) {
                    let window: Vec<f64> =
                        lap_times[start as usize..(start + consecutives_count) as usize].to_vec();
                    all_consecutives.push((
                        consecutives_count,
                        window.iter().sum(),
                        Some(start),
                    ));
                }
            }
            all_consecutives.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then((b.1 == 0.0).cmp(&(a.1 == 0.0)))
                    .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            });
            let best = &all_consecutives[0];

            let fastest_idx = lap_times
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(i, _)| i)
                .unwrap_or(0);

            let mut fastest_source = source.clone();
            fastest_source["lap"] = json!(fastest_idx as i64 + 1);

            let cons_start = best.2.unwrap_or(0) + 1;
            let cons_end = cons_start + best.0 - 1;
            let cons_source = json!({
                "round": round_num,
                "heat": heat_id,
                "displayname": heat_displayname,
                "lap_start": cons_start,
                "lap_end": cons_end,
            });

            row.insert("last_lap".into(), json!(db::format_time_to_str(last_lap)));
            row.insert("average_lap".into(), json!(db::format_time_to_str(average_lap)));
            row.insert("fastest_lap".into(), json!(db::format_time_to_str(fastest_lap)));
            row.insert("consecutives".into(), json!(db::format_time_to_str(best.1)));
            row.insert("consecutives_base".into(), json!(best.0));
            row.insert("consecutive_lap_start".into(), json!(best.2));
            row.insert("fastest_lap_source".into(), fastest_source);
            row.insert("consecutives_source".into(), cons_source);
            row.insert("total_time".into(), json!(db::format_time_to_str(total_time)));
            row.insert("total_time_laps".into(), json!(db::format_time_to_str(total_time_laps)));
            row.insert("total_time_raw".into(), json!(round3(total_time)));
            row.insert("total_time_laps_raw".into(), json!(round3(total_time_laps)));
            row.insert("average_lap_raw".into(), json!(round3(average_lap)));
            row.insert("fastest_lap_raw".into(), json!(fastest_lap));
            row.insert("consecutives_raw".into(), json!(round3(best.1)));
            row.insert("last_lap_raw".into(), json!(last_lap));
        } else {
            // zero-lap rows still carry the first-crossing time as
            // total_time (characterized Python behavior: position is
            // assigned when total_time_raw > 0)
            row.insert("last_lap".into(), Value::Null);
            row.insert("average_lap".into(), json!(0));
            row.insert("fastest_lap".into(), json!(0));
            row.insert("fastest_lap_source".into(), Value::Null);
            row.insert("consecutives_source".into(), Value::Null);
            row.insert("consecutives".into(), Value::Null);
            row.insert("consecutives_base".into(), json!(0));
            row.insert("consecutive_lap_start".into(), Value::Null);
            row.insert("total_time".into(), json!(db::format_time_to_str(total_time)));
            row.insert("total_time_laps".into(), json!(db::format_time_to_str(total_time_laps)));
            row.insert("total_time_raw".into(), json!(round3(total_time)));
            row.insert("total_time_laps_raw".into(), json!(round3(total_time_laps)));
            row.insert("average_lap_raw".into(), json!(0));
            // characterized: fastest_lap_raw is 0 for zero-lap rows while
            // last_lap_raw stays null
            row.insert("fastest_lap_raw".into(), json!(0));
            row.insert("last_lap_raw".into(), Value::Null);
        }

        row.insert("top_speed".into(), Value::Null);
        row.insert("speed_total".into(), json!(0.0));
        row.insert("speed_count".into(), json!(0));
        row.insert("top_speed_source".into(), Value::Null);

        rows.push(Value::Object(row));
    }

    // --- by_race_time: (-laps, total_time), ranking with tie + behind ---
    let mut by_race_time = rows.clone();
    by_race_time.sort_by(|a, b| {
        let la = a["laps"].as_i64().unwrap_or(0);
        let lb = b["laps"].as_i64().unwrap_or(0);
        lb.cmp(&la).then(
            raw_or_inf(&a["total_time_raw"]).partial_cmp(&raw_or_inf(&b["total_time_raw"]))
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    rank_rows(&mut by_race_time, &["laps", "total_time_raw"], "position");
    let leader_laps = by_race_time
        .first()
        .and_then(|r| r["laps"].as_i64())
        .unwrap_or(0);
    for row in by_race_time.iter_mut() {
        let laps = row["laps"].as_i64().unwrap_or(0);
        row["behind"] = json!(leader_laps - laps);
    }

    // --- by_fastest_lap ---
    let mut by_fastest_lap = rows.clone();
    by_fastest_lap.sort_by(|a, b| {
        let fa = raw_or_inf(&a["fastest_lap_raw"]);
        let fb = raw_or_inf(&b["fastest_lap_raw"]);
        fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal).then(
            raw_or_inf(&a["total_time_raw"])
                .partial_cmp(&raw_or_inf(&b["total_time_raw"]))
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    rank_rows(&mut by_fastest_lap, &["fastest_lap_raw"], "position");

    // --- by_consecutives: (-base, time, -laps, total_time) ---
    let mut by_consecutives = rows.clone();
    by_consecutives.sort_by(|a, b| {
        let ba = a["consecutives_base"].as_i64().unwrap_or(0);
        let bb = b["consecutives_base"].as_i64().unwrap_or(0);
        bb.cmp(&ba)
            .then(
                raw_or_inf(&a["consecutives_raw"])
                    .partial_cmp(&raw_or_inf(&b["consecutives_raw"]))
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then({
                let la = a["laps"].as_i64().unwrap_or(0);
                let lb2 = b["laps"].as_i64().unwrap_or(0);
                lb2.cmp(&la)
            })
            .then(
                raw_or_inf(&a["total_time_raw"])
                    .partial_cmp(&raw_or_inf(&b["total_time_raw"]))
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    rank_rows(&mut by_consecutives, &["consecutives_base", "consecutives_raw"], "position");

    // fastest-race-lap meta (phonetic time uses the leading-space format)
    let fastest_race_lap_data = if !by_fastest_lap.is_empty()
        && by_fastest_lap[0]["laps"].as_i64().unwrap_or(0) > 0
    {
        let lead = &by_fastest_lap[0];
        let phonetic_time = phonetic_time_str(lead["fastest_lap_raw"].as_f64().unwrap_or(0.0));
        let callsign = lead["callsign"].as_str().unwrap_or("").to_string();
        let fastest_formatted = lead["fastest_lap"].as_str().unwrap_or("").to_string();
        json!({
            "phonetic": [callsign.to_lowercase(), phonetic_time],
            "text": [callsign, fastest_formatted],
            "source": lead["fastest_lap_source"].clone(),
        })
    } else {
        Value::Null
    };

    json!({
        "by_race_time": by_race_time,
        "by_fastest_lap": by_fastest_lap,
        "by_consecutives": by_consecutives,
        "meta": {
            "primary_leaderboard": "by_race_time",
            "win_condition": format.win_condition,
            "team_racing_mode": format.team_racing_mode,
            "start_behavior": format.start_behavior,
            "consecutives_count": consecutives_count,
            "fastest_race_lap_data": fastest_race_lap_data,
        },
    })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}


fn raw_or_inf(v: &Value) -> f64 {
    match v.as_f64() {
        Some(x) if x > 0.0 => x,
        _ => f64::INFINITY,
    }
}

/// Assigns 1-based positions; equal adjacent tie-key values share a position
/// (matching Results.py); rows with no time get no position.
fn rank_rows(rows: &mut [Value], tie_keys: &[&str], pos_key: &str) {
    let mut last_pos: Option<i64> = None;
    let mut prev: Option<Vec<Value>> = None;
    for (i, row) in rows.iter_mut().enumerate() {
        let has_time = row
            .get("total_time_raw")
            .and_then(|v| v.as_f64())
            .map(|v| v > 0.0)
            .unwrap_or(false);
        let cur: Vec<Value> = tie_keys.iter().map(|k| row[*k].clone()).collect();
        let pos = if !has_time {
            None
        } else if prev.as_ref() == Some(&cur) {
            last_pos
        } else {
            Some(i as i64 + 1)
        };
        row[pos_key] = json!(pos);
        last_pos = pos;
        prev = Some(cur);
    }
}

/// Phonetic time format ('{m} {s}.{d}'), including the leading-space quirk
/// when minutes are empty (' 1.3').
pub(crate) fn phonetic_time_str(millis: f64) -> String {
    let millis = millis as i64;
    let sign = if millis < 0 { "-" } else { "" };
    let millis = millis.abs();
    let minutes = millis / 60000;
    let seconds = (millis % 60000) / 1000;
    let tenths = (millis % 1000) / 100;
    if minutes <= 0 {
        format!("{} {} {}.{}", sign, "", seconds, tenths)
    } else {
        format!("{}{} {:02}.{}", sign, minutes, seconds, tenths)
    }
}

// ---------------------------------------------------------------------------
// Gap info (Python: src/server/Results.py class LapInfo / def get_gap_info)
// ---------------------------------------------------------------------------

/// WinCondition values (RHRace.py).
const WIN_CONDITION_FIRST_TO_LAP_X: i64 = 2;
const WIN_CONDITION_FASTEST_LAP: i64 = 3;
const WIN_CONDITION_FASTEST_CONSECUTIVE: i64 = 4;

/// Python truthiness for the JSON values leaderboard rows contain.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Numeric value of a JSON field, treating null/missing as zero
/// (Python's `x or 0` in `get_gap_info`).
fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

/// `int(round(x, 0))` in Python: ties round to the nearest even integer.
fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `str(x)` for the JSON scalars used in leaderboard rows.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Python Results.LapInfo.race: race-wide gap information.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LapRaceInfo {
    pub total_pilots: Option<i64>,
    pub lap_max: Option<i64>,
    pub consecutives_base: Option<i64>,
    pub win_condition: Option<i64>,
    pub best_lap: Option<i64>,
    pub best_lap_callsign: Option<String>,
    pub split_count: Option<i64>,
}

/// Python Results.LapInfo.current: the requesting seat's own race state.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LapCurrentInfo {
    pub pilot_id: Option<i64>,
    pub seat: Option<i64>,
    pub position: Option<i64>,
    pub callsign: Option<String>,
    pub lap_number: Option<i64>,
    pub last_lap_time: Option<i64>,
    pub total_time: Option<i64>,
    pub total_time_laps: Option<i64>,
    pub consecutives: Option<i64>,
    pub consecutives_base: Option<i64>,
    pub is_best_lap: Option<bool>,
    /// race.get_lap_results()['node_index'][seat_index] (the per-node entry
    /// built by RHRace.build_laps_list).
    pub lap_list: Option<Value>,
}

/// Python Results.LapInfo.next_rank: the next faster pilot.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LapNextRankInfo {
    pub pilot_id: Option<i64>,
    pub seat: Option<i64>,
    pub position: Option<i64>,
    pub callsign: Option<String>,
    pub diff_time: Option<i64>,
    pub lap_number: Option<i64>,
    pub last_lap_time: Option<i64>,
    pub total_time: Option<i64>,
}

/// Python Results.LapInfo.first_rank: the race leader.  `diff_time` is set by
/// get_gap_info (Python assigns it on the instance even though the nested
/// class does not declare it).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LapFirstRankInfo {
    pub pilot_id: Option<i64>,
    pub seat: Option<i64>,
    pub position: Option<i64>,
    pub callsign: Option<String>,
    pub diff_time: Option<i64>,
    pub lap_number: Option<i64>,
    pub last_lap_time: Option<i64>,
    pub total_time: Option<i64>,
}

/// Python Results.LapInfo: the OSD current-lap gap structure.  Each LapInfo
/// owns four separate instance objects (race/current/next_rank/first_rank);
/// the upstream fix turned the old shared class attributes into real
/// per-instance fields, which the Rust structs do by construction.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LapInfo {
    pub race: LapRaceInfo,
    pub current: LapCurrentInfo,
    pub next_rank: LapNextRankInfo,
    pub first_rank: LapFirstRankInfo,
}

impl LapInfo {
    /// The nested-object JSON form of the LapInfo attributes (what the
    /// `raceLapRecorded` event carries).  Python's `toJSON()` wraps each
    /// object's `__dict__` in a JSON string for `__repr__`; plugins read the
    /// attributes directly, so the wire form is the nested objects.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Snapshot of the race context that Results.get_gap_info reads from
/// `racecontext`, kept as plain values so the calculation is unit-testable.
pub struct GapInfoContext {
    /// race.format.win_condition
    pub win_condition: i64,
    /// race.format.number_laps_win (0 when unset)
    pub number_laps_win: i64,
    /// rhdata.get_optionInt('consecutivesCount', 3)
    pub consecutives_count: i64,
    /// race.results: the calc_leaderboard output (by_race_time,
    /// by_fastest_lap, by_consecutives).
    pub results: Value,
    /// race.get_lap_results()['node_index']: one entry per seat.
    pub lap_list: Vec<Value>,
    /// Connected split-mode secondaries (cluster.secondaries where
    /// isSplitMode and lastContactTime > 0).
    pub split_count: i64,
}

/// Ports Results.get_gap_info(racecontext, seat_index): assembles the current
/// lap information for the OSD.
///
/// Returns None when the seat is not in the selected leaderboard (Python logs
/// and returns None).  Python's trailing `filters.run_filters(Flt.GAP_INFO,
/// pass_info)` plugin-filter hook has no Rust counterpart; the LapInfo is
/// returned directly.
pub fn get_gap_info(ctx: &GapInfoContext, seat_index: usize) -> Option<LapInfo> {
    let win_condition = ctx.win_condition;
    let consecutives_count = ctx.consecutives_count;

    // select correct results
    let leaderboard = if win_condition == WIN_CONDITION_FASTEST_CONSECUTIVE {
        ctx.results.get("by_consecutives")
    } else if win_condition == WIN_CONDITION_FASTEST_LAP {
        ctx.results.get("by_fastest_lap")
    } else {
        // WinCondition.MOST_LAPS
        // WinCondition.FIRST_TO_LAP_X
        // WinCondition.NONE
        ctx.results.get("by_race_time")
    };
    let leaderboard = leaderboard.and_then(|v| v.as_array())?;

    // get this seat's results
    let mut rank_index = None;
    let mut result: Option<&Value> = None;
    for (index, row) in leaderboard.iter().enumerate() {
        if row.get("node").and_then(|v| v.as_i64()) == Some(seat_index as i64) {
            rank_index = Some(index);
            result = Some(row);
            break;
        }
    }
    let (Some(rank_index), Some(result)) = (rank_index, result) else {
        // Python: logger.debug('Failed to find results: Node not in result list')
        return None;
    };

    // check for best lap
    let is_best_lap = result["fastest_lap_raw"] == result["last_lap_raw"];

    let position_value = &result["position"];
    let position_is_int = position_value.is_i64() || position_value.is_u64();
    let position = position_value.as_i64();

    // get the next faster results
    let mut next_rank_split: Option<f64> = None;
    let next_rank_split_result: Option<&Value>;
    if position_is_int && position.unwrap_or(0) > 1 {
        next_rank_split_result = Some(&leaderboard[rank_index - 1]);

        if let Some(next) = next_rank_split_result {
            if truthy(&next["total_time_raw"]) {
                if win_condition == WIN_CONDITION_FASTEST_CONSECUTIVE {
                    if truthy(&next["consecutives_raw"])
                        && next["consecutives_base"].as_i64() == Some(consecutives_count)
                    {
                        next_rank_split =
                            Some(num(&result["consecutives_raw"]) - num(&next["consecutives_raw"]));
                    }
                } else if win_condition == WIN_CONDITION_FASTEST_LAP {
                    if truthy(&next["fastest_lap_raw"]) {
                        next_rank_split =
                            Some(num(&result["last_lap_raw"]) - num(&next["fastest_lap_raw"]));
                    }
                } else {
                    // WinCondition.MOST_LAPS
                    // WinCondition.FIRST_TO_LAP_X
                    next_rank_split =
                        Some(num(&result["total_time_raw"]) - num(&next["total_time_raw"]));
                }
            }
        }
    } else {
        // check split to self
        next_rank_split_result = Some(&leaderboard[rank_index]);

        if win_condition == WIN_CONDITION_FASTEST_CONSECUTIVE
            || win_condition == WIN_CONDITION_FASTEST_LAP
        {
            if let Some(next) = next_rank_split_result {
                if truthy(&next["fastest_lap_raw"])
                    && num(&result["last_lap_raw"]) > num(&next["fastest_lap_raw"])
                {
                    next_rank_split =
                        Some(num(&result["last_lap_raw"]) - num(&next["fastest_lap_raw"]));
                }
            }
        }
    }

    // get the fastest result
    let mut first_rank_split: Option<f64> = None;
    let mut first_rank_split_result: Option<&Value> = None;
    if position_is_int && position.unwrap_or(0) > 2 {
        first_rank_split_result = leaderboard.first();

        if let Some(first) = first_rank_split_result {
            if truthy(&first["total_time_raw"]) {
                if win_condition == WIN_CONDITION_FASTEST_CONSECUTIVE
                    && result["consecutives_base"].as_i64() == Some(consecutives_count)
                {
                    if truthy(&first["consecutives_raw"]) {
                        first_rank_split = Some(
                            num(&result["consecutives_raw"]) - num(&first["consecutives_raw"]),
                        );
                    }
                } else if win_condition == WIN_CONDITION_FASTEST_LAP {
                    if truthy(&first["fastest_lap_raw"]) {
                        first_rank_split =
                            Some(num(&result["last_lap_raw"]) - num(&first["fastest_lap_raw"]));
                    }
                } else {
                    // WinCondition.MOST_LAPS
                    // WinCondition.FIRST_TO_LAP_X
                    first_rank_split =
                        Some(num(&result["total_time_raw"]) - num(&first["total_time_raw"]));
                }
            }
        }
    }

    // Set up output objects
    let mut info = LapInfo::default();

    // Race
    info.race.total_pilots = Some(leaderboard.len() as i64);
    info.race.lap_max = None;
    if win_condition == WIN_CONDITION_FIRST_TO_LAP_X && ctx.number_laps_win != 0 {
        info.race.lap_max = Some(ctx.number_laps_win);
    }
    info.race.consecutives_base = Some(consecutives_count);
    info.race.win_condition = Some(win_condition);

    let best_lap_result = leaderboard
        .iter()
        .filter(|r| truthy(&r["fastest_lap_raw"]))
        .min_by(|a, b| {
            num(&a["fastest_lap_raw"])
                .partial_cmp(&num(&b["fastest_lap_raw"]))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    if let Some(best) = best_lap_result {
        info.race.best_lap = Some(py_round(num(&best["fastest_lap_raw"])));
        info.race.best_lap_callsign = Some(py_str(&best["callsign"]));
    } else {
        info.race.best_lap = None;
        info.race.best_lap_callsign = None;
    }

    // count connected split secondaries
    info.race.split_count = Some(ctx.split_count);

    // Current pilot
    info.current.lap_list = ctx.lap_list.get(seat_index).cloned();
    info.current.pilot_id = result["pilot_id"].as_i64();
    info.current.seat = Some(seat_index as i64);
    info.current.position = Some(position.unwrap_or(0));
    info.current.callsign = Some(py_str(&result["callsign"]));
    info.current.lap_number = None;
    info.current.last_lap_time = None;
    info.current.total_time = Some(py_round(num(&result["total_time_raw"])));
    info.current.total_time_laps = Some(py_round(num(&result["total_time_laps_raw"])));
    info.current.consecutives = None;
    info.current.is_best_lap = Some(is_best_lap);

    if truthy(&result["laps"]) {
        info.current.lap_number = Some(result["laps"].as_i64().unwrap_or(0));
        info.current.last_lap_time = Some(py_round(num(&result["last_lap_raw"])));
    } else {
        info.current.lap_number = Some(0);
        info.current.last_lap_time = Some(py_round(num(&result["total_time_raw"])));
        info.current.is_best_lap = Some(false);
    }

    if truthy(&result["consecutives"]) {
        info.current.consecutives = Some(py_round(num(&result["consecutives_raw"])));
        info.current.consecutives_base = Some(py_round(num(&result["consecutives_base"])));
    }

    // Next faster pilot
    if let Some(split) = next_rank_split.filter(|split| *split != 0.0) {
        if let Some(next) = next_rank_split_result {
            info.next_rank.pilot_id = next["pilot_id"].as_i64();
            info.next_rank.seat = Some(next["node"].as_i64().unwrap_or(0));
            info.next_rank.position = None;
            info.next_rank.callsign = Some(py_str(&next["callsign"]));
            info.next_rank.diff_time = Some(py_round(split));
            info.next_rank.lap_number = next["laps"].as_i64();
            info.next_rank.last_lap_time = None;
            info.next_rank.total_time = Some(py_round(num(&next["total_time_raw"])));

            if truthy(&next["position"]) {
                info.next_rank.position = Some(next["position"].as_i64().unwrap_or(0));

                if next["laps"].as_i64().unwrap_or(0) < 1 {
                    info.next_rank.last_lap_time = Some(py_round(num(&next["total_time_raw"])));
                } else {
                    info.next_rank.last_lap_time = Some(py_round(num(&next["last_lap_raw"])));
                }
            }
        }
    }

    // Race Leader
    if let Some(split) = first_rank_split.filter(|split| *split != 0.0) {
        if let Some(first) = first_rank_split_result {
            info.first_rank.pilot_id = first["pilot_id"].as_i64();
            info.first_rank.seat = Some(first["node"].as_i64().unwrap_or(0));
            info.first_rank.position = None;
            info.first_rank.callsign = Some(py_str(&first["callsign"]));
            info.first_rank.diff_time = Some(py_round(split));
            info.first_rank.lap_number = first["laps"].as_i64();
            info.first_rank.last_lap_time = None;
            info.first_rank.total_time = Some(py_round(num(&first["total_time_raw"])));

            if truthy(&first["position"]) {
                info.first_rank.position = Some(first["position"].as_i64().unwrap_or(0));

                if first["laps"].as_i64().unwrap_or(0) < 1 {
                    info.first_rank.last_lap_time = Some(py_round(num(&first["total_time_raw"])));
                } else {
                    info.first_rank.last_lap_time = Some(py_round(num(&first["last_lap_raw"])));
                }
            }
        }
    }

    Some(info)
}

/// Live-state wrapper for Results.get_gap_info(racecontext, seat_index):
/// snapshots the current leaderboard, per-node lap list, format win condition,
/// consecutivesCount option and connected split count, then runs the pure
/// calculation.
pub fn get_gap_info_for_state(
    state: &crate::state::SharedState,
    seat_index: usize,
) -> Option<LapInfo> {
    let leaderboard_payload = crate::socket::build_current_leaderboard_for(state);
    let results = leaderboard_payload
        .get("current")
        .and_then(|c| c.get("leaderboard"))
        .cloned()
        .unwrap_or(Value::Null);

    let (lap_list, win_condition, number_laps_win, consecutives_count) =
        crate::db::with_db(state, |conn| {
            let (lap_list, format_id) = {
                let race = state.race.lock().unwrap();
                let laps = crate::payloads::build_current_laps(conn, &race);
                (
                    laps["current"]["node_index"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                    race.format_id,
                )
            };
            let (win_condition, number_laps_win) = conn
                .query_row(
                    "SELECT win_condition, number_laps_win FROM race_format WHERE id = ?1",
                    [format_id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .unwrap_or((0, 0));
            let consecutives_count = crate::db::get_option_int(conn, "consecutivesCount", 3);
            (lap_list, win_condition, number_laps_win, consecutives_count)
        });

    let split_count = state
        .cluster
        .get()
        .map(|cluster| cluster.split_count())
        .unwrap_or(0);

    let ctx = GapInfoContext {
        win_condition,
        number_laps_win,
        consecutives_count,
        results,
        lap_list,
        split_count,
    };
    get_gap_info(&ctx, seat_index)
}

#[cfg(test)]
mod gap_info_tests {
    use super::*;

    /// Builds crossings from the first-crossing time and the completed lap
    /// times (lap_time, lap_time_stamp in ms).
    fn crossings(first: f64, laps: &[f64]) -> Vec<(f64, f64)> {
        let mut out = Vec::with_capacity(laps.len() + 1);
        let mut stamp = first;
        out.push((first, first));
        for &lap in laps {
            stamp += lap;
            out.push((lap, stamp));
        }
        out
    }

    fn pilot(id: i64, callsign: &str, node: usize, first: f64, laps: &[f64]) -> PilotLaps {
        PilotLaps {
            pilot_id: Some(id),
            callsign: callsign.to_string(),
            team_name: None,
            node,
            crossings: crossings(first, laps),
        }
    }

    fn pilot_no_crossings(id: i64, callsign: &str, node: usize) -> PilotLaps {
        PilotLaps {
            pilot_id: Some(id),
            callsign: callsign.to_string(),
            team_name: None,
            node,
            crossings: Vec::new(),
        }
    }

    fn board(win_condition: i64, pilots: &[PilotLaps], consecutives_count: i64) -> Value {
        let fmt = FormatInfo {
            win_condition,
            start_behavior: 0,
            team_racing_mode: 0,
        };
        calc_leaderboard(pilots, &fmt, 1, Some(1), "Heat 1", consecutives_count)
    }

    fn ctx(win_condition: i64, results: Value, lap_list: Vec<Value>) -> GapInfoContext {
        GapInfoContext {
            win_condition,
            number_laps_win: 0,
            consecutives_count: 3,
            results,
            lap_list,
            split_count: 0,
        }
    }

    #[test]
    fn gap_info_race_time_positions_and_gaps() {
        let pilots = vec![
            pilot(1, "Ace", 0, 1000.0, &[1000.0, 1000.0]),
            pilot(2, "Bee", 1, 1200.0, &[1100.0, 1200.0]),
            pilot(3, "Cee", 2, 1500.0, &[1200.0, 1300.0]),
        ];
        let results = board(1, &pilots, 3);
        let lap_list = vec![json!({"node": 0}), json!({"node": 1}), json!({"node": 2})];
        let c = ctx(1, results, lap_list);

        // Leader (seat 0): no next_rank / first_rank splits
        let leader = get_gap_info(&c, 0).unwrap();
        assert_eq!(leader.race.total_pilots, Some(3));
        assert_eq!(leader.race.win_condition, Some(1));
        assert_eq!(leader.race.consecutives_base, Some(3));
        assert_eq!(leader.race.best_lap, Some(1000));
        assert_eq!(leader.race.best_lap_callsign.as_deref(), Some("Ace"));
        assert_eq!(leader.race.split_count, Some(0));
        assert_eq!(leader.race.lap_max, None);
        assert_eq!(leader.current.seat, Some(0));
        assert_eq!(leader.current.pilot_id, Some(1));
        assert_eq!(leader.current.position, Some(1));
        assert_eq!(leader.current.callsign.as_deref(), Some("Ace"));
        assert_eq!(leader.current.lap_number, Some(2));
        assert_eq!(leader.current.last_lap_time, Some(1000));
        assert_eq!(leader.current.total_time, Some(3000));
        assert_eq!(leader.current.total_time_laps, Some(2000));
        assert_eq!(leader.current.consecutives, Some(2000));
        assert_eq!(leader.current.consecutives_base, Some(2));
        assert_eq!(leader.current.is_best_lap, Some(true));
        assert_eq!(leader.current.lap_list, Some(json!({"node": 0})));
        assert!(leader.next_rank.pilot_id.is_none());
        assert!(leader.first_rank.pilot_id.is_none());

        // Second (seat 1): gap to the leader
        let second = get_gap_info(&c, 1).unwrap();
        assert_eq!(second.current.position, Some(2));
        assert_eq!(second.current.callsign.as_deref(), Some("Bee"));
        assert_eq!(second.current.lap_number, Some(2));
        assert_eq!(second.current.last_lap_time, Some(1200));
        assert_eq!(second.current.total_time, Some(3500));
        assert_eq!(second.current.total_time_laps, Some(2300));
        assert_eq!(second.current.consecutives, Some(2300));
        assert_eq!(second.current.consecutives_base, Some(2));
        assert_eq!(second.current.is_best_lap, Some(false));
        assert_eq!(second.next_rank.pilot_id, Some(1));
        assert_eq!(second.next_rank.seat, Some(0));
        assert_eq!(second.next_rank.position, Some(1));
        assert_eq!(second.next_rank.callsign.as_deref(), Some("Ace"));
        assert_eq!(second.next_rank.diff_time, Some(500));
        assert_eq!(second.next_rank.lap_number, Some(2));
        assert_eq!(second.next_rank.last_lap_time, Some(1000));
        assert_eq!(second.next_rank.total_time, Some(3000));
        assert!(second.first_rank.pilot_id.is_none());

        // Third (seat 2): next_rank is second, first_rank is the leader
        let third = get_gap_info(&c, 2).unwrap();
        assert_eq!(third.current.position, Some(3));
        assert_eq!(third.next_rank.pilot_id, Some(2));
        assert_eq!(third.next_rank.seat, Some(1));
        assert_eq!(third.next_rank.diff_time, Some(500));
        assert_eq!(third.next_rank.last_lap_time, Some(1200));
        assert_eq!(third.first_rank.pilot_id, Some(1));
        assert_eq!(third.first_rank.seat, Some(0));
        assert_eq!(third.first_rank.position, Some(1));
        assert_eq!(third.first_rank.callsign.as_deref(), Some("Ace"));
        assert_eq!(third.first_rank.diff_time, Some(1000));
        assert_eq!(third.first_rank.lap_number, Some(2));
        assert_eq!(third.first_rank.last_lap_time, Some(1000));
        assert_eq!(third.first_rank.total_time, Some(3000));

        // a seat that is not in the leaderboard returns None
        assert!(get_gap_info(&c, 7).is_none());
    }

    #[test]
    fn gap_info_fastest_lap_uses_fastest_lap_board() {
        let pilots = vec![
            pilot(1, "Ace", 0, 1000.0, &[1000.0, 1100.0]),
            pilot(2, "Bee", 1, 1200.0, &[1100.0, 1100.0]),
            pilot(3, "Cee", 2, 1500.0, &[1300.0, 1300.0]),
        ];
        let results = board(WIN_CONDITION_FASTEST_LAP, &pilots, 3);
        let c = ctx(
            WIN_CONDITION_FASTEST_LAP,
            results,
            vec![json!({}), json!({}), json!({})],
        );

        // Leader: position 1 compares last lap to its own fastest lap
        // (1100 - 1000 = 100, split to self).
        let leader = get_gap_info(&c, 0).unwrap();
        assert_eq!(leader.race.win_condition, Some(3));
        assert_eq!(leader.race.best_lap, Some(1000));
        assert_eq!(leader.race.best_lap_callsign.as_deref(), Some("Ace"));
        assert_eq!(leader.current.is_best_lap, Some(false));
        assert_eq!(leader.next_rank.pilot_id, Some(1));
        assert_eq!(leader.next_rank.seat, Some(0));
        assert_eq!(leader.next_rank.diff_time, Some(100));
        assert_eq!(leader.next_rank.position, Some(1));
        assert_eq!(leader.next_rank.last_lap_time, Some(1100));
        assert!(leader.first_rank.pilot_id.is_none());

        // Second: gap to the leader's fastest lap (1100 - 1000 = 100).
        let second = get_gap_info(&c, 1).unwrap();
        assert_eq!(second.current.position, Some(2));
        assert_eq!(second.current.is_best_lap, Some(true));
        assert_eq!(second.next_rank.pilot_id, Some(1));
        assert_eq!(second.next_rank.diff_time, Some(100));
        assert_eq!(second.next_rank.last_lap_time, Some(1100));
        assert!(second.first_rank.pilot_id.is_none());

        // Third: next is second (1300 - 1100 = 200); first is the leader
        // (1300 - 1000 = 300).
        let third = get_gap_info(&c, 2).unwrap();
        assert_eq!(third.current.position, Some(3));
        assert_eq!(third.next_rank.pilot_id, Some(2));
        assert_eq!(third.next_rank.diff_time, Some(200));
        assert_eq!(third.next_rank.last_lap_time, Some(1100));
        assert_eq!(third.first_rank.pilot_id, Some(1));
        assert_eq!(third.first_rank.diff_time, Some(300));
        assert_eq!(third.first_rank.last_lap_time, Some(1100));
    }

    #[test]
    fn gap_info_fastest_consecutive_uses_consecutives_board() {
        let pilots = vec![
            pilot(1, "Ace", 0, 1000.0, &[1000.0, 1000.0]),
            pilot(2, "Bee", 1, 1100.0, &[1100.0, 1150.0]),
            pilot(3, "Cee", 2, 1200.0, &[1200.0, 1300.0]),
        ];
        let results = board(WIN_CONDITION_FASTEST_CONSECUTIVE, &pilots, 2);
        let mut c = ctx(
            WIN_CONDITION_FASTEST_CONSECUTIVE,
            results,
            vec![json!({}), json!({}), json!({})],
        );
        c.consecutives_count = 2;

        let second = get_gap_info(&c, 1).unwrap();
        assert_eq!(second.race.win_condition, Some(4));
        assert_eq!(second.race.consecutives_base, Some(2));
        assert_eq!(second.current.consecutives, Some(2250));
        assert_eq!(second.current.consecutives_base, Some(2));
        assert_eq!(second.next_rank.pilot_id, Some(1));
        assert_eq!(second.next_rank.diff_time, Some(250));
        assert!(second.first_rank.pilot_id.is_none());

        let third = get_gap_info(&c, 2).unwrap();
        assert_eq!(third.next_rank.pilot_id, Some(2));
        assert_eq!(third.next_rank.diff_time, Some(250));
        assert_eq!(third.first_rank.pilot_id, Some(1));
        assert_eq!(third.first_rank.diff_time, Some(500));

        // A consecutives count that does not match the rows' base suppresses
        // next_rank for FASTEST_CONSECUTIVE, while first_rank falls into the
        // final else branch and compares total times (Python's branch shape).
        c.consecutives_count = 3;
        let mismatched = get_gap_info(&c, 2).unwrap();
        assert!(mismatched.next_rank.pilot_id.is_none());
        assert_eq!(mismatched.first_rank.pilot_id, Some(1));
        assert_eq!(mismatched.first_rank.diff_time, Some(700)); // 3700 - 3000
    }

    #[test]
    fn gap_info_first_to_lap_x_sets_lap_max() {
        let pilots = vec![pilot(1, "Ace", 0, 1000.0, &[1000.0])];
        let results = board(WIN_CONDITION_FIRST_TO_LAP_X, &pilots, 3);
        let mut c = ctx(WIN_CONDITION_FIRST_TO_LAP_X, results.clone(), vec![]);
        c.number_laps_win = 5;
        let info = get_gap_info(&c, 0).unwrap();
        assert_eq!(info.race.lap_max, Some(5));
        assert_eq!(info.race.win_condition, Some(2));

        // an unset/zero number_laps_win leaves lap_max None
        c.number_laps_win = 0;
        assert_eq!(get_gap_info(&c, 0).unwrap().race.lap_max, None);

        // other win conditions do not set lap_max
        let mut other = ctx(1, results, vec![]);
        other.number_laps_win = 5;
        assert_eq!(get_gap_info(&other, 0).unwrap().race.lap_max, None);
    }

    #[test]
    fn gap_info_zero_lap_rows() {
        let pilots = vec![
            pilot_no_crossings(1, "Ace", 0),
            pilot_no_crossings(2, "Bee", 1),
        ];
        let results = board(1, &pilots, 3);
        let c = ctx(
            1,
            results,
            vec![json!({"laps": [], "finished_flag": false}), json!({"laps": []})],
        );
        let info = get_gap_info(&c, 1).unwrap();
        assert_eq!(info.race.total_pilots, Some(2));
        assert_eq!(info.race.best_lap, None);
        assert_eq!(info.race.best_lap_callsign, None);
        assert_eq!(info.current.position, Some(0));
        assert_eq!(info.current.lap_number, Some(0));
        assert_eq!(info.current.last_lap_time, Some(0));
        assert_eq!(info.current.total_time, Some(0));
        assert_eq!(info.current.total_time_laps, Some(0));
        assert_eq!(info.current.is_best_lap, Some(false));
        assert_eq!(info.current.consecutives, None);
        assert_eq!(info.current.consecutives_base, None);
        assert_eq!(info.current.lap_list, Some(json!({"laps": []})));
        assert!(info.next_rank.pilot_id.is_none());
        assert!(info.first_rank.pilot_id.is_none());
    }

    #[test]
    fn gap_info_single_crossing_has_zero_laps() {
        let pilots = vec![pilot(1, "Ace", 0, 1500.0, &[])];
        let results = board(1, &pilots, 3);
        let c = ctx(1, results, vec![json!({"lap": 0})]);
        let info = get_gap_info(&c, 0).unwrap();
        assert_eq!(info.current.position, Some(1));
        assert_eq!(info.current.lap_number, Some(0));
        assert_eq!(info.current.last_lap_time, Some(1500));
        assert_eq!(info.current.total_time, Some(1500));
        assert_eq!(info.current.total_time_laps, Some(0));
        assert_eq!(info.current.is_best_lap, Some(false));
        assert_eq!(info.current.lap_list, Some(json!({"lap": 0})));
        assert!(info.next_rank.pilot_id.is_none());
        assert!(info.first_rank.pilot_id.is_none());
    }

    #[test]
    fn gap_info_zero_diff_is_omitted() {
        // Python checks `if next_rank_split:`; a zero gap is falsy and yields
        // no next_rank block.
        let results = json!({
            "by_race_time": [
                {"node": 0, "pilot_id": 1, "callsign": "Ace", "laps": 2, "position": 1,
                 "total_time_raw": 3000.0, "total_time_laps_raw": 2000.0,
                 "fastest_lap_raw": 1000.0, "last_lap_raw": 1000.0,
                 "consecutives": 500, "consecutives_raw": 2000.0, "consecutives_base": 2},
                {"node": 1, "pilot_id": 2, "callsign": "Bee", "laps": 2, "position": 2,
                 "total_time_raw": 3000.0, "total_time_laps_raw": 2000.0,
                 "fastest_lap_raw": 1100.0, "last_lap_raw": 1200.0,
                 "consecutives": 500, "consecutives_raw": 2300.0, "consecutives_base": 2}
            ]
        });
        let c = ctx(1, results, vec![]);
        let info = get_gap_info(&c, 1).unwrap();
        assert_eq!(info.current.position, Some(2));
        assert_eq!(info.current.consecutives, Some(2300));
        assert_eq!(info.current.consecutives_base, Some(2));
        assert_eq!(info.current.is_best_lap, Some(false));
        assert!(info.next_rank.pilot_id.is_none());
    }

    #[test]
    fn gap_info_split_count_passed_through() {
        let pilots = vec![pilot(1, "Ace", 0, 1000.0, &[1000.0])];
        let results = board(1, &pilots, 3);
        let mut c = ctx(1, results, vec![json!({})]);
        c.split_count = 2;
        assert_eq!(get_gap_info(&c, 0).unwrap().race.split_count, Some(2));
    }

    #[test]
    fn gap_info_to_json_has_all_fields() {
        let pilots = vec![pilot(1, "Ace", 0, 1000.0, &[1000.0])];
        let results = board(1, &pilots, 3);
        let info = get_gap_info(&ctx(1, results, vec![json!({})]), 0).unwrap();
        let v = info.to_json();
        for key in ["race", "current", "next_rank", "first_rank"] {
            assert!(
                v.get(key).map(|x| x.is_object()).unwrap_or(false),
                "missing {}: {}",
                key,
                v
            );
        }
        for key in [
            "total_pilots",
            "lap_max",
            "consecutives_base",
            "win_condition",
            "best_lap",
            "best_lap_callsign",
            "split_count",
        ] {
            assert!(v["race"].get(key).is_some(), "race.{} missing", key);
        }
        for key in [
            "pilot_id",
            "seat",
            "position",
            "callsign",
            "lap_number",
            "last_lap_time",
            "total_time",
            "total_time_laps",
            "consecutives",
            "consecutives_base",
            "is_best_lap",
            "lap_list",
        ] {
            assert!(v["current"].get(key).is_some(), "current.{} missing", key);
        }
        for key in [
            "pilot_id",
            "seat",
            "position",
            "callsign",
            "diff_time",
            "lap_number",
            "last_lap_time",
            "total_time",
        ] {
            assert!(v["next_rank"].get(key).is_some(), "next_rank.{} missing", key);
            assert!(v["first_rank"].get(key).is_some(), "first_rank.{} missing", key);
        }
        assert_eq!(v["race"]["total_pilots"], 1);
        assert_eq!(v["current"]["seat"], 0);
    }

    #[test]
    fn py_round_ties_to_even() {
        assert_eq!(py_round(0.5), 0);
        assert_eq!(py_round(1.5), 2);
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(3.5), 4);
        assert_eq!(py_round(1499.6), 1500);
        assert_eq!(py_round(1500.0), 1500);
    }
}
