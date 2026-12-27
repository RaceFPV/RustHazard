//! Network serial ports: a serial port given as a URL ("socket://host:port"),
//! e.g. a node behind a TCP-to-serial bridge.
//!
//! Port of `src/interface/url_port.py` (helpers, probe result cache + retry
//! backoff, socket tuning) together with the `socket://` URL handler from
//! pyserial that `src/interface/serial_node.py` uses for URL ports (a
//! serial-like TCP stream with read/write timeouts).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const CONNECT_TIMEOUT_SECS: f64 = 1.0; // limit for connecting to a network node
pub const REPLY_TIMEOUT_SECS: f64 = 0.5; // time for a node to answer a probe
pub const RETRY_MIN_SECS: f64 = 2.0; // time between attempts to reach a network node: doubled after each failed one,
pub const RETRY_MAX_SECS: f64 = 10.0; //  up to this
pub const PROBE_OK_SECS: f64 = 2.0; // how long the result of a successful probe is reused
pub const CLOSE_DELAY_SECS: f64 = 0.3; // time for a (single-client) bridge to notice that a probe's connection was closed
pub const KEEPALIVE_IDLE_SECS: u64 = 5; // TCP keepalive: idle time before the first probe,
pub const KEEPALIVE_INTVL_SECS: u64 = 1; //  time between probes,
pub const KEEPALIVE_COUNT: u32 = 3; //  and failed probes after which the connection is dropped

/// serial_node.py NET_READ_TIMEOUT_SECS: read timeout for a network port
pub const NET_READ_TIMEOUT_SECS: f64 = 0.1;
/// serial_node.py SERIAL_WRITE_TIMEOUT_SECS: limit for a blocked write while
/// probing for a node
pub const SERIAL_WRITE_TIMEOUT_SECS: f64 = 1.0;

pub const REVISION_REQUEST: [u8; 1] = [0x22]; // READ_REVISION_CODE
pub const REVISION_REPLY_SIZE: usize = 3; // two bytes and checksum

/// Returns True if the given port is a URL (e.g. "socket://host:port") rather
/// than a device (url_port.is_url_port).
pub fn is_url_port(port: &str) -> bool {
    port.contains("://")
}

/// Returns (host, port) for a "socket://" URL, or None.  (Not "rfc2217://":
/// pyserial waits at least 50 ms for a reply to each input flush there, which
/// is too slow for polling nodes.) (url_port.url_port_address)
pub fn url_port_address(port: &str) -> Option<(String, u16)> {
    if port != port.trim() {
        return None;
    }
    let (scheme, rest) = port.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("socket") {
        return None;
    }
    // netloc ends at '/', '?' or '#' (urlsplit)
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    // strip any userinfo
    let hostport = match netloc.rfind('@') {
        Some(i) => &netloc[i + 1..],
        None => netloc,
    };
    let (host, port_str) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        // bracketed IPv6 literal
        let end = after_bracket.find(']')?;
        let host = &after_bracket[..end];
        let tail = &after_bracket[end + 1..];
        let port_str = tail.strip_prefix(':')?;
        (host, port_str)
    } else {
        let (host, port_str) = hostport.rsplit_once(':')?;
        if host.contains(':') {
            return None; // malformed IPv6 literal without brackets
        }
        (host, port_str)
    };
    if host.is_empty() || port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port_num: u16 = port_str.parse().ok()?;
    Some((host.to_ascii_lowercase(), port_num))
}

/// Returns the time to wait after one more failed attempt (url_port.next_retry_delay).
pub fn next_retry_delay(delay: f64) -> f64 {
    (delay * 2.0).min(RETRY_MAX_SECS)
}

/// Returns True if the given data is a valid reply to READ_REVISION_CODE
/// (url_port.is_revision_reply).
pub fn is_revision_reply(data: &[u8]) -> bool {
    data.len() == REVISION_REPLY_SIZE
        && (data[0] != 0 || data[1] != 0)
        && data[0].wrapping_add(data[1]) == data[2]
}

/// Sets up the TCP socket of a network node: no Nagle delay (the node protocol
/// sends small requests, some without a reply, so Nagle plus delayed ACKs
/// would stall them 40-200 ms), and keepalive so that a dead connection is
/// noticed (url_port.tune_socket).
pub fn tune_socket(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        tracing::warn!("Unable to set TCP_NODELAY on network node: {}", e);
    }
    let sock = socket2::SockRef::from(stream);
    #[allow(unused_mut)]
    let mut keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(KEEPALIVE_IDLE_SECS));
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "emscripten",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "visionos",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "windows",
        target_os = "cygwin",
        target_os = "nuttx",
    ))]
    {
        keepalive = keepalive
            .with_interval(Duration::from_secs(KEEPALIVE_INTVL_SECS))
            .with_retries(KEEPALIVE_COUNT);
    }
    if let Err(e) = sock.set_tcp_keepalive(&keepalive) {
        tracing::debug!("Unable to set TCP keepalive on network node: {}", e);
    }
}

/// A port that can be probed for a node (serial_node.open_port_answers).
pub trait ProbePort {
    fn reset_input(&mut self);
    fn write_bytes(&mut self, data: &[u8]) -> bool;
    fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// Returns True if a node answers on the given open port object (blocks for up
/// to its read timeout) (url_port.open_port_answers).
pub fn open_port_answers(port: &mut dyn ProbePort) -> bool {
    port.reset_input();
    if !port.write_bytes(&REVISION_REQUEST) {
        return false;
    }
    let mut data = [0u8; REVISION_REPLY_SIZE];
    let mut n = 0usize;
    while n < REVISION_REPLY_SIZE {
        match port.read_bytes(&mut data[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return false,
        }
    }
    is_revision_reply(&data[..n])
}

fn connect_to(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address")))
}

/// A serialport-style stream over a TCP connection to "socket://host:port"
/// (pyserial's socket:// URL handler used by serial_node.new_port_obj).
pub struct TcpSerialPort {
    stream: TcpStream,
    port: String,
    baud_rate: u32,
}

impl TcpSerialPort {
    pub fn open(port: &str, baud_rate: u32) -> io::Result<TcpSerialPort> {
        let (host, port_num) = url_port_address(port).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unsupported port URL '{}' (use 'socket://host:port')", port),
            )
        })?;
        // open_serial_port: connect with a time limit, then tune the socket
        let stream = connect_to(&host, port_num, Duration::from_secs_f64(CONNECT_TIMEOUT_SECS))?;
        tune_socket(&stream);
        stream.set_read_timeout(Some(Duration::from_secs_f64(NET_READ_TIMEOUT_SECS)))?;
        stream.set_write_timeout(Some(Duration::from_secs_f64(
            SERIAL_WRITE_TIMEOUT_SECS,
        )))?;
        Ok(TcpSerialPort {
            stream,
            port: port.to_string(),
            baud_rate,
        })
    }

    #[allow(dead_code)] // pyserial's port.name / baudrate (used by tests and logs)
    pub fn name(&self) -> &str {
        &self.port
    }

    #[allow(dead_code)] // pyserial's baudrate
    pub fn baud_rate(&self) -> u32 {
        self.baud_rate
    }

    /// Number of bytes waiting in the input buffer (pyserial in_waiting).
    pub fn bytes_to_read(&self) -> u32 {
        bytes_available(&self.stream).unwrap_or(0)
    }

    /// reset_input_buffer / flushInput: discard pending input.
    pub fn clear_input(&self) {
        if let Ok(n) = bytes_available(&self.stream) {
            let mut remaining = n as usize;
            let mut buf = [0u8; 1024];
            while remaining > 0 {
                let want = remaining.min(buf.len());
                let mut reader = &self.stream;
                match reader.read(&mut buf[..want]) {
                    Ok(0) => break,
                    Ok(k) => remaining -= k,
                    Err(_) => break,
                }
            }
        }
    }

    /// url_port.open_port_alive: False if the connection was closed or has
    /// failed; sends nothing (dead peers are found by TCP keepalive) and takes
    /// no received data.
    pub fn alive(&self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut buf = [0u8; 1];
        let alive = match self.stream.peek(&mut buf) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                true
            }
            Err(_) => false,
        };
        let _ = self.stream.set_nonblocking(false);
        alive
    }
}

/// url_port.open_port_alive
pub fn open_port_alive(port: &TcpSerialPort) -> bool {
    port.alive()
}

impl Read for TcpSerialPort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(0); // read timeout: no data (pyserial read returns b'')
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Write for TcpSerialPort {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.stream.write(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "write timeout"));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl ProbePort for TcpSerialPort {
    fn reset_input(&mut self) {
        self.clear_input();
    }

    fn write_bytes(&mut self, data: &[u8]) -> bool {
        self.write_all(data).is_ok()
    }

    fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf)
    }
}

#[cfg(unix)]
fn bytes_available(stream: &TcpStream) -> io::Result<u32> {
    use std::os::unix::io::AsRawFd;
    let mut n: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(stream.as_raw_fd(), libc::FIONREAD, &mut n) };
    if rc == 0 {
        Ok(n.max(0) as u32)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn bytes_available(stream: &TcpStream) -> io::Result<u32> {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    extern "system" {
        fn ioctlsocket(socket: usize, cmd: i32, argp: *mut u32) -> i32;
    }
    const FIONREAD: i32 = 0x4004667F;
    let mut n: u32 = 0;
    let rc = unsafe { ioctlsocket(stream.as_raw_socket() as usize, FIONREAD, &mut n) };
    if rc == 0 {
        Ok(n)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn bytes_available(_stream: &TcpStream) -> io::Result<u32> {
    Ok(0)
}

// -- probing of configured network ports (url_port._probe / url_port_answers) --

#[derive(Clone, Copy)]
struct ProbeResult {
    time: f64,
    answered: bool,
    use_secs: f64,
}

fn probe_results() -> &'static Mutex<HashMap<String, ProbeResult>> {
    static RESULTS: OnceLock<Mutex<HashMap<String, ProbeResult>>> = OnceLock::new();
    RESULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clears the probe result cache (src/tests/test_socket_ports.py clears
/// url_port._probe_results; tests only).
#[cfg(test)]
pub fn clear_probe_results() {
    probe_results().lock().unwrap().clear();
}

fn probe(port: &str) -> bool {
    let Some((host, port_num)) = url_port_address(port) else {
        return false;
    };
    let mut data: Vec<u8> = Vec::new();
    let connect_timeout = Duration::from_secs_f64(CONNECT_TIMEOUT_SECS);
    if let Ok(mut stream) = connect_to(&host, port_num, connect_timeout) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs_f64(REPLY_TIMEOUT_SECS)));
        let _ = stream.set_nodelay(true);
        if stream.write_all(&REVISION_REQUEST).is_ok() {
            let end = Instant::now() + Duration::from_secs_f64(REPLY_TIMEOUT_SECS);
            let mut buf = [0u8; 1];
            while data.len() < REVISION_REPLY_SIZE && Instant::now() < end {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }
    let answered = is_revision_reply(&data);
    if answered {
        // the port is likely to be opened next
        std::thread::sleep(Duration::from_secs_f64(CLOSE_DELAY_SECS));
    }
    answered
}

/// Returns True if a node answers at the given URL; a bridge that accepts the
/// connection with no node behind it doesn't count.  Not to be used while the
/// port is open: single-client bridges would drop the open connection.  Results
/// are reused for a while (longer after repeated failures).
/// (url_port.url_port_answers)
pub fn url_port_answers(port: &str) -> bool {
    let now = crate::state::monotonic();
    let last = probe_results().lock().unwrap().get(port).copied();
    if let Some(last) = last {
        if now - last.time < last.use_secs {
            return last.answered;
        }
    }
    let answered = probe(port);
    let use_secs = if answered {
        PROBE_OK_SECS
    } else if let Some(last) = last {
        if !last.answered {
            next_retry_delay(last.use_secs)
        } else {
            RETRY_MIN_SECS
        }
    } else {
        RETRY_MIN_SECS
    };
    let time = crate::state::monotonic();
    probe_results().lock().unwrap().insert(
        port.to_string(),
        ProbeResult {
            time,
            answered,
            use_secs,
        },
    );
    answered
}

#[cfg(test)]
pub mod fake_node {
    //! A multi-node processor behind a TCP server, answering the RotorHazard
    //! node protocol (mirrors the FakeNode in src/tests/test_socket_ports.py).

    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    pub const API_LEVEL: u8 = 36;

    // write commands and their data lengths (each followed by a checksum byte)
    const WRITE_LENGTHS: &[(u8, usize)] = &[
        (0x7A, 1),
        (0x51, 2),
        (0x71, 1),
        (0x72, 1),
        (0x75, 2),
        (0x78, 1),
    ];

    struct State {
        running: AtomicBool,
        silent: AtomicBool,
        pub conns: AtomicUsize,
        pub read_replies: AtomicUsize,
        cur: Mutex<usize>,
        freq: Mutex<Vec<u16>>,
        enter_at: Mutex<Vec<u8>>,
        exit_at: Mutex<Vec<u8>>,
        ignore: Mutex<HashSet<u8>>,
    }

    pub struct FakeNode {
        pub port: u16,
        state: Arc<State>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl FakeNode {
        pub fn start(seats: usize) -> FakeNode {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake node");
            let port = listener.local_addr().unwrap().port();
            Self::with_listener(listener, port, seats)
        }

        fn with_listener(listener: TcpListener, port: u16, seats: usize) -> FakeNode {
            listener.set_nonblocking(true).unwrap();
            let state = Arc::new(State {
                running: AtomicBool::new(true),
                silent: AtomicBool::new(false),
                conns: AtomicUsize::new(0),
                read_replies: AtomicUsize::new(0),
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

        pub fn port(&self) -> u16 {
            self.port
        }

        pub fn stop(&mut self) {
            self.state.running.store(false, Ordering::SeqCst);
            if let Some(t) = self.accept_thread.take() {
                let _ = t.join();
            }
        }

        pub fn set_silent(&self, silent: bool) {
            self.state.silent.store(silent, Ordering::SeqCst);
        }

        pub fn set_ignore(&self, cmd: u8) {
            self.state.ignore.lock().unwrap().insert(cmd);
        }

        pub fn connections(&self) -> usize {
            self.state.conns.load(Ordering::SeqCst)
        }

        pub fn read_replies(&self) -> usize {
            self.state.read_replies.load(Ordering::SeqCst)
        }

        pub fn cur(&self) -> usize {
            *self.state.cur.lock().unwrap()
        }

        pub fn freq(&self, slot: usize) -> u16 {
            self.state.freq.lock().unwrap()[slot]
        }
    }

    impl Drop for FakeNode {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn text(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.resize(16, 0);
        v.truncate(16);
        v
    }

    fn make_reply(state: &State, cmd: u8) -> Option<Vec<u8>> {
        let c = *state.cur.lock().unwrap();
        Some(match cmd {
            0x22 => vec![0x25, API_LEVEL],
            0x39 => vec![state.freq.lock().unwrap().len() as u8],
            0x3A => vec![c as u8],
            0x3C => vec![c as u8],
            0x3D => text("1.2.3"),
            0x3E => text("Nov 26 2026"),
            0x3F => text("12:00:00"),
            0x40 => text("FAKE"),
            0x11 => vec![0, 0],
            0x03 => state.freq.lock().unwrap()[c].to_be_bytes().to_vec(),
            0x04 => vec![1], // TEST_RX_REGISTER: receiver module present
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

    fn read_exact(
        conn: &mut TcpStream,
        state: &State,
        n: usize,
    ) -> std::io::Result<Option<Vec<u8>>> {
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

    fn serve(mut conn: TcpStream, state: Arc<State>) {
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
            if state.silent.load(Ordering::SeqCst)
                || state.ignore.lock().unwrap().contains(&cmd)
            {
                continue;
            }
            let Some(reply) = make_reply(&state, cmd) else {
                continue;
            };
            let mut out = reply.clone();
            out.push(
                reply
                    .iter()
                    .fold(0u8, |acc, b| acc.wrapping_add(*b)),
            );
            if conn.write_all(&out).is_err() {
                break;
            }
            state.read_replies.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_helpers() {
        assert!(is_url_port("socket://gate1.local:2217"));
        assert!(!is_url_port("/dev/ttyACM0"));
        assert!(!is_url_port("COM3"));
        assert_eq!(
            url_port_address("socket://gate1.local:2217"),
            Some(("gate1.local".to_string(), 2217))
        );
        assert_eq!(
            url_port_address("Socket://Gate1.local:2217"),
            Some(("gate1.local".to_string(), 2217))
        );
        assert_eq!(
            url_port_address("socket://[::1]:2217"),
            Some(("::1".to_string(), 2217))
        );
        assert_eq!(url_port_address("rfc2217://10.0.0.5:4000"), None); // not supported
        assert_eq!(url_port_address("socket://nohostport"), None);
        assert_eq!(url_port_address(" socket://gate1.local:2217"), None);
        assert_eq!(url_port_address("socket://gate1.local:2217 "), None);
        assert_eq!(url_port_address("loop://"), None);
        assert_eq!(url_port_address("socket://gate1.local:99999"), None);
        assert_eq!(url_port_address("socket://gate1.local:abc"), None);
        assert_eq!(url_port_address("socket://:2217"), None);
    }

    #[test]
    fn retry_delay_doubles_up_to_max() {
        assert_eq!(next_retry_delay(RETRY_MIN_SECS), 4.0);
        assert_eq!(next_retry_delay(4.0), 8.0);
        assert_eq!(next_retry_delay(8.0), RETRY_MAX_SECS);
        assert_eq!(next_retry_delay(RETRY_MAX_SECS), RETRY_MAX_SECS);
    }

    #[test]
    fn revision_reply_validation() {
        // 0x25 verification byte, API level 36, checksum 0x49
        assert!(is_revision_reply(&[0x25, 0x24, 0x49]));
        assert!(is_revision_reply(&[0x00, 0x01, 0x01]));
        assert!(!is_revision_reply(&[0x00, 0x00, 0x00])); // both zero: not a reply
        assert!(!is_revision_reply(&[0x25, 0x24])); // short
        assert!(!is_revision_reply(&[0x25, 0x24, 0x00])); // bad checksum
        assert!(!is_revision_reply(&[0x25, 0x24, 0x49, 0x00])); // long
    }

    #[test]
    fn tune_socket_sets_nodelay_and_keepalive() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let stream = TcpStream::connect(addr).unwrap();
        tune_socket(&stream);
        let sock = socket2::SockRef::from(&stream);
        assert!(sock.tcp_nodelay().unwrap());
        assert!(sock.keepalive().unwrap());
        let _ = accept.join();
    }

    #[test]
    fn probe_cache_reuses_answers_and_backs_off_failures() {
        clear_probe_results();
        let fake = fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        // a successful probe answers and is reused for PROBE_OK_SECS (without
        // connecting again); the probe waits for a bridge to see the close
        let started = Instant::now();
        assert!(url_port_answers(&url));
        assert!(
            started.elapsed() >= Duration::from_secs_f64(CLOSE_DELAY_SECS - 0.05),
            "probe should wait CLOSE_DELAY_SECS after a successful answer"
        );
        let conns = fake.connections();
        assert!(url_port_answers(&url));
        assert_eq!(fake.connections(), conns, "cached probe must not reconnect");
        {
            let mut map = probe_results().lock().unwrap();
            let entry = map.get_mut(&url).unwrap();
            assert_eq!(entry.use_secs, PROBE_OK_SECS);
        }

        // a failed probe is also cached, and repeated failures back off
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let dead = format!("socket://127.0.0.1:{}", dead_port);
        clear_probe_results();
        assert!(!url_port_answers(&dead));
        assert_eq!(
            probe_results().lock().unwrap().get(&dead).unwrap().use_secs,
            RETRY_MIN_SECS
        );
        let mut expected = RETRY_MIN_SECS;
        for _ in 0..4 {
            {
                let mut map = probe_results().lock().unwrap();
                let entry = map.get_mut(&dead).unwrap();
                entry.time -= entry.use_secs + 1.0; // make the cached result expire
            }
            assert!(!url_port_answers(&dead));
            expected = next_retry_delay(expected);
            assert_eq!(
                probe_results().lock().unwrap().get(&dead).unwrap().use_secs,
                expected
            );
        }
        assert_eq!(expected, RETRY_MAX_SECS);

        // a success after a failure uses the normal reuse time again
        {
            let mut map = probe_results().lock().unwrap();
            let entry = map.get_mut(&dead).unwrap();
            entry.answered = true;
            entry.time -= entry.use_secs + 1.0;
        }
        assert!(!url_port_answers(&dead)); // still failing: last answer true -> RETRY_MIN
        assert_eq!(
            probe_results().lock().unwrap().get(&dead).unwrap().use_secs,
            RETRY_MIN_SECS
        );
    }

    #[test]
    fn open_port_answers_and_alive_over_tcp() {
        let fake = fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let mut port = TcpSerialPort::open(&url, 115200).expect("open tcp port");
        assert!(port.alive());
        assert!(open_port_answers(&mut port));
        // the input buffer is reset before the next probe
        assert!(open_port_answers(&mut port));
        assert_eq!(port.bytes_to_read(), 0);
        assert_eq!(port.name(), url);
        assert_eq!(port.baud_rate(), 115200);

        // a silent node does not answer (within the port's read timeout)
        fake.set_silent(true);
        let started = Instant::now();
        assert!(!open_port_answers(&mut port));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "probe waits at most the read timeout"
        );
    }

    #[test]
    fn open_port_alive_detects_a_closed_connection() {
        let fake = fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let port = TcpSerialPort::open(&url, 115200).expect("open tcp port");
        assert!(open_port_alive(&port));
        // ask the server to close the connection: stop() closes the listener,
        // then a second connection's peer closes when the fake stops
        drop(fake);
        // give the server thread time to close the accepted socket
        let deadline = Instant::now() + Duration::from_secs(2);
        while open_port_alive(&port) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!open_port_alive(&port));
    }
}
