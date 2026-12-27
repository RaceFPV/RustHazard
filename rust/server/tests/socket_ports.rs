//! Network serial ports ("socket://host:port" in SERIAL_PORTS): a node behind
//! a TCP-to-serial bridge.
//!
//! Mirrors src/tests/test_socket_ports.py at the server level: a local TCP
//! fake node server answers the RotorHazard protocol, the server discovers
//! the node(s) over the socket, polls lap stats, lists the port as a network
//! node, reports its status and refuses it for node firmware updates.
//! Reference: src/interface/url_port.py, src/interface/serial_node.py.

mod common;

use common::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);
const API_LEVEL: u8 = 36;

// write commands and their data lengths (each followed by a checksum byte)
const WRITE_LENGTHS: &[(u8, usize)] = &[
    (0x7A, 1),
    (0x51, 2),
    (0x71, 1),
    (0x72, 1),
    (0x75, 2),
    (0x78, 1),
];

/// socket.io acks carry the handler's return value as the first argument
fn ack_value(ack: Value) -> Value {
    ack.as_array().and_then(|a| a.first().cloned()).unwrap_or(ack)
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// A multi-node processor behind a TCP server, answering the RotorHazard
/// node protocol (FakeNode in src/tests/test_socket_ports.py).
struct FakeNode {
    port: u16,
    state: Arc<FakeState>,
    accept_thread: Option<JoinHandle<()>>,
}

struct FakeState {
    running: AtomicBool,
    silent: AtomicBool,
    conns: AtomicUsize,
    read_replies: AtomicUsize,
    lap_reads: AtomicUsize,
    cur: Mutex<usize>,
    freq: Mutex<Vec<u16>>,
    enter_at: Mutex<Vec<u8>>,
    exit_at: Mutex<Vec<u8>>,
    ignore: Mutex<HashSet<u8>>,
}

impl FakeNode {
    fn start(seats: usize) -> FakeNode {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake node");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(FakeState {
            running: AtomicBool::new(true),
            silent: AtomicBool::new(false),
            conns: AtomicUsize::new(0),
            read_replies: AtomicUsize::new(0),
            lap_reads: AtomicUsize::new(0),
            cur: Mutex::new(0),
            freq: Mutex::new(vec![5658; seats]),
            enter_at: Mutex::new(vec![96; seats]),
            exit_at: Mutex::new(vec![80; seats]),
            ignore: Mutex::new(HashSet::new()),
        });
        let st = state.clone();
        let accept_thread = thread::spawn(move || {
            while st.running.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        st.conns.fetch_add(1, Ordering::SeqCst);
                        let st = st.clone();
                        thread::spawn(move || serve(conn, st));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        FakeNode {
            port,
            state,
            accept_thread: Some(accept_thread),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn connections(&self) -> usize {
        self.state.conns.load(Ordering::SeqCst)
    }

    fn lap_reads(&self) -> usize {
        self.state.lap_reads.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    fn read_replies(&self) -> usize {
        self.state.read_replies.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    fn set_silent(&self, silent: bool) {
        self.state.silent.store(silent, Ordering::SeqCst);
    }

    #[allow(dead_code)]
    fn set_ignore(&self, cmd: u8) {
        self.state.ignore.lock().unwrap().insert(cmd);
    }
}

impl Drop for FakeNode {
    fn drop(&mut self) {
        self.state.running.store(false, Ordering::SeqCst);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

fn text(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.resize(16, 0);
    v.truncate(16);
    v
}

fn make_reply(state: &FakeState, cmd: u8) -> Option<Vec<u8>> {
    let c = *state.cur.lock().unwrap();
    Some(match cmd {
        0x22 => vec![0x25, API_LEVEL], // READ_REVISION_CODE
        0x39 => vec![state.freq.lock().unwrap().len() as u8],
        0x3A => vec![c as u8],
        0x3C => vec![c as u8],
        0x3D => text("1.2.3"),
        0x3E => text("Nov 26 2026"),
        0x3F => text("12:00:00"),
        0x40 => text("FAKE"),
        0x11 => vec![0, 0],
        0x03 => state.freq.lock().unwrap()[c].to_be_bytes().to_vec(),
        0x04 => vec![1],
        0x31 => vec![state.enter_at.lock().unwrap()[c]],
        0x32 => vec![state.exit_at.lock().unwrap()[c]],
        0x23 => vec![120],
        0x24 => vec![40],
        // lap 0, 1000 ms since pass, level 50, node peak 120, pass peak 0, loop 2000 us
        0x0D => vec![0, 0x03, 0xE8, 50, 120, 0, 0x07, 0xD0],
        // no crossing, pass nadir 0, node nadir 40, no queued extremum
        0x0E => vec![0, 0, 40, 0, 0, 0, 0, 0],
        _ => return None,
    })
}

fn read_exact(conn: &mut TcpStream, state: &FakeState, n: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut data = Vec::with_capacity(n);
    while data.len() < n {
        if !state.running.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut buf = [0u8; 64];
        let want = (n - data.len()).min(buf.len());
        match conn.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "closed",
                ))
            }
            Ok(k) => data.extend_from_slice(&buf[..k]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Some(data))
}

fn serve(mut conn: TcpStream, state: Arc<FakeState>) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_read_timeout(Some(Duration::from_millis(100)));
    loop {
        if !state.running.load(Ordering::SeqCst) {
            break;
        }
        let cmd = match read_exact(&mut conn, &state, 1) {
            Ok(Some(b)) => b[0],
            Ok(None) => continue,
            Err(_) => break,
        };
        if let Some(&(_, len)) = WRITE_LENGTHS.iter().find(|(c, _)| *c == cmd) {
            let data = match read_exact(&mut conn, &state, len + 1) {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(_) => break,
            };
            let seats = state.freq.lock().unwrap().len();
            let c = (*state.cur.lock().unwrap()).min(seats.saturating_sub(1));
            match cmd {
                0x7A => *state.cur.lock().unwrap() = (data[0] as usize).min(seats - 1),
                0x51 => {
                    let v = u16::from_be_bytes([data[0], data[1]]);
                    state.freq.lock().unwrap()[c] = v;
                }
                0x71 => state.enter_at.lock().unwrap()[c] = data[0],
                0x72 => state.exit_at.lock().unwrap()[c] = data[0],
                _ => {}
            }
            continue;
        }
        if state.silent.load(Ordering::SeqCst) || state.ignore.lock().unwrap().contains(&cmd) {
            continue;
        }
        let Some(reply) = make_reply(&state, cmd) else {
            continue;
        };
        let mut out = reply.clone();
        out.push(reply.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)));
        if conn.write_all(&out).is_err() {
            break;
        }
        if cmd == 0x0D || cmd == 0x0E {
            state.lap_reads.fetch_add(1, Ordering::SeqCst);
        }
        state.read_replies.fetch_add(1, Ordering::SeqCst);
    }
}

fn port_config(url: &str) -> Value {
    json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {
            "HTTP_PORT": 0,
            "DEBUG": false,
            "MOCK_NODE_SIGNAL": "0",
            "SERIAL_PORTS": [url]
        }
    })
}

#[test]
fn socket_port_node_is_discovered_polled_listed_and_refused_for_fwupd() {
    let fake = FakeNode::start(2);
    let url = format!("socket://127.0.0.1:{}", fake.port());
    let mut server = spawn_server_with_config(&port_config(&url));

    let deadline = Instant::now() + T;
    while !server.log_tail().contains("Found 2 serial node(s)") {
        assert!(
            Instant::now() < deadline,
            "nodes were not discovered over socket://:\n{}",
            server.log_tail()
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // the update loop polls lap stats over the socket (READ_LAP_PASS_STATS /
    // READ_LAP_EXTREMUMS) - node discovery and read over socket:// work
    let deadline = Instant::now() + T;
    while fake.lap_reads() < 2 {
        assert!(
            Instant::now() < deadline,
            "lap stats were never read from the network node"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(fake.connections() >= 1);

    let mut client = SocketClient::connect(&server.base_url);

    // List Ports: the configured network port is listed as a network node
    let reply = ack_value(client.emit_ack_payload("list_serial_ports", &json!({}), T));
    let entry = reply["ports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["device"] == json!(url))
        .unwrap_or_else(|| panic!("network port not listed: {}", reply));
    assert_eq!(entry["description"], "Network node");
    assert_eq!(entry["recommended"], json!(url));
    assert_eq!(entry["configured"], json!(url));
    assert!(
        !reply["configured_missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == &json!(url)),
        "configured network port reported missing: {}",
        reply
    );

    // the port status reports the seats on the connected port
    let status = ack_value(client.emit_ack_payload("get_serial_port_status", &json!({}), T));
    assert_eq!(status[&url]["state"], "connected", "status: {}", status);
    assert_eq!(status[&url]["nodes"], json!([1, 2]));

    // flashing of a network node is not supported
    let reply = ack_value(client.emit_ack_payload(
        "select_fwupd_port",
        &json!({"port": url}),
        T,
    ));
    assert_eq!(reply["ok"], false, "reply: {}", reply);
    assert_eq!(
        reply["message"],
        "Flashing of network nodes is not supported."
    );

    client.disconnect();
    server.stop();
}

#[test]
fn unreachable_network_port_is_not_connected_and_not_responding() {
    let url = format!("socket://127.0.0.1:{}", free_port());
    let mut server = spawn_server_with_config(&port_config(&url));

    // no listener: discovery fails quickly (connection refused) and the server
    // still starts (mock seats), no node is found on the network port
    let mut client = SocketClient::connect(&server.base_url);

    let reply = ack_value(client.emit_ack_payload("list_serial_ports", &json!({}), T));
    let entry = reply["ports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["device"] == json!(url))
        .unwrap_or_else(|| panic!("network port not listed: {}", reply));
    assert_eq!(entry["description"], "Network node (not responding)");
    assert!(
        !reply["configured_missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == &json!(url)),
        "configured network port reported missing: {}",
        reply
    );

    let status = ack_value(client.emit_ack_payload("get_serial_port_status", &json!({}), T));
    assert_eq!(status[&url]["state"], "not_connected", "status: {}", status);
    assert_eq!(status[&url]["nodes"], json!([]));

    let reply = ack_value(client.emit_ack_payload(
        "select_fwupd_port",
        &json!({"port": url}),
        T,
    ));
    assert_eq!(reply["ok"], false, "reply: {}", reply);
    assert_eq!(
        reply["message"],
        "Flashing of network nodes is not supported."
    );

    client.disconnect();
    server.stop();
}
