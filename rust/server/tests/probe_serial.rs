//! Probing of a serial port added at runtime (serial_node.py ProbeSerial /
//! probe_deadline / per-call time limits) and the missing-port log level:
//!
//! - a missing configured port is logged as a warning, or as an error for the
//!   on-board UART of an S32_BPill (test_missing_port_log_level)
//! - a silent port is abandoned within its probe time budget and the server
//!   stays responsive while it is probed
//! - a fake C5MK board on a pty still discovers normally, both as a configured
//!   port and when added at runtime through the band scanner

mod common;

use common::*;
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

fn python() -> String {
    std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python3".to_string())
}

struct SilentPty {
    child: Child,
    port: String,
}

impl Drop for SilentPty {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Starts tests/fixtures/silent_pty.py: a pty that opens but never answers.
fn start_silent_pty() -> SilentPty {
    let dir = std::env::temp_dir().join(format!(
        "rh_silent_pty_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let port_file = dir.join("port");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/silent_pty.py");
    let child = Command::new(python())
        .arg(script)
        .arg("--port-file")
        .arg(&port_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn silent_pty.py");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            let port = text.trim().to_string();
            if !port.is_empty() {
                return SilentPty { child, port };
            }
        }
        if Instant::now() > deadline {
            panic!("silent pty did not create its port (python: {})", python());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// socket.io acks carry the handler's return value as the first argument
fn ack_value(ack: Value) -> Value {
    ack.as_array()
        .and_then(|a| a.first().cloned())
        .unwrap_or(ack)
}

fn config_with_ports(ports: &[&str]) -> Value {
    json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "HTTP_PORT": 0,
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "SERIAL_PORTS": ports,
        }
    })
}

fn config_with_ports_s32(ports: &[&str]) -> Value {
    json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "HTTP_PORT": 0,
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "FORCE_S32_BPILL_FLAG": true,
            "SERIAL_PORTS": ports,
        }
    })
}

/// The "Error initializing configured serial node" log line for `port`.
fn port_failure_line<'a>(text: &'a str, port: &str) -> Option<&'a str> {
    text.lines().find(|line| {
        line.contains("Error initializing configured serial node") && line.contains(port)
    })
}

#[test]
fn missing_port_log_level_matches_the_python_matrix() {
    // src/tests/test_socket_ports.py test_missing_port_log_level:
    //   ('/dev/ttyAMA97', False,  'WARNING') — missing port
    //   ('/dev/ttyAMA97', True,   'ERROR')   — S32_BPill on-board UART
    //   ('/dev/ttyACM97', True,   'WARNING') — missing USB port
    //   ('/dev/ttyACM97', runtime,'WARNING') — port added at runtime
    let mut server = spawn_server_with_config(&config_with_ports(&["/dev/rh-no-such-port"]));
    let text = server.wait_for_log_file("/dev/rh-no-such-port", T);
    let line = port_failure_line(&text, "/dev/rh-no-such-port").expect("port failure log line");
    assert!(
        line.contains("[WARNING]"),
        "a missing configured port is a WARNING: {}",
        line
    );
    server.stop();

    // S32_BPill on-board UART port: logged as an ERROR
    let mut server = spawn_server_with_config(&config_with_ports_s32(&["/dev/ttyAMA97"]));
    let text = server.wait_for_log_file("/dev/ttyAMA97", T);
    let line = port_failure_line(&text, "/dev/ttyAMA97").expect("S32_BPill port failure log line");
    assert!(
        line.contains("[ERROR]"),
        "the S32_BPill on-board UART port must be an ERROR: {}",
        line
    );
    server.stop();

    // S32_BPill with a missing USB port: still "missing" -> WARNING
    let mut server = spawn_server_with_config(&config_with_ports_s32(&["/dev/ttyACM97"]));
    let text = server.wait_for_log_file("/dev/ttyACM97", T);
    let line = port_failure_line(&text, "/dev/ttyACM97").expect("missing USB port failure line");
    assert!(
        line.contains("[WARNING]"),
        "a missing S32_BPill USB port is a WARNING: {}",
        line
    );
    server.stop();

    // a port added at runtime (band_scan_port): its failure is reported to the
    // user, so it is a WARNING rather than an error
    let mut server = spawn_server_with_config(&config_with_ports(&[]));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    let ack = ack_value(client.emit_ack_payload(
        "band_scan_port",
        &json!({"port": "/dev/rh-no-such-port"}),
        T,
    ));
    assert!(
        ack["error"].as_str().unwrap_or("").contains("Unable to connect"),
        "ack: {}",
        ack
    );
    let text = server.wait_for_log_file("/dev/rh-no-such-port", T);
    let line = port_failure_line(&text, "/dev/rh-no-such-port").expect("runtime port failure line");
    assert!(
        line.contains("[WARNING]"),
        "a port added at runtime fails as a WARNING: {}",
        line
    );
    client.disconnect();
    server.stop();
}

#[test]
fn silent_port_probe_is_bounded_by_the_time_budget() {
    // The default probe budget is PROBE_TIME_LIMIT_SECS (30 s); the test sets
    // it to 1 s (the Python tests patch the same constant) so a silent port
    // is abandoned quickly.
    let silent = start_silent_pty();
    let mut server = spawn_server_with_config_env(
        &config_with_ports(&[]),
        &[("RH_PROBE_TIME_LIMIT_SECS", "1.0")],
    );
    let port = silent.port.clone();
    let base = server.base_url.clone();
    let handle = std::thread::spawn(move || {
        let mut client = SocketClient::connect(&base);
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        let ack = client.emit_ack_payload(
            "band_scan_port",
            &json!({"port": port}),
            Duration::from_secs(20),
        );
        let elapsed = started.elapsed();
        client.disconnect();
        (ack_value(ack), elapsed)
    });

    // the probe must not hold up the server
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    let status = http_get_json(&format!("{}/api/status", server.base_url))
        .expect("server answers while a port is being probed");
    assert!(status.is_object(), "status: {}", status);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "server is held up by the probe ({:?})",
        started.elapsed()
    );

    let (ack, elapsed) = handle.join().expect("probe thread");
    assert!(
        ack["error"].as_str().unwrap_or("").contains("Unable to connect"),
        "ack: {}",
        ack
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "the probe of a silent port took {:?}, beyond its time budget",
        elapsed
    );

    let text = server.wait_for_log_file("no node found within", T);
    let line = text
        .lines()
        .find(|l| l.contains("no node found within") && l.contains(&silent.port))
        .unwrap_or_else(|| panic!("no timeout log line for {}:\n{}", silent.port, text));
    assert!(
        line.contains("[WARNING]"),
        "a probe timeout on a runtime port is a WARNING: {}",
        line
    );
    server.stop();
}

#[test]
fn fake_board_on_a_pty_still_discovers() {
    let board = start_fake_c5mk_board();

    // a configured port: the normal startup discovery path
    let mut server = spawn_server_with_config(&config_with_ports(&[board.port.as_str()]));
    let deadline = Instant::now() + T;
    while !server.log_tail().contains("Found 8 serial node(s)") {
        assert!(
            Instant::now() < deadline,
            "hardware never discovered:\n{}",
            server.log_tail()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    server.stop();

    // a port added at runtime (band_scan_port): probes through ProbeSerial.
    // (the board exits when its pty's last slave is closed, so start a fresh
    // one for the second server)
    drop(board);
    let board = start_fake_c5mk_board();
    let mut server = spawn_server_with_config(&config_with_ports(&[]));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    let mut ack = Value::Null;
    for _ in 0..10 {
        ack = ack_value(client.emit_ack_payload(
            "band_scan_port",
            &json!({"port": board.port}),
            T,
        ));
        if ack["error"].is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(ack["error"].is_null(), "selecting the port failed: {}", ack);

    let status = ack_value(client.emit_ack_payload("band_scan_open", &json!({}), T));
    assert_eq!(status["port"], board.port.as_str(), "status: {}", status);
    assert_eq!(status["type"], "esp32", "status: {}", status);
    client.disconnect();
    server.stop();
}
