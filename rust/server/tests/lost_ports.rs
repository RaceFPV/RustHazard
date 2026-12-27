//! Lost serial ports: a node port whose reads fail is warned about and its
//! nodes are shown with zero RSSI in the heartbeat.
//!
//! Reference: RHInterface.lost_ports / set_lost_ports / is_port_restored /
//! get_heartbeat_json override, server.check_lost_serial_ports,
//! get_port_seats_str and the 'node-port' UI message.
//!
//! Proved against the fake C5MK eight-seat board on a pty: killing the board
//! closes its pty master, the server's reads fail, and the port is reported
//! lost.

mod common;

use common::*;
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(30);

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

impl FakeBoard {
    /// Kills the board so the pty master is closed and reads on the port fail.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts tests/fixtures/fake_c5mk.py on a pty (as tests/scan_retune.rs does)
/// and returns its port path.
fn start_fake_board(seats: usize) -> FakeBoard {
    let dir = std::env::temp_dir().join(format!(
        "rh_lost_ports_{}_{}",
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
        .arg(seats.to_string())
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

/// Waits for the next event matching `pred`, discarding non-matching ones.
fn wait_event<F>(
    client: &SocketClient,
    event: &str,
    timeout: Duration,
    mut pred: F,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a matching \"{}\" event",
            event
        );
        let value = client.wait_for(event, deadline.saturating_duration_since(Instant::now()));
        if pred(&value) {
            return value;
        }
    }
}

#[test]
fn lost_port_zeroes_rssi_and_warns() {
    let mut board = start_fake_board(8);
    let mut server = spawn_server_with_config(&json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "HTTP_PORT": 0,
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "SERIAL_PORTS": [board.port.clone()]
        }
    }));

    let deadline = Instant::now() + T;
    while !server.log_tail().contains("Found 8 serial node(s)") {
        assert!(
            Instant::now() < deadline,
            "hardware never discovered:\n{}",
            server.log_tail()
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(600));
    client.drain();

    // the fake board reports a signal on every seat (RSSI > 0)
    let hb = wait_event(&client, "heartbeat", T, |hb| {
        hb["current_rssi"]
            .as_array()
            .map(|a| a.len() >= 8 && a.iter().all(|v| v.as_i64().unwrap_or(0) > 0))
            .unwrap_or(false)
    });
    assert_eq!(
        hb["current_rssi"].as_array().unwrap().len(),
        8,
        "expected one RSSI entry per seat: {}",
        hb
    );

    // the board dies: reads on the port fail
    board.kill();

    // the node-port server message is broadcast (Port <port> cannot be
    // accessed and may need to be reconnected)
    let ui = wait_event(&client, "update_server_messages", T, |s| {
        s.as_str().unwrap_or("").contains("node-port")
    });
    let html = ui.as_str().unwrap_or("").to_string();
    assert!(
        html.contains("node-port-missing"),
        "missing node-port class in: {}",
        html
    );
    let missing_text = format!(
        "Port {} cannot be accessed and may need to be reconnected",
        board.port
    );
    assert!(
        html.contains(&missing_text),
        "missing-port message does not name the port ({}): {}",
        missing_text,
        html
    );

    // the lost-port warning is a priority message naming the port and seats 1-8
    let msg = wait_event(&client, "priority_message", T, |m| {
        m["message"]
            .as_str()
            .unwrap_or("")
            .contains("Lost connection to node port")
    });
    assert_eq!(
        msg["message"].as_str().unwrap_or(""),
        format!(
            "Lost connection to node port '{}' (seats 1-8); it may need to be reconnected",
            board.port
        )
    );
    assert_eq!(msg["interrupt"], json!(false));
    assert_eq!(msg["admin_only"], json!(true));

    // the settings page renders the same node-port message
    let page = ureq::get(&format!("{}/settings", server.base_url))
        .call()
        .unwrap()
        .body_mut()
        .read_to_string()
        .unwrap();
    assert!(
        page.contains("node-port-missing"),
        "settings page does not render the node-port message"
    );
    assert!(
        page.contains(&missing_text),
        "settings page does not name the lost port"
    );

    // the heartbeat now shows the lost port's nodes with zero RSSI and not
    // crossing (RHInterface.get_heartbeat_json override)
    let hb = wait_event(&client, "heartbeat", T, |hb| {
        hb["current_rssi"]
            .as_array()
            .map(|a| a.len() >= 8 && a.iter().all(|v| v.as_i64().unwrap_or(-1) == 0))
            .unwrap_or(false)
    });
    assert!(
        hb["crossing_flag"]
            .as_array()
            .map(|a| a.iter().all(|v| !v.as_bool().unwrap_or(true)))
            .unwrap_or(false),
        "lost-port nodes must not be crossing: {}",
        hb
    );

    client.disconnect();
    server.stop();
}
