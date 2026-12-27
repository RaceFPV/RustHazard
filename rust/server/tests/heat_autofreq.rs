//! Auto-frequency seat selection (heat_automation.py):
//! available seats come from the current profile, skip preassigned seats and
//! skip a seat whose frequency duplicates one already in the list; pilot
//! used_frequencies choose matching seats, and calc_pilots emits the plan.

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::Duration;

const T: Duration = Duration::from_secs(20);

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

fn add_heat(client: &SocketClient) -> i64 {
    let prev_max = max_heat_id(client);
    client.wait_for_new_id(
        "add_heat",
        &json!(null),
        "heat_data",
        "id",
        "heats",
        prev_max,
        T,
    )
}

fn heat_slots(client: &SocketClient, heat_id: i64) -> Vec<Value> {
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
        .find(|h| h["id"] == heat_id)
        .unwrap()["slots"]
        .as_array()
        .unwrap()
        .clone()
}

fn set_frequency(client: &SocketClient, node: i64, band: &str, channel: i64, freq: i64) {
    let resp = client.emit_and_wait(
        "set_frequency",
        &json!({
            "node": node,
            "band": band,
            "channel": channel,
            "frequency": freq,
        }),
        "frequency_data",
        T,
    );
    assert_eq!(resp["fdata"][node as usize]["frequency"], freq);
}

fn disable_frequency(client: &SocketClient, node: i64) {
    let resp = client.emit_and_wait(
        "set_frequency",
        &json!({"node": node, "band": null, "channel": null, "frequency": 0}),
        "frequency_data",
        T,
    );
    assert_eq!(resp["fdata"][node as usize]["frequency"], 0);
}

fn set_heat_auto_frequency(client: &SocketClient, heat_id: i64, on: bool) {
    let resp = client.emit_and_wait(
        "alter_heat",
        &json!({"heat": heat_id, "auto_frequency": on}),
        "heat_data",
        T,
    );
    let heat = resp["heats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == heat_id)
        .unwrap();
    assert_eq!(heat["auto_frequency"].as_bool(), Some(on));
}

fn assign_pilot(client: &SocketClient, heat_id: i64, slot_id: i64, pilot_id: i64) {
    client.emit_and_wait(
        "alter_heat",
        &json!({"heat": heat_id, "slot_id": slot_id, "pilot": pilot_id}),
        "heat_data",
        T,
    );
}

fn set_used_frequencies(server: &ServerHandle, pilot_id: i64, used: &Value) {
    let conn = rusqlite::Connection::open(server.data_dir.join("database.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    conn.execute(
        "UPDATE pilot SET used_frequencies = ?1 WHERE id = ?2",
        rusqlite::params![used.to_string(), pilot_id],
    )
    .unwrap();
}

#[test]
fn auto_frequency_dedupes_duplicate_seats_and_matches_pilot_history() {
    with_server(|server, client, _| {
        // seats 0 and 2 share 5658; 1=5695, 3=5732, 4=5769, 5=5806; 6/7 off.
        set_frequency(client, 0, "R", 1, 5658);
        set_frequency(client, 1, "R", 2, 5695);
        set_frequency(client, 2, "R", 1, 5658);
        set_frequency(client, 3, "R", 3, 5732);
        set_frequency(client, 4, "R", 4, 5769);
        set_frequency(client, 5, "R", 5, 5806);
        // startup mock autofill enables every seat; keep only seats 0..5
        disable_frequency(client, 6);
        disable_frequency(client, 7);

        let heat = add_heat(client);
        set_heat_auto_frequency(client, heat, true);

        let slots = heat_slots(client, heat);
        assert!(slots.len() >= 2);
        let slot_a = slots[0]["id"].as_i64().unwrap();
        let slot_b = slots[1]["id"].as_i64().unwrap();
        let pilot_a = new_pilot(client);
        let pilot_b = new_pilot(client);
        assign_pilot(client, heat, slot_a, pilot_a);
        assign_pilot(client, heat, slot_b, pilot_b);

        // both pilots last raced on 5658, which only seat 0 offers
        // (seat 2 is the duplicate-frequency seat that must be skipped)
        let history = json!([{"f": 5658, "b": "R", "c": 1}]);
        set_used_frequencies(server, pilot_a, &history);
        set_used_frequencies(server, pilot_b, &history);

        let payload = client.emit_and_wait(
            "calc_pilots",
            &json!({"heat": heat}),
            "heat_plan_result",
            T,
        );
        assert_eq!(
            payload["calc_result"]["calc_success"].as_bool(),
            Some(true)
        );
        let plan_slots = payload["slots"].as_array().unwrap();
        let assigned: Vec<&Value> = plan_slots
            .iter()
            .filter(|s| s["pilot_id"] == pilot_a || s["pilot_id"] == pilot_b)
            .collect();
        assert_eq!(assigned.len(), 2);
        let node_indices: Vec<i64> = assigned
            .iter()
            .filter_map(|s| s["node_index"].as_i64())
            .collect();
        assert_eq!(
            node_indices.len(),
            2,
            "auto-frequency should assign both pilots: {:?}",
            assigned
        );
        assert!(
            !node_indices.contains(&2),
            "duplicate-frequency seat 2 must not be offered: {:?}",
            node_indices
        );
        assert!(
            node_indices.contains(&0),
            "pilots with history on 5658 should match seat 0: {:?}",
            node_indices
        );
        assert!(node_indices
            .iter()
            .all(|n| [0, 1, 3, 4, 5].contains(n)));
        assert_ne!(node_indices[0], node_indices[1]);
    });
}

#[test]
fn auto_frequency_preassigned_seat_is_excluded_from_other_slots() {
    with_server(|server, client, _| {
        set_frequency(client, 0, "R", 1, 5658);
        set_frequency(client, 1, "R", 2, 5695);
        set_frequency(client, 2, "F", 2, 5760);
        set_frequency(client, 3, "F", 4, 5800);

        let heat = add_heat(client);
        set_heat_auto_frequency(client, heat, true);

        let slots = heat_slots(client, heat);
        assert!(slots.len() >= 2);
        let slot_a = slots[0]["id"].as_i64().unwrap();
        let slot_b = slots[1]["id"].as_i64().unwrap();
        let pilot_a = new_pilot(client);
        let pilot_b = new_pilot(client);
        assign_pilot(client, heat, slot_a, pilot_a);
        assign_pilot(client, heat, slot_b, pilot_b);

        // slot_b's history wants 5695 (seat 1), but seat 1 is preassigned to
        // slot_a and must not be offered to the other slot
        set_used_frequencies(
            server,
            pilot_a,
            &json!([{"f": 5658, "b": "R", "c": 1}]),
        );
        set_used_frequencies(
            server,
            pilot_b,
            &json!([{"f": 5695, "b": "R", "c": 2}]),
        );

        let mut pre = serde_json::Map::new();
        pre.insert(slot_a.to_string(), json!(1));
        let payload = client.emit_and_wait(
            "calc_pilots",
            &json!({"heat": heat, "preassignments": pre}),
            "heat_plan_result",
            T,
        );
        let plan_slots = payload["slots"].as_array().unwrap();
        let a = plan_slots.iter().find(|s| s["id"] == slot_a).unwrap();
        let b = plan_slots.iter().find(|s| s["id"] == slot_b).unwrap();
        assert_eq!(a["node_index"], 1, "preassigned slot should keep its seat");
        assert_eq!(a["preassigned"].as_bool(), Some(true));
        assert!(
            b["node_index"].as_i64().is_some(),
            "unpreassigned pilot should still get a seat: {:?}",
            b
        );
        assert_ne!(
            b["node_index"].as_i64(),
            Some(1),
            "preassigned seat 1 must not be offered to another slot"
        );
    });
}
