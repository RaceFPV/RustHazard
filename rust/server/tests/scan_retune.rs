//! A scan sweep retunes the serial node itself: upstream's
//! BaseHardwareInterface.get_heartbeat_json calls set_frequency(i, int(new_freq))
//! for every node with scan_enabled, so the receiver actually sweeps the band.
//! Proved against the fake C5MK eight-seat board on a pty: once a scan is
//! enabled the board receives frequency writes for that slot.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

fn python() -> String {
    std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python3".to_string())
}

struct FakeBoard {
    child: Child,
    port: String,
    log: PathBuf,
}

impl Drop for FakeBoard {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Starts tests/fixtures/fake_c5mk.py on a pty (as tests/scanner_port.rs does)
/// and returns its port path and board log path.
fn start_fake_board() -> FakeBoard {
    let dir = std::env::temp_dir().join(format!(
        "rh_scan_retune_{}_{}",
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
                return FakeBoard {
                    child,
                    port,
                    log,
                };
            }
        }
        if Instant::now() > deadline {
            panic!("fake board did not create its pty (python: {})", python());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn board_log(board: &FakeBoard) -> Option<Value> {
    std::fs::read_to_string(&board.log)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn board_freq_writes(board: &FakeBoard, slot: usize) -> i64 {
    board_log(board)
        .map(|v| v["freq_writes"][slot].as_i64().unwrap_or(-1))
        .unwrap_or(-1)
}

#[test]
fn scan_sweep_retunes_the_serial_node() {
    let board = start_fake_board();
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

    // wait for the startup profile frequencies to reach the board
    let deadline = Instant::now() + T;
    let mut base = board_freq_writes(&board, 0);
    while base <= 0 {
        assert!(
            Instant::now() < deadline,
            "board never received an initial frequency write"
        );
        std::thread::sleep(Duration::from_millis(200));
        base = board_freq_writes(&board, 0);
    }

    client.emit(
        "set_scan",
        &json!({
            "node": 0,
            "min_scan_frequency": 5645,
            "max_scan_frequency": 5945,
            "max_scan_interval": 80,
            "min_scan_interval": 5,
            "scan_zoom": 2,
        }),
    );

    // the sweep must retune the node: the board sees new frequency writes
    let deadline = Instant::now() + T;
    let mut writes = board_freq_writes(&board, 0);
    while writes <= base {
        assert!(
            Instant::now() < deadline,
            "scan sweep never retuned the board slot (freq_writes stuck at {})",
            writes
        );
        std::thread::sleep(Duration::from_millis(200));
        writes = board_freq_writes(&board, 0);
    }

    // and the swept frequency stays inside the requested band
    let log = board_log(&board).expect("board log readable");
    let swept = log["freq_values"][0].as_i64().unwrap_or(-1);
    assert!(
        (5645..=5945).contains(&swept),
        "swept frequency left the requested band: {}",
        swept
    );

    client.disconnect();
    server.stop();
}
