//! Gap info (Python Results.get_gap_info) over the live race protocol: every
//! `raceLapRecorded` plugin event carries the LapInfo structure built for the
//! seat that just crossed, matching the Python RHRace.py event args.

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(15);
const LONG: Duration = Duration::from_secs(45);

fn max_heat_id(client: &SocketClient) -> i64 {
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["heat_data"]}),
        "heat_data",
        T,
    );
    resp["heats"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["id"].as_i64())
        .max()
        .unwrap_or(0)
}

fn new_pilot(client: &SocketClient) -> i64 {
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["pilot_data"]}),
        "pilot_data",
        T,
    );
    let prev_max = resp["pilots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["pilot_id"].as_i64())
        .max()
        .unwrap_or(0);
    client.wait_for_new_id(
        "add_pilot",
        &json!(null),
        "pilot_data",
        "pilot_id",
        "pilots",
        prev_max,
        T,
    )
}

fn wait_race_status(client: &SocketClient, observer: &SocketClient, target: i64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let v = SocketClient::wait_any(
            [client, observer],
            "race_status",
            deadline.saturating_duration_since(Instant::now()),
        );
        let status = v.get("race_status").and_then(|x| x.as_i64()).unwrap_or(-1);
        if status == target {
            return;
        }
        if Instant::now() >= deadline {
            panic!("Timed out waiting for race_status=={}", target);
        }
    }
}

/// Waits for the next `rhapi_event` whose event is `raceLapRecorded` and
/// returns its args (skipping raceStage/raceStart or other plugin events).
fn next_lap_recorded(client: &SocketClient, deadline: Instant) -> Value {
    loop {
        if Instant::now() >= deadline {
            panic!("Timed out waiting for raceLapRecorded");
        }
        let payload = client.wait_for(
            "rhapi_event",
            deadline.saturating_duration_since(Instant::now()),
        );
        if payload.get("event").and_then(|v| v.as_str()) == Some("raceLapRecorded") {
            return payload["args"].clone();
        }
    }
}

#[test]
fn test_race_lap_recorded_gap_info() {
    with_server(|_server, client, observer| {
        // Three pilots on the first three seats; heat slots 0..2 map to
        // nodes 0..2.
        let mut pilot_ids = Vec::new();
        let mut callsigns = Vec::new();
        for i in 0..3 {
            let pilot_id = new_pilot(client);
            let callsign = format!("GAP{}", i + 1);
            client.emit_and_wait(
                "alter_pilot",
                &json!({
                    "pilot_id": pilot_id,
                    "callsign": callsign,
                    "name": callsign,
                    "team_name": "",
                    "phonetic": callsign,
                }),
                "pilot_data",
                T,
            );
            pilot_ids.push(pilot_id);
            callsigns.push(callsign);
        }

        let prev_heat = max_heat_id(client);
        let heat = client.wait_for_new_id(
            "add_heat",
            &json!(null),
            "heat_data",
            "id",
            "heats",
            prev_heat,
            T,
        );
        let resp = client.emit_and_wait(
            "load_data",
            &json!({"load_types": ["heat_data"]}),
            "heat_data",
            T,
        );
        let heat_obj = resp["heats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == heat)
            .unwrap()
            .clone();
        for (slot, pilot_id) in heat_obj["slots"].as_array().unwrap().iter().zip(&pilot_ids) {
            client.emit_and_wait(
                "alter_heat",
                &json!({
                    "heat": heat,
                    "slot_id": slot["id"],
                    "pilot": pilot_id,
                }),
                "heat_data",
                T,
            );
        }
        client.emit_and_wait(
            "set_current_heat",
            &json!({"heat": heat}),
            "current_heat",
            T,
        );

        client.emit("stage_race", &json!(null));
        wait_race_status(client, observer, RACE_STATUS_RACING, LONG);

        // node 0: 4 crossings (3 completed laps), node 1: 3 (2 laps),
        // node 2: 2 (1 lap) -- spaced so the lap times differ.
        let deadline = Instant::now() + LONG;
        let mut last_args = [Value::Null, Value::Null, Value::Null];
        for (node, crossings) in [(0usize, 4usize), (1, 3), (2, 2)] {
            for _ in 0..crossings {
                client.emit("simulate_lap", &json!({"node": node}));
                let args = next_lap_recorded(client, deadline);
                let seat = args["gap_info"]["current"]["seat"].as_i64();
                assert_eq!(seat, Some(node as i64), "lap args seat mismatch: {}", args);
                last_args[node] = args;
                std::thread::sleep(Duration::from_millis(650));
            }
        }

        // Cross-check the race-level fields against the live leaderboard.
        let leaderboard = client.emit_and_wait(
            "load_data",
            &json!({"load_types": ["leaderboard"]}),
            "leaderboard",
            T,
        );
        let board = leaderboard["current"]["leaderboard"].clone();
        let rows = board["by_race_time"].as_array().unwrap();
        let best_row = rows
            .iter()
            .filter(|r| r["fastest_lap_raw"].as_f64().unwrap_or(0.0) > 0.0)
            .min_by(|a, b| {
                a["fastest_lap_raw"]
                    .as_f64()
                    .unwrap()
                    .partial_cmp(&b["fastest_lap_raw"].as_f64().unwrap())
                    .unwrap()
            })
            .expect("a fastest lap exists");
        let best_lap = best_row["fastest_lap_raw"].as_f64().unwrap().round_ties_even() as i64;
        let best_callsign = best_row["callsign"].as_str().unwrap().to_string();

        // First seat (leader): 3 completed laps.
        let leader = &last_args[0]["gap_info"];
        assert_eq!(
            leader["race"]["total_pilots"].as_i64(),
            Some(rows.len() as i64)
        );
        assert_eq!(leader["race"]["win_condition"].as_i64(), Some(1));
        assert_eq!(leader["race"]["consecutives_base"].as_i64(), Some(3));
        // At the leader's event only this seat had laps, so it owns best_lap.
        assert!(leader["race"]["best_lap"].as_i64().unwrap() > 0);
        assert_eq!(
            leader["race"]["best_lap_callsign"].as_str(),
            Some(callsigns[0].as_str())
        );
        assert_eq!(leader["race"]["split_count"].as_i64(), Some(0));
        assert!(leader["race"]["lap_max"].is_null());
        assert_eq!(leader["current"]["pilot_id"].as_i64(), Some(pilot_ids[0]));
        assert_eq!(leader["current"]["seat"].as_i64(), Some(0));
        assert_eq!(leader["current"]["position"].as_i64(), Some(1));
        assert_eq!(
            leader["current"]["callsign"].as_str(),
            Some(callsigns[0].as_str())
        );
        assert_eq!(leader["current"]["lap_number"].as_i64(), Some(3));
        assert!(leader["current"]["last_lap_time"].as_i64().unwrap() > 0);
        assert!(leader["current"]["total_time"].as_i64().unwrap() > 0);
        assert!(leader["current"]["total_time_laps"].as_i64().unwrap() > 0);
        assert_eq!(leader["current"]["consecutives_base"].as_i64(), Some(3));
        assert!(leader["current"]["consecutives"].as_i64().unwrap() > 0);
        assert!(leader["current"]["is_best_lap"].is_boolean());
        let lap_list = leader["current"]["lap_list"]
            .as_object()
            .expect("lap_list object");
        assert_eq!(lap_list["laps"].as_array().unwrap().len(), 4);
        assert!(leader["next_rank"]["pilot_id"].is_null());
        assert!(leader["first_rank"]["pilot_id"].is_null());

        // Second seat: 2 laps, next_rank is the leader, no first_rank.
        let second = &last_args[1]["gap_info"];
        assert_eq!(second["current"]["pilot_id"].as_i64(), Some(pilot_ids[1]));
        assert!(second["race"]["best_lap"].as_i64().unwrap() > 0);
        assert_eq!(second["current"]["position"].as_i64(), Some(2));
        assert_eq!(second["current"]["lap_number"].as_i64(), Some(2));
        assert_eq!(second["next_rank"]["pilot_id"].as_i64(), Some(pilot_ids[0]));
        assert_eq!(second["next_rank"]["seat"].as_i64(), Some(0));
        assert_eq!(second["next_rank"]["position"].as_i64(), Some(1));
        assert_eq!(
            second["next_rank"]["callsign"].as_str(),
            Some(callsigns[0].as_str())
        );
        assert_eq!(second["next_rank"]["lap_number"].as_i64(), Some(3));
        assert!(second["next_rank"]["diff_time"].as_i64().unwrap() > 0);
        assert!(second["next_rank"]["total_time"].as_i64().unwrap() > 0);
        assert!(second["next_rank"]["last_lap_time"].as_i64().unwrap() > 0);
        assert!(second["first_rank"]["pilot_id"].is_null());

        // Third seat: 1 lap, next_rank is second, first_rank is the leader.
        let third = &last_args[2]["gap_info"];
        // The last lap event sees the same leaderboard as the fetch below.
        assert_eq!(third["race"]["best_lap"].as_i64(), Some(best_lap));
        assert_eq!(
            third["race"]["best_lap_callsign"].as_str(),
            Some(best_callsign.as_str())
        );
        assert_eq!(third["current"]["pilot_id"].as_i64(), Some(pilot_ids[2]));
        assert_eq!(third["current"]["position"].as_i64(), Some(3));
        assert_eq!(third["current"]["lap_number"].as_i64(), Some(1));
        assert_eq!(third["next_rank"]["pilot_id"].as_i64(), Some(pilot_ids[1]));
        assert_eq!(third["next_rank"]["seat"].as_i64(), Some(1));
        assert!(third["next_rank"]["diff_time"].as_i64().unwrap() > 0);
        assert_eq!(third["first_rank"]["pilot_id"].as_i64(), Some(pilot_ids[0]));
        assert_eq!(third["first_rank"]["seat"].as_i64(), Some(0));
        assert_eq!(third["first_rank"]["position"].as_i64(), Some(1));
        assert_eq!(
            third["first_rank"]["callsign"].as_str(),
            Some(callsigns[0].as_str())
        );
        assert_eq!(third["first_rank"]["lap_number"].as_i64(), Some(3));
        assert!(third["first_rank"]["diff_time"].as_i64().unwrap() > 0);
        assert!(third["first_rank"]["last_lap_time"].as_i64().unwrap() > 0);
        assert!(third["first_rank"]["total_time"].as_i64().unwrap() > 0);

        // The args keep the existing lap keys alongside gap_info.
        let last = &last_args[2];
        for key in ["node_index", "pilot_id", "heat_id", "frequency", "lap"] {
            assert!(last.get(key).is_some(), "raceLapRecorded args lost {}", key);
        }

        client.emit("stop_race", &json!(null));
        wait_race_status(client, observer, RACE_STATUS_DONE, T);
    });
}
