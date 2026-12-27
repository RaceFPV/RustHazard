//! Runtime serial-ports change flow: server.py set_serial_ports_config /
//! apply_serial_ports_change / update_missing_ports_message and the
//! set_config SERIAL_PORTS handling (add_flag, race rejection, ack payload).

mod common;

use common::*;
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

fn python() -> String {
    std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python3".to_string())
}

struct FakeBoard {
    child: Child,
    port: String,
}

impl Drop for FakeBoard {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Starts tests/fixtures/fake_c5mk.py on a pty (as tests/scan_retune.rs does).
fn start_fake_board() -> FakeBoard {
    let dir = std::env::temp_dir().join(format!(
        "rh_ports_change_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let port_file = dir.join("port");
    let log = dir.join("board.json");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_c5mk.py");
    let child = Command::new(python())
        .arg(script)
        .arg("--port-file")
        .arg(&port_file)
        .arg("--log")
        .arg(&log)
        .arg("--seats")
        .arg("8")
        .arg("--api")
        .arg("36")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn fake_c5mk.py");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            let port = text.trim().to_string();
            if !port.is_empty() {
                return FakeBoard { child, port };
            }
        }
        if Instant::now() > deadline {
            panic!("fake board did not create its pty (python: {})", python());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// socket.io acks carry the handler's return value as the first argument
fn ack_value(ack: Value) -> Value {
    ack.as_array().and_then(|a| a.first().cloned()).unwrap_or(ack)
}

fn config_serial_ports(server: &ServerHandle) -> Vec<String> {
    let text =
        std::fs::read_to_string(server.data_dir.join("config.json")).unwrap_or_default();
    let cfg: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    cfg.pointer("/GENERAL/SERIAL_PORTS")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn num_nodes(server: &ServerHandle) -> i64 {
    http_get_json(&format!("{}/api/status", server.base_url))
        .ok()
        .and_then(|v| {
            v.pointer("/status/state/num_nodes")
                .and_then(|n| n.as_i64())
        })
        .unwrap_or(-1)
}

#[test]
fn set_config_adds_and_removes_serial_ports_at_runtime() {
    let board = start_fake_board();
    let mut server = spawn_server(); // mock seats: no serial ports configured
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(500));
    client.drain();

    assert_eq!(num_nodes(&server), 8, "mock seats before the port change");
    assert!(config_serial_ports(&server).is_empty());

    // add_flag: the given port is added to the configured ports
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({
            "section": "GENERAL",
            "key": "SERIAL_PORTS",
            "value": [board.port],
            "add_flag": true
        }),
        T,
    ));
    assert_eq!(reply["attempted"], json!([board.port]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([]), "reply: {}", reply);
    assert_eq!(reply["restart_ports"], json!([]), "reply: {}", reply);
    assert_eq!(reply["esp32_ports"], json!([]), "reply: {}", reply);
    assert_eq!(reply["denied_msgs"], json!([]), "reply: {}", reply);
    assert_eq!(reply["error"], false, "reply: {}", reply);
    assert_eq!(config_serial_ports(&server), vec![board.port.clone()]);

    // the port is now open and its eight nodes are the interface's seats
    let status = ack_value(client.emit_ack_payload("get_serial_port_status", &json!({}), T));
    assert_eq!(
        status[&board.port]["state"], "connected",
        "status: {}",
        status
    );
    let seats = status[&board.port]["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(seats.len(), 8, "status: {}", status);
    assert_eq!(num_nodes(&server), 8);
    let log = server.log_tail();
    assert!(log.contains("Serial ports changed"), "log: {}", log);

    // remove the port: the nodes disappear and the configured list is empty
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({"section": "GENERAL", "key": "SERIAL_PORTS", "value": []}),
        T,
    ));
    assert_eq!(reply["attempted"], json!([]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([]), "reply: {}", reply);
    assert_eq!(reply["error"], false, "reply: {}", reply);
    assert!(config_serial_ports(&server).is_empty());
    assert_eq!(num_nodes(&server), 0, "no nodes after removing the port");
    let status = ack_value(client.emit_ack_payload("get_serial_port_status", &json!({}), T));
    assert_eq!(
        status.as_object().map(|o| o.len()),
        Some(0),
        "status: {}",
        status
    );
    let log = server.log_tail();
    assert!(log.contains("8 node(s) removed, 0 added"), "log: {}", log);

    // add_flag again: the port is opened again
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({
            "section": "GENERAL",
            "key": "SERIAL_PORTS",
            "value": [board.port],
            "add_flag": true
        }),
        T,
    ));
    assert_eq!(reply["attempted"], json!([board.port]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([]), "reply: {}", reply);
    assert_eq!(num_nodes(&server), 8, "nodes back after re-adding the port");
    assert_eq!(config_serial_ports(&server), vec![board.port.clone()]);

    client.disconnect();
    server.stop();
}

#[test]
fn failed_added_port_is_not_saved_and_is_reported() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    let missing = "/dev/rh-no-such-port-xyz";
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({
            "section": "GENERAL",
            "key": "SERIAL_PORTS",
            "value": [missing],
            "add_flag": true
        }),
        T,
    ));
    assert_eq!(reply["attempted"], json!([missing]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([missing]), "reply: {}", reply);
    assert_eq!(reply["denied_msgs"], json!([]), "reply: {}", reply);
    assert_eq!(reply["error"], false, "reply: {}", reply);
    // an added port that yielded no node is not put in the configuration
    assert!(config_serial_ports(&server).is_empty());

    client.disconnect();
    server.stop();
}

#[test]
fn serial_ports_change_is_rejected_while_race_is_not_ready() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit("stage_race", &json!({}));
    let status = client.wait_for("race_status", T);
    assert_eq!(status["race_status"], 3, "expected STAGING: {}", status);

    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({
            "section": "GENERAL",
            "key": "SERIAL_PORTS",
            "value": ["/dev/rh-no-such-port-xyz"]
        }),
        T,
    ));
    assert_eq!(reply, json!({"rejected": "race"}), "reply: {}", reply);
    assert!(
        config_serial_ports(&server).is_empty(),
        "rejected change must not be saved"
    );

    client.disconnect();
    server.stop();
}

#[test]
fn missing_port_warning_and_set_config_updates_the_server_message() {
    let missing = "/dev/rh-no-such-port-xyz";
    let mut server = spawn_server_with_config(&json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "HTTP_PORT": 0,
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "SERIAL_PORTS": [missing]
        }
    }));
    let log = server.log_tail();
    assert!(
        log.contains(
            "Node port '/dev/rh-no-such-port-xyz' cannot be accessed and may need to be reconnected"
        ),
        "startup did not log the missing port: {}",
        log
    );
    assert_eq!(
        num_nodes(&server),
        0,
        "configured missing port must not fall back to mock nodes"
    );

    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // setting the same configured list re-checks the missing ports and pushes
    // the message to every page
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({"section": "GENERAL", "key": "SERIAL_PORTS", "value": [missing]}),
        T,
    ));
    assert_eq!(reply["attempted"], json!([]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([]), "reply: {}", reply);
    let msg = client.wait_for("update_server_messages", T);
    let msg = msg.as_str().unwrap_or("");
    assert!(
        msg.contains("<li class=\"node-port node-port-missing warning\">"),
        "msg: {}",
        msg
    );
    assert!(
        msg.contains("Port /dev/rh-no-such-port-xyz cannot be accessed and may need to be reconnected"),
        "msg: {}",
        msg
    );
    assert!(msg.contains("select-nodes-link"), "msg: {}", msg);

    // removing the port clears the missing-port warning and shows the
    // no-nodes warning instead
    client.drain();
    let reply = ack_value(client.emit_ack_payload(
        "set_config",
        &json!({"section": "GENERAL", "key": "SERIAL_PORTS", "value": []}),
        T,
    ));
    assert_eq!(reply["attempted"], json!([]), "reply: {}", reply);
    assert_eq!(reply["failed"], json!([]), "reply: {}", reply);
    let msg = client.wait_for("update_server_messages", T);
    let msg = msg.as_str().unwrap_or("");
    assert!(
        !msg.contains("node-port"),
        "node-port message should be cleared: {}",
        msg
    );
    assert!(
        msg.contains("class=\"node node-none warning\""),
        "msg: {}",
        msg
    );
    assert!(msg.contains("No receiver nodes found"), "msg: {}", msg);
    assert!(config_serial_ports(&server).is_empty());

    client.disconnect();
    server.stop();
}
