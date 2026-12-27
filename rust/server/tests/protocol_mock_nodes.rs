//! Runtime mock-node add/remove and the NODES_CHANGE flow, ported from
//! src/tests/test_server.py (test_mock_nodes_change_without_restart,
//! test_mock_nodes_change_refreshes_other_pages) and the Config.py
//! RESTART_ITEMS change.
//!
//! The harness starts the server with RH_NODES=8 (mock mode), so the mock
//! interface's startup minimum is 8; setting MOCK_NODES above that raises the
//! live seat count and setting it below returns to 8.

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

fn set_mock_nodes(client: &SocketClient, value: Value) {
    client.emit(
        "set_config",
        &json!({"section": "GENERAL", "key": "MOCK_NODES", "value": value}),
    );
}

fn arr_len(v: &Value, key: &str) -> usize {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| a.len())
        .unwrap_or(0)
}

#[test]
fn set_mock_nodes_raises_and_lowers_node_count_live() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    let mut observer = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();
    observer.drain();

    // initial mock node count is 8 (RH_NODES from the harness)
    let hb = client.wait_for("heartbeat", T);
    assert_eq!(arr_len(&hb, "current_rssi"), 8, "initial heartbeat: {}", hb);

    // raising MOCK_NODES adds mock nodes without a restart
    set_mock_nodes(&client, json!(12));
    let changed = client.wait_for("nodes_change", T);
    assert_eq!(changed["num_nodes"].as_i64(), Some(12), "payload: {}", changed);
    assert_eq!(changed["added"].as_i64(), Some(4), "payload: {}", changed);
    assert_eq!(changed["removed"].as_i64(), Some(0), "payload: {}", changed);

    // the other pages are refreshed, except the client that made the change
    // (RHUI.refresh_page skip_sid=request.sid)
    observer.wait_for("refresh_page", T);
    observer.drain();
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !client.has_event("refresh_page"),
        "the requesting page must not be refreshed"
    );

    // heartbeat arrays reflect the new node count
    let deadline = std::time::Instant::now() + T;
    loop {
        let hb = client.wait_for("heartbeat", T);
        if arr_len(&hb, "current_rssi") == 12 {
            for key in ["current_rssi", "frequency", "loop_time", "crossing_flag"] {
                assert_eq!(
                    arr_len(&hb, key),
                    12,
                    "heartbeat.{} did not follow the new node count: {}",
                    key,
                    hb
                );
            }
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "heartbeat never reached 12 seats: {}",
            hb
        );
    }

    // node_data and seat_data payloads also reflect the new count
    client.emit("load_data", &json!({"load_types": ["node_data"]}));
    let node_data = client.wait_for("node_data", T);
    for key in [
        "node_peak_rssi",
        "node_nadir_rssi",
        "pass_peak_rssi",
        "pass_nadir_rssi",
        "debug_pass_count",
    ] {
        assert_eq!(
            arr_len(&node_data, key),
            12,
            "node_data.{} did not follow the new node count: {}",
            key,
            node_data
        );
    }
    let seats = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["seat_data"]}),
        "seat_data",
        T,
    );
    assert_eq!(arr_len(&seats, "seats"), 12, "seat_data: {}", seats);

    // HTTP status and the heat/current-laps seat slots follow the count too
    let status = client.http_get_json("/api/status");
    assert_eq!(
        status["status"]["state"]["num_nodes"].as_i64(),
        Some(12),
        "status: {}",
        status
    );
    let heat = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["current_heat"]}),
        "current_heat",
        T,
    );
    assert_eq!(
        heat["heatNodes"].as_object().map(|o| o.len()),
        Some(12),
        "current_heat.heatNodes: {}",
        heat
    );
    let laps = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["current_laps"]}),
        "current_laps",
        T,
    );
    assert_eq!(
        laps["current"]["node_index"].as_array().map(|a| a.len()),
        Some(12),
        "current_laps: {}",
        laps
    );

    // lowering the setting removes nodes from the end; 8 is the startup
    // minimum (RH_NODES=8 in the harness), so MOCK_NODES=0 gives 8 seats
    set_mock_nodes(&client, json!(0));
    let changed = observer.wait_for("nodes_change", T);
    assert_eq!(changed["num_nodes"].as_i64(), Some(8), "payload: {}", changed);
    assert_eq!(changed["added"].as_i64(), Some(0), "payload: {}", changed);
    assert_eq!(changed["removed"].as_i64(), Some(4), "payload: {}", changed);
    let notice = client.wait_for("priority_message", T);
    assert!(
        notice["message"]
            .as_str()
            .unwrap_or("")
            .contains("The number of mock nodes is 8, the minimum set when the server was started."),
        "expected minimum-count notice: {}",
        notice
    );

    let deadline = std::time::Instant::now() + T;
    loop {
        let hb = client.wait_for("heartbeat", T);
        if arr_len(&hb, "current_rssi") == 8 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "heartbeat never returned to 8 seats: {}",
            hb
        );
    }
    let seats = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["seat_data"]}),
        "seat_data",
        T,
    );
    assert_eq!(arr_len(&seats, "seats"), 8, "seat_data after lowering: {}", seats);

    client.disconnect();
    observer.disconnect();
    server.stop();
}

#[test]
fn mock_nodes_is_not_in_the_restart_required_list() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    set_mock_nodes(&client, json!(10));
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        client.has_event("restart_not_required"),
        "MOCK_NODES must be applied live (restart_not_required)"
    );
    assert!(
        !client.has_event("restart_required"),
        "MOCK_NODES must not require a restart"
    );

    // a startup-only item still requests a restart
    client.drain();
    client.emit(
        "set_config",
        &json!({"section": "GENERAL", "key": "HTTP_PORT", "value": 5000}),
    );
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        client.has_event("restart_required"),
        "HTTP_PORT should still require a restart"
    );
    assert!(
        !client.has_event("restart_not_required"),
        "HTTP_PORT must not be reported as live-applied"
    );

    client.disconnect();
    server.stop();
}

#[test]
fn mock_nodes_change_is_rejected_while_a_race_is_active() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // staging makes race_status != READY
    client.emit("stage_race", &json!(null));
    let deadline = std::time::Instant::now() + T;
    loop {
        let status = client.wait_for("race_status", T);
        let code = status["race_status"].as_i64().unwrap_or(-1);
        if code == RACE_STATUS_STAGING || code == RACE_STATUS_RACING {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "race never left READY: {}",
            status
        );
    }
    client.drain();

    set_mock_nodes(&client, json!(12));
    let msg = client.wait_for("priority_message", T);
    assert!(
        msg["message"]
            .as_str()
            .unwrap_or("")
            .contains("Mock nodes cannot be added or removed while a race is running or not yet saved."),
        "unexpected priority message: {}",
        msg
    );
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !client.has_event("nodes_change"),
        "nodes_change must not fire for a rejected change"
    );
    assert!(
        !client.has_event("refresh_page"),
        "refresh_page must not fire for a rejected change"
    );
    let hb = client.wait_for("heartbeat", T);
    assert_eq!(
        arr_len(&hb, "current_rssi"),
        8,
        "node count changed despite the rejection: {}",
        hb
    );

    client.emit("discard_laps", &json!(null));
    client.disconnect();
    server.stop();
}

#[test]
fn mock_nodes_change_expands_profile_and_heat_slots() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // create a heat while there are 8 seats (one slot per node)
    client.emit("add_heat", &json!({"class": 0, "group": 0}));
    let heats = client.wait_for("heat_data", T);
    let heat_id = heats["heats"]
        .as_array()
        .and_then(|a| a.iter().filter_map(|h| h["id"].as_i64()).max())
        .expect("a heat was created");
    let slots = heats["heats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"].as_i64() == Some(heat_id))
        .and_then(|h| h["slots"].as_array())
        .map(|s| s.len())
        .unwrap_or(0);
    assert_eq!(slots, 8, "new heat starts with one slot per node: {}", heats);

    // raising the mock node count extends the profile arrays and the heat
    // slots (expand_heats / on_set_profile in server.py)
    set_mock_nodes(&client, json!(12));
    let changed = client.wait_for("nodes_change", T);
    assert_eq!(changed["num_nodes"].as_i64(), Some(12), "payload: {}", changed);

    let freq = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["frequency_data"]}),
        "frequency_data",
        T,
    );
    assert_eq!(
        freq["fdata"].as_array().map(|a| a.len()),
        Some(12),
        "profile frequencies were not extended for the added nodes: {}",
        freq
    );

    let heats = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["heat_data"]}),
        "heat_data",
        T,
    );
    let slots = heats["heats"]
        .as_array()
        .and_then(|a| a.iter().find(|h| h["id"].as_i64() == Some(heat_id)))
        .and_then(|h| h["slots"].as_array())
        .map(|s| s.len())
        .unwrap_or(0);
    assert_eq!(
        slots, 12,
        "heat slots were not extended for the added nodes: {}",
        heats
    );

    client.disconnect();
    server.stop();
}

#[test]
fn mock_nodes_at_startup_sizes_the_mock_interface() {
    let mut server = spawn_server_with_config(&json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "MOCK_NODES": 12
        }
    }));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    let hb = client.wait_for("heartbeat", T);
    assert_eq!(
        arr_len(&hb, "current_rssi"),
        12,
        "MOCK_NODES in config.json must size the mock interface at startup: {}",
        hb
    );
    client.disconnect();
    server.stop();
}
