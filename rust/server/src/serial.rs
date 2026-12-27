//! Serial node interface — port of serial_node.py + the RHInterface
//! read/write protocol.  Speaks the RH node wire protocol (command byte,
//! payload, checksum) over a serial port.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info, warn};

use crate::url_port::{self, ProbePort};

// -- RH node command codes (RHInterface.py) --
// Some commands are not exercised by the server yet but are kept as
// documentation of the complete node wire protocol.
#[allow(dead_code)]
pub const READ_FREQUENCY: u8 = 0x03;
pub const READ_LAP_STATS: u8 = 0x05;
pub const READ_LAP_PASS_STATS: u8 = 0x0D;
pub const READ_LAP_EXTREMUMS: u8 = 0x0E;
pub const READ_RHFEAT_FLAGS: u8 = 0x11;
pub const READ_REVISION_CODE: u8 = 0x22;
pub const READ_NODE_RSSI_PEAK: u8 = 0x23;
#[allow(dead_code)]
pub const READ_NODE_RSSI_NADIR: u8 = 0x24;
pub const READ_ENTER_AT_LEVEL: u8 = 0x31;
pub const READ_EXIT_AT_LEVEL: u8 = 0x32;
#[allow(dead_code)]
pub const READ_TIME_MILLIS: u8 = 0x33;
pub const READ_MULTINODE_COUNT: u8 = 0x39;
#[allow(dead_code)]
pub const READ_CURNODE_INDEX: u8 = 0x3A;
pub const READ_NODE_SLOTIDX: u8 = 0x3C;
pub const READ_FW_VERSION: u8 = 0x3D;
#[allow(dead_code)]
pub const READ_FW_BUILDDATE: u8 = 0x3E;
#[allow(dead_code)]
pub const READ_FW_BUILDTIME: u8 = 0x3F;
pub const READ_FW_PROCTYPE: u8 = 0x40;

/// serial_node.TEXT_COMMAND_TIMEOUT_SECS: limit for the reply to a text command
/// sent to a node module
pub const TEXT_COMMAND_TIMEOUT_SECS: f64 = 1.0;
/// serial_node.TEXT_REPLY_MAX_BYTES: limit for the length of a text-command reply
pub const TEXT_REPLY_MAX_BYTES: usize = 8192;
/// serial_node.BOOTLOADER_CHILL_TIME: delay for USB to switch from bootloader
/// to serial mode
pub const BOOTLOADER_CHILL_TIME: f64 = 2.0;
/// serial_node.REOPEN_INTERVAL_SECS: time between attempts to reopen a serial
/// port lost due to an I/O error
pub const REOPEN_INTERVAL_SECS: f64 = 2.0;
/// serial_node.REOPEN_S32_DELAY_SECS: delay after reopening an S32_BPill port
/// (and a network port) before communicating with the node
pub const REOPEN_S32_DELAY_SECS: f64 = 0.25;
/// serial_node.NET_NO_DATA_LIMIT: consecutive reads with no reply after which
/// a network port counts as lost
pub const NET_NO_DATA_LIMIT: u32 = 8;
/// serial_node.NET_NO_DATA_SECS: once it has also sent nothing for this long
pub const NET_NO_DATA_SECS: f64 = 2.0;
/// serial_node.NET_STABLE_SECS: a network port lost again sooner than this
/// after a reopen is retried less often
pub const NET_STABLE_SECS: f64 = 30.0;

#[allow(dead_code)]
/// Node API 36+: does the RX module hold the frequency we just wrote?
pub const TEST_RX_REGISTER: u8 = 0x04;
/// RHInterface.MAX_FREQUENCY_RETRY_COUNT: full write+test attempts.
pub const MAX_FREQUENCY_RETRY_COUNT: u32 = 4;
/// Time for the RX5808 VCOs to settle after a frequency write before the
/// register is read (RHInterface.set_frequency: "20ms is optimal, 30ms is
/// safer, can be longer but not shorter").
pub const RX_REGISTER_SETTLE: std::time::Duration = std::time::Duration::from_millis(30);
pub const WRITE_FREQUENCY: u8 = 0x51;
/// band-scanner timing (RHInterface.SCAN_*): time for a node to send a new
/// frequency to its RX5808 (25 ms) and for it to settle (35 ms), and the
/// readings until the node's median filter (255 samples) follows a new frequency
pub const SCAN_TUNE_SECS: f64 = 0.060;
pub const SCAN_FILTER_SAMPLES: f64 = 140.0;
pub const SCAN_MIN_LOOP_SECS: f64 = 0.001;
pub const SCAN_MAX_LOOP_SECS: f64 = 0.002;
pub const WRITE_ENTER_AT_LEVEL: u8 = 0x71;
pub const WRITE_EXIT_AT_LEVEL: u8 = 0x72;
pub const WRITE_CURNODE_INDEX: u8 = 0x7A;
#[allow(dead_code)]
pub const SEND_STATUS_MESSAGE: u8 = 0x75;
pub const FORCE_END_CROSSING: u8 = 0x78;
#[allow(dead_code)]
pub const JUMP_TO_BOOTLOADER: u8 = 0x7E;

pub const MAX_RETRY_COUNT: u32 = 4;

/// LAPSTATS_FLAG_CROSSING (bit 0 of the lap-stats flags byte)
pub const LAPSTATS_FLAG_CROSSING: u8 = 0x01;
/// LAPSTATS_FLAG_PEAK (bit 1)
pub const LAPSTATS_FLAG_PEAK: u8 = 0x02;

pub const SERIAL_BAUD_RATES: [u32; 2] = [115200, 921600];

/// Verification value expected in the high byte of the revision code
/// (serial_node.py: `if rev_val and (rev_val >> 8) == 0x25`).
const REVISION_VERIFY_BYTE: u16 = 0x25;

// -- checksum helpers (RHInterface.py) --

pub fn calculate_checksum(data: &[u8]) -> u8 {
    // sum in a wider type to avoid u8 overflow (matches Python sum() & 0xFF)
    (data.iter().map(|&x| x as u64).sum::<u64>() & 0xFF) as u8
}

pub fn validate_checksum(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    calculate_checksum(&data[..data.len() - 1]) == data[data.len() - 1]
}

pub fn unpack_16(data: &[u8]) -> u16 {
    ((data[0] as u16) << 8) | data[1] as u16
}

pub fn pack_16(data: u16) -> Vec<u8> {
    vec![(data >> 8) as u8, data as u8]
}

pub fn unpack_32(data: &[u8]) -> u32 {
    ((data[0] as u32) << 24)
        | ((data[1] as u32) << 16)
        | ((data[2] as u32) << 8)
        | data[3] as u32
}

// -- lap stats decoding (RHInterface.py update loop) --

/// Decoded lap statistics from one READ_LAP_STATS-style block read.
/// Field meanings follow the Python offsets for the node's API level.
#[derive(Debug, Clone, Default)]
pub struct LapStats {
    pub lap_id: i32,
    /// ms value since the lap was recorded (node clock), 0 if invalid
    pub ms_val: i64,
    pub rssi_val: i64,
    pub node_peak_rssi: i64,
    pub node_nadir_rssi: i64,
    pub pass_peak_rssi: i64,
    pub pass_nadir_rssi: i64,
    pub loop_time: i64,
    /// Some(crossing state) when reported, None for legacy layouts
    pub crossing_flag: Option<bool>,
    /// peak/nadir history values (0 = not reported this read)
    pub pn_peak_rssi: i64,
    pub pn_peak_first_ms: u16,
    pub pn_peak_last_ms: u16,
    pub pn_nadir_rssi: i64,
    pub pn_nadir_first_ms: u16,
    pub pn_nadir_last_ms: u16,
}

fn u16at(data: &[u8], i: usize) -> u16 {
    ((data[i] as u16) << 8) | data[i + 1] as u16
}

/// RSSI values are single bytes with 0 meaning "invalid/not reported".
fn rssi_at(data: &[u8], off: usize) -> i64 {
    data[off] as i64
}

/// Decodes a raw block according to the node's API level (the block
/// layouts and offsets mirror RHInterface.py).  `data` is the payload
/// only (checksum already validated and stripped).
pub fn decode_lap_stats(api_level: u16, data: &[u8]) -> Option<LapStats> {
    if data.is_empty() {
        return None;
    }
    let lap_id = data[0] as i32;

    let (offset_rssi, offset_node_peak, offset_pass_peak, offset_loop_time, offset_flags, offset_pass_nadir, offset_node_nadir, offset_peak, offset_peak_first, offset_peak_last_dur, offset_nadir, offset_nadir_first, offset_nadir_last_dur) =
        if api_level >= 18 {
            (
                3usize,
                4,
                5,
                6,
                8,
                9,
                10,
                11,
                12,
                14, // duration for api>=33, last-time otherwise
                11,
                12,
                14,
            )
        } else {
            (
                5usize,
                7,
                9,
                11,
                15,
                16,
                18,
                20,
                22,
                24, // peakLastTime for legacy layouts
                24,
                26,
                28,
            )
        };

    if data.len() <= offset_nadir_first + 1 {
        return None;
    }

    let mut stats = LapStats {
        lap_id,
        ..Default::default()
    };

    if api_level >= 18 {
        stats.ms_val = u16at(data, 1) as i64;
    } else if data.len() >= 5 {
        stats.ms_val = unpack_32(&data[1..5]) as i64;
    }

    stats.rssi_val = rssi_at(data, offset_rssi);
    if stats.rssi_val <= 0 {
        // invalid RSSI: Python rejects the whole reading
        return Some(stats);
    }

    stats.node_peak_rssi = rssi_at(data, offset_node_peak);
    stats.pass_peak_rssi = rssi_at(data, offset_pass_peak);
    stats.loop_time = u16at(data, offset_loop_time) as i64;
    stats.crossing_flag = Some(data[offset_flags] & LAPSTATS_FLAG_CROSSING != 0);
    stats.pass_nadir_rssi = rssi_at(data, offset_pass_nadir);
    if api_level >= 13 {
        stats.node_nadir_rssi = rssi_at(data, offset_node_nadir);
    }

    // peak/nadir history (api >= 18)
    if api_level >= 18 {
        if api_level >= 21 {
            if data[offset_flags] & LAPSTATS_FLAG_PEAK != 0 {
                stats.pn_peak_rssi = rssi_at(data, offset_peak);
                stats.pn_peak_first_ms = u16at(data, offset_peak_first);
                if api_level >= 33 {
                    stats.pn_peak_last_ms =
                        stats.pn_peak_first_ms.saturating_sub(u16at(data, offset_peak_last_dur));
                } else {
                    stats.pn_peak_last_ms = u16at(data, offset_peak_last_dur);
                }
            } else {
                stats.pn_nadir_rssi = rssi_at(data, offset_nadir);
                stats.pn_nadir_first_ms = u16at(data, offset_nadir_first);
                if api_level >= 33 {
                    stats.pn_nadir_last_ms = stats
                        .pn_nadir_first_ms
                        .saturating_sub(u16at(data, offset_nadir_last_dur));
                } else {
                    stats.pn_nadir_last_ms = u16at(data, offset_nadir_last_dur);
                }
            }
        } else {
            stats.pn_peak_rssi = rssi_at(data, offset_peak);
            stats.pn_peak_first_ms = u16at(data, offset_peak_first);
            stats.pn_peak_last_ms = u16at(data, offset_peak_last_dur);
            stats.pn_nadir_rssi = rssi_at(data, offset_nadir);
            stats.pn_nadir_first_ms = u16at(data, offset_nadir_first);
            stats.pn_nadir_last_ms = stats.pn_nadir_first_ms;
        }
    }

    Some(stats)
}

//
// Probing of a port added at runtime: the blocking calls are done on a worker
// thread and are limited in time, so that a device that is not a node (or is
// in a bad state) can't stall the server (serial_node.py PROBE_* / ProbeSerial).
//
/// serial_node.PROBE_TIME_LIMIT_SECS: limit for finding a node on a port
pub const PROBE_TIME_LIMIT_SECS: f64 = 30.0;
/// serial_node.PROBE_OPEN_LIMIT_SECS: limit for opening the port (slow if Bluetooth)
pub const PROBE_OPEN_LIMIT_SECS: f64 = 20.0;
/// serial_node.PROBE_IO_LIMIT_SECS: limit for closing the port, or for one transfer
pub const PROBE_IO_LIMIT_SECS: f64 = 5.0;
/// serial_node.PROBE_MIN_LIMIT_SECS: a call is given at least this time
pub const PROBE_MIN_LIMIT_SECS: f64 = 1.0;
/// serial_node.PROBE_THREAD_IO: reads and writes block the server only on Windows
pub const PROBE_THREAD_IO: bool = cfg!(windows);

/// The probe time limits (serial_node.PROBE_* module constants).  The Python
/// tests patch those constants; here the values can be overridden through the
/// RH_PROBE_* environment variables for the integration tests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeLimits {
    pub time_limit_secs: f64,
    pub open_limit_secs: f64,
    pub io_limit_secs: f64,
    pub min_limit_secs: f64,
}

fn probe_limit_env(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(default)
}

impl Default for ProbeLimits {
    fn default() -> Self {
        ProbeLimits {
            time_limit_secs: probe_limit_env("RH_PROBE_TIME_LIMIT_SECS", PROBE_TIME_LIMIT_SECS),
            open_limit_secs: probe_limit_env("RH_PROBE_OPEN_LIMIT_SECS", PROBE_OPEN_LIMIT_SECS),
            io_limit_secs: probe_limit_env("RH_PROBE_IO_LIMIT_SECS", PROBE_IO_LIMIT_SECS),
            min_limit_secs: probe_limit_env("RH_PROBE_MIN_LIMIT_SECS", PROBE_MIN_LIMIT_SECS),
        }
    }
}

// -- serial node --

/// One open serial link: a physical node board (serialport crate) or a
/// network node behind a "socket://host:port" bridge (serial_node.py
/// new_port_obj: serial.serial_for_url for URL ports).
pub enum SerialLink {
    Tty(Box<dyn serialport::SerialPort>),
    Tcp(url_port::TcpSerialPort),
}

impl SerialLink {
    /// reset_input_buffer / flushInput
    pub fn clear_input(&mut self) {
        match self {
            SerialLink::Tty(sp) => {
                let _ = sp.clear(serialport::ClearBuffer::Input);
            }
            SerialLink::Tcp(t) => t.clear_input(),
        }
    }

    /// pyserial in_waiting
    pub fn bytes_to_read(&self) -> u32 {
        match self {
            SerialLink::Tty(sp) => sp.bytes_to_read().unwrap_or(0),
            SerialLink::Tcp(t) => t.bytes_to_read(),
        }
    }

    /// url_port.open_port_alive: False if the connection was closed or failed
    /// (only network ports have a socket to check)
    pub fn alive(&self) -> bool {
        match self {
            SerialLink::Tty(_) => false,
            SerialLink::Tcp(t) => url_port::open_port_alive(t),
        }
    }
}

impl Read for SerialLink {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            SerialLink::Tty(sp) => sp.read(buf),
            SerialLink::Tcp(t) => t.read(buf),
        }
    }
}

impl Write for SerialLink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            SerialLink::Tty(sp) => sp.write(buf),
            SerialLink::Tcp(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            SerialLink::Tty(sp) => sp.flush(),
            SerialLink::Tcp(t) => t.flush(),
        }
    }
}

impl ProbePort for SerialLink {
    fn reset_input(&mut self) {
        self.clear_input();
    }

    fn write_bytes(&mut self, data: &[u8]) -> bool {
        self.write_all(data).is_ok()
    }

    fn read_bytes(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read(buf)
    }
}

/// Per-port state shared by the nodes of one serial port (serial_node.py's
/// rh_* attributes on the serial object: a multi-node processor shares one
/// connection).
struct PortState {
    reopen_pending: AtomicBool,
    reopen_count: AtomicU32,
    reopen_wait: Mutex<f64>,
    reopened_time: Mutex<f64>,
    next_reopen_time: Mutex<f64>,
    no_data_count: AtomicU32,
    last_data_time: Mutex<f64>,
    reopen_in_progress: AtomicBool,
}

impl PortState {
    fn new(url: bool) -> Self {
        PortState {
            reopen_pending: AtomicBool::new(false),
            reopen_count: AtomicU32::new(0),
            reopen_wait: Mutex::new(if url {
                url_port::RETRY_MIN_SECS
            } else {
                REOPEN_INTERVAL_SECS
            }),
            reopened_time: Mutex::new(-NET_STABLE_SECS),
            next_reopen_time: Mutex::new(0.0),
            no_data_count: AtomicU32::new(0),
            last_data_time: Mutex::new(0.0),
            reopen_in_progress: AtomicBool::new(false),
        }
    }
}

pub struct SerialNode {
    pub port: String,
    pub node_index: usize,
    /// slot index on a multi-node processor, or -1 for a single node
    pub multi_node_index: i32,
    /// shared tracker of the currently-selected slot on the processor
    curnode_holder: Option<Arc<Mutex<i32>>>,
    pub api_level: u16,
    /// READ_RHFEAT_FLAGS value (api >= 32); 0 when unsupported
    pub feat_flags: u16,
    pub firmware_version: String,
    pub firmware_proctype: String,
    /// firmware build date/time string (READ_FW_BUILDDATE/READ_FW_BUILDTIME)
    pub firmware_timestamp: String,
    pub frequency: u16,
    pub enter_at_level: i64,
    pub exit_at_level: i64,
    pub baud: u32,
    pub serial: Arc<Mutex<Option<SerialLink>>>,
    /// node loop time (us) from the last lap-stats read; the band scanner's
    /// dwell time is derived from it (RHInterface.scan_dwell_secs)
    pub loop_time: std::sync::atomic::AtomicU32,
    /// True while the band scanner has the node reserved (scan_hold)
    pub scan_hold: std::sync::atomic::AtomicBool,
    /// per-port reopen/lost state (serial_node.rh_reopen_* on the serial
    /// object): shared by every seat of a multi-node processor; the band
    /// scanner re-checks the module's scanner modes after a reopen
    port_state: Arc<PortState>,
    /// delay after a reopen before communicating with the node
    /// (serial_node.rh_reopen_delay_secs)
    reopen_delay_secs: f64,
    /// monotonic time before which the port is not used (after a node restart
    /// or reopen, serial_node.rh_ready_time)
    ready_time: Arc<Mutex<f64>>,
    /// serial_node.ProbeSerial state while a runtime-added port is probed
    /// (None for a normally opened port, and cleared by end_probe())
    probe: Option<Arc<ProbeShared>>,
}

impl Clone for SerialNode {
    fn clone(&self) -> Self {
        SerialNode {
            port: self.port.clone(),
            node_index: self.node_index,
            multi_node_index: self.multi_node_index,
            curnode_holder: self.curnode_holder.clone(),
            api_level: self.api_level,
            feat_flags: self.feat_flags,
            firmware_version: self.firmware_version.clone(),
            firmware_proctype: self.firmware_proctype.clone(),
            firmware_timestamp: self.firmware_timestamp.clone(),
            frequency: self.frequency,
            enter_at_level: self.enter_at_level,
            exit_at_level: self.exit_at_level,
            baud: self.baud,
            serial: self.serial.clone(),
            loop_time: std::sync::atomic::AtomicU32::new(
                self.loop_time.load(std::sync::atomic::Ordering::Relaxed),
            ),
            scan_hold: std::sync::atomic::AtomicBool::new(
                self.scan_hold.load(std::sync::atomic::Ordering::Relaxed),
            ),
            port_state: self.port_state.clone(),
            reopen_delay_secs: self.reopen_delay_secs,
            ready_time: self.ready_time.clone(),
            probe: self.probe.clone(),
        }
    }
}

impl SerialNode {
    /// New node on a freshly opened link (serial_node.discover).
    fn new(port: &str, node_index: usize, baud: u32, link: SerialLink) -> SerialNode {
        let url = url_port::is_url_port(port);
        SerialNode {
            port: port.to_string(),
            node_index,
            multi_node_index: -1,
            curnode_holder: None,
            api_level: 0,
            feat_flags: 0,
            firmware_version: String::new(),
            firmware_proctype: String::new(),
            firmware_timestamp: String::new(),
            frequency: 0,
            enter_at_level: 0,
            exit_at_level: 0,
            baud,
            serial: Arc::new(Mutex::new(Some(link))),
            loop_time: std::sync::atomic::AtomicU32::new(0),
            scan_hold: std::sync::atomic::AtomicBool::new(false),
            port_state: Arc::new(PortState::new(url)),
            reopen_delay_secs: if url {
                REOPEN_S32_DELAY_SECS
            } else {
                BOOTLOADER_CHILL_TIME
            },
            ready_time: Arc::new(Mutex::new(0.0)),
            probe: None,
        }
    }

    /// True for a network port ("socket://host:port")
    pub fn is_url(&self) -> bool {
        url_port::is_url_port(&self.port)
    }

    /// True while a lost network port is waiting to be reopened
    pub fn reopen_pending(&self) -> bool {
        self.port_state.reopen_pending.load(Ordering::Relaxed)
    }

    /// Marks the port as lost or reopened (RHInterface._port_lost); shared by
    /// all seats on the port.
    pub fn set_reopen_pending(&self, pending: bool) {
        self.port_state.reopen_pending.store(pending, Ordering::Relaxed);
    }

    /// serial_node.open_port_answers: probe the open port for a node
    pub fn open_port_answers(&self) -> bool {
        let mut guard = self.serial.lock().unwrap();
        match guard.as_mut() {
            Some(link) => url_port::open_port_answers(link),
            None => false,
        }
    }

    /// url_port.open_port_alive: False if the connection was closed or failed
    pub fn open_port_alive(&self) -> bool {
        let guard = self.serial.lock().unwrap();
        match guard.as_ref() {
            Some(link) => link.alive(),
            None => false,
        }
    }

    /// The port's current input buffer, discarded
    pub fn clear_input(&self) {
        if let Some(link) = self.serial.lock().unwrap().as_mut() {
            link.clear_input();
        }
    }

    /// For multi-node processors: select this node's slot on the shared
    /// serial link (serial_node.py check_set_multi_node_index).
    fn ensure_multi_index(&self) -> bool {
        let holder = match &self.curnode_holder {
            Some(h) => h,
            None => return true,
        };
        if self.multi_node_index < 0 {
            return true;
        }
        let mut current = holder.lock().unwrap();
        if *current == self.multi_node_index {
            return true;
        }
        // Write the slot index, then read it back to confirm. The node does not
        // acknowledge writes - RotorHazard's write_block never reads a reply, so
        // a node that answers one leaves bytes in the host's buffer and shifts
        // every later read. Confirmation is READ_CURNODE_INDEX, same as Python's
        // check_set_multi_node_index.
        for _ in 0..=MAX_RETRY_COUNT * 5 {
            {
                let mut guard = self.serial.lock().unwrap();
                let Some(ser) = guard.as_mut() else {
                    return false;
                };
                ser.clear_input();
                let payload = vec![WRITE_CURNODE_INDEX, self.multi_node_index as u8,
                    calculate_checksum(&[self.multi_node_index as u8])];
                if ser.write_all(&payload).is_err() {
                    continue;
                }
            }
            let reply = {
                let mut guard = self.serial.lock().unwrap();
                let Some(ser) = guard.as_mut() else {
                    return false;
                };
                if ser.write_all(&[READ_CURNODE_INDEX]).is_err() {
                    None
                } else {
                    let mut buf = vec![0u8; 2];
                    ser.read_exact(&mut buf).ok().map(|_| buf)
                }
            };
            if let Some(buf) = reply {
                if validate_checksum(&buf) && buf[0] == self.multi_node_index as u8 {
                    *current = self.multi_node_index;
                    return true;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        warn!(
            "Failed to select slot {} on multi-node processor at {}",
            self.multi_node_index, self.port
        );
        false
    }

    pub fn read_block(&self, command: u8, size: usize) -> Option<Vec<u8>> {
        if self.is_url() && !self.port_available() {
            return None;
        }
        if !self.ensure_multi_index() {
            return None;
        }
        for _ in 0..=MAX_RETRY_COUNT {
            let (read_ok, buf) = {
                let mut guard = self.serial.lock().unwrap();
                let Some(ser) = guard.as_mut() else {
                    return None;
                };
                ser.clear_input();
                if ser.write_all(&[command]).is_err() {
                    continue;
                }
                let mut buf = vec![0u8; size + 1];
                let ok = ser.read_exact(&mut buf).is_ok();
                (ok, buf)
            };
            if self.is_url() && self.url_port_silent(read_ok) {
                return None; // network port closed as lost; reopened once the node answers again
            }
            if read_ok && validate_checksum(&buf) {
                return Some(buf[..size].to_vec());
            }
        }
        None
    }

    pub fn write_block(&self, command: u8, data: &[u8]) -> bool {
        if self.is_url() && !self.port_available() {
            return false;
        }
        if !self.ensure_multi_index() {
            return false;
        }
        let mut guard = self.serial.lock().unwrap();
        let Some(ser) = guard.as_mut() else {
            return false;
        };
        let mut payload = vec![command];
        payload.extend_from_slice(data);
        payload.push(calculate_checksum(data));
        let mut ok = false;
        for _ in 0..=MAX_RETRY_COUNT {
            if ser.write_all(&payload).is_ok() {
                ok = true;
                break;
            }
        }
        drop(guard);
        if !ok && self.is_url() {
            self.handle_port_error("write error");
        }
        ok
    }

    pub fn read_frequency(&self) -> Option<u16> {
        self.read_block(READ_FREQUENCY, 2).map(|d| unpack_16(&d))
    }

    /// Write a frequency and make the node prove it (see
    /// `set_frequency_verified`).
    pub fn set_frequency(&self, frequency: u16) -> bool {
        set_frequency_verified(self, frequency)
    }

    pub fn read_enter_at_level(&self) -> Option<u16> {
        self.read_block(READ_ENTER_AT_LEVEL, 1).map(|d| d[0] as u16)
    }

    pub fn read_exit_at_level(&self) -> Option<u16> {
        self.read_block(READ_EXIT_AT_LEVEL, 1).map(|d| d[0] as u16)
    }

    pub fn write_enter_at_level(&self, level: u16) -> bool {
        self.write_block(WRITE_ENTER_AT_LEVEL, &[level as u8])
    }

    pub fn write_exit_at_level(&self, level: u16) -> bool {
        self.write_block(WRITE_EXIT_AT_LEVEL, &[level as u8])
    }

    /// Reads lap statistics using the block layout for this node's API
    /// level (RHInterface.py update loop).  Returns None when the read
    /// fails or the node does not support lap-stats block reads.
    pub fn read_lap_stats(&self) -> Option<LapStats> {
        if self.api_level < 5 {
            return None;
        }
        let data: Vec<u8> = if self.api_level >= 32 {
            // READ_LAP_PASS_STATS + READ_LAP_EXTREMUMS concatenated
            let mut d = self.read_block(READ_LAP_PASS_STATS, 8)?;
            match self.read_block(READ_LAP_EXTREMUMS, 8) {
                Some(ext) => {
                    d.extend(ext);
                    d
                }
                None => return None,
            }
        } else if self.api_level >= 21 {
            self.read_block(READ_LAP_STATS, 16)?
        } else if self.api_level >= 18 {
            self.read_block(READ_LAP_STATS, 19)?
        } else if self.api_level >= 17 {
            self.read_block(READ_LAP_STATS, 28)?
        } else if self.api_level >= 13 {
            self.read_block(READ_LAP_STATS, 20)?
        } else {
            self.read_block(READ_LAP_STATS, 18)?
        };
        decode_lap_stats(self.api_level, &data)
    }

    pub fn force_end_crossing(&self) -> bool {
        self.write_block(FORCE_END_CROSSING, &[0])
    }

    /// Number of times this node's serial port has been reopened.
    pub fn reopen_count(&self) -> u32 {
        self.port_state.reopen_count.load(Ordering::Relaxed)
    }

    /// serial_node._url_port_silent: counts consecutive reads with no reply on
    /// a network port.  A connection whose far end is gone without closing it
    /// (cable pulled, bridge powered off) gives no I/O error, only timeouts, so
    /// after NET_NO_DATA_LIMIT of them, with nothing received for
    /// NET_NO_DATA_SECS, the port is closed as lost (and reopened later);
    /// returns True then.
    fn url_port_silent(&self, got_data: bool) -> bool {
        let now = crate::state::monotonic();
        if got_data {
            self.port_state.no_data_count.store(0, Ordering::Relaxed);
            *self.port_state.last_data_time.lock().unwrap() = now;
            return false;
        }
        let count = self
            .port_state
            .no_data_count
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        // both a run of empty reads and a quiet time, so that a node that just
        // doesn't answer one command (its retries) is not taken for a lost
        // connection
        if count < NET_NO_DATA_LIMIT
            || now - *self.port_state.last_data_time.lock().unwrap() < NET_NO_DATA_SECS
        {
            return false;
        }
        self.port_state.no_data_count.store(0, Ordering::Relaxed);
        self.handle_port_error("no response from network node");
        true
    }

    /// serial_node.handle_port_error: closes the serial port after an I/O
    /// error (logged once) so that it gets reopened later.
    pub fn handle_port_error(&self, reason: &str) {
        if self.port_state.reopen_pending.load(Ordering::Relaxed) {
            return;
        }
        tracing::warn!(
            "Lost connection to serial port '{}' ({}); will try to reopen it",
            self.port,
            reason
        );
        self.close_serial();
        let now = crate::state::monotonic();
        let mut wait_secs = REOPEN_INTERVAL_SECS;
        if self.is_url() {
            let reopened = *self.port_state.reopened_time.lock().unwrap();
            if now - reopened < NET_STABLE_SECS {
                // keeps getting lost
                let mut wait = self.port_state.reopen_wait.lock().unwrap();
                wait_secs = url_port::next_retry_delay(*wait);
                *wait = wait_secs;
            } else {
                *self.port_state.reopen_wait.lock().unwrap() = wait_secs;
            }
        }
        *self.port_state.next_reopen_time.lock().unwrap() = now + wait_secs;
        self.port_state.reopen_pending.store(true, Ordering::Relaxed);
    }

    /// serial_node.port_available: True if the port is usable; a lost network
    /// port is reopened in the background once its retry time arrives.
    pub fn port_available(&self) -> bool {
        if self.scan_hold() || !self.port_ready() {
            return false;
        }
        if self.is_url() && self.port_state.reopen_pending.load(Ordering::Relaxed) {
            let now = crate::state::monotonic();
            if now < *self.port_state.next_reopen_time.lock().unwrap() {
                return false;
            }
            *self.port_state.next_reopen_time.lock().unwrap() = now + REOPEN_INTERVAL_SECS;
            self.start_url_port_reopen();
            return false;
        }
        true
    }

    fn start_url_port_reopen(&self) {
        if self.port_state.reopen_in_progress.swap(true, Ordering::SeqCst) {
            return;
        }
        let node = self.clone();
        std::thread::spawn(move || {
            node.url_port_reopen();
            node.port_state
                .reopen_in_progress
                .store(false, Ordering::SeqCst);
        });
    }

    /// serial_node._url_port_reopen: reopens a lost network port if a node
    /// answers on it (a bridge may accept connections with no node behind it).
    /// No other I/O is done on the port while its reopen is pending.
    fn url_port_reopen(&self) {
        let mut answered = false;
        match open_serial_port(&self.port, self.baud) {
            Ok(link) => {
                *self.serial.lock().unwrap() = Some(link);
                std::thread::sleep(std::time::Duration::from_secs_f64(self.reopen_delay_secs));
                let mut guard = self.serial.lock().unwrap();
                if let Some(link) = guard.as_mut() {
                    answered = url_port::open_port_answers(link);
                }
                if !answered {
                    *guard = None;
                }
            }
            Err(e) => debug!("Unable to reopen '{}': {}", self.port, e),
        }
        if !answered {
            let mut wait = self.port_state.reopen_wait.lock().unwrap();
            *wait = url_port::next_retry_delay(*wait);
            *self.port_state.next_reopen_time.lock().unwrap() =
                crate::state::monotonic() + *wait;
            return;
        }
        let now = crate::state::monotonic();
        self.port_state.no_data_count.store(0, Ordering::Relaxed);
        *self.port_state.last_data_time.lock().unwrap() = now;
        *self.port_state.reopened_time.lock().unwrap() = now;
        self.port_state.reopen_count.fetch_add(1, Ordering::Relaxed);
        if let Some(holder) = &self.curnode_holder {
            *holder.lock().unwrap() = -1; // current multi-node index on processor is unknown
        }
        self.port_state.reopen_pending.store(false, Ordering::Relaxed);
        info!("Reopened serial port '{}'", self.port);
    }

    /// True while the band scanner has the node reserved for its own use.
    pub fn scan_hold(&self) -> bool {
        self.scan_hold.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// serial_node.py hold_port: reserves the node for the band scanner (no
    /// polling is done on it while held; its wanted frequency stays in the
    /// profile).
    pub fn set_scan_hold(&self, hold: bool) {
        self.scan_hold
            .store(hold, std::sync::atomic::Ordering::Relaxed);
        if hold {
            if let Some(holder) = &self.curnode_holder {
                if let Ok(mut current) = holder.lock() {
                    // current multi-node index on the processor is unknown
                    *current = -1;
                }
            }
        }
    }

    /// True when the port is usable: not held by the band scanner and past any
    /// post-reopen/restart chill time (serial_node.port_available).
    pub fn port_ready(&self) -> bool {
        if self.scan_hold() {
            return false;
        }
        crate::state::monotonic() >= *self.ready_time.lock().unwrap()
    }

    /// serial_node.send_text_command: sends a text command line (as accepted
    /// between binary commands by node modules such as Widscan58) and returns
    /// the reply line (without its line ending), or None if no reply was
    /// received; if 'reply_match' is given, returns it once it is found
    /// anywhere in the received data (as among binary data streamed by the
    /// module), or None if not found.
    pub fn send_text_command(
        &self,
        line_str: &str,
        timeout_secs: Option<f64>,
        reply_match: Option<&str>,
    ) -> Option<String> {
        let mut guard = self.serial.lock().unwrap();
        if !self.port_ready() {
            return None;
        }
        let Some(sp) = guard.as_mut() else {
            return None;
        };
        sp.clear_input();
        if sp.write_all(format!("{}\n", line_str).as_bytes()).is_err() {
            return None;
        }
        let _ = sp.flush();
        let deadline =
            crate::state::monotonic() + timeout_secs.unwrap_or(TEXT_COMMAND_TIMEOUT_SECS);
        let mut reply_data: Vec<u8> = Vec::new();
        let mut buf = [0u8; 256];
        while crate::state::monotonic() < deadline
            && (reply_match.is_some() || reply_data.len() < TEXT_REPLY_MAX_BYTES)
        {
            let waiting = sp.bytes_to_read() as usize;
            let want = waiting.max(1).min(buf.len());
            if let Ok(n) = sp.read(&mut buf[..want]) {
                reply_data.extend_from_slice(&buf[..n]);
            }
            if let Some(rm) = reply_match {
                if !rm.is_empty()
                    && reply_data.windows(rm.len()).any(|w| w == rm.as_bytes())
                {
                    return Some(rm.to_string());
                }
                // keep only what may start a match
                let keep = rm.len();
                if reply_data.len() > keep {
                    let cut = reply_data.len() - keep;
                    reply_data.drain(..cut);
                }
                continue;
            }
            if let Some(pos) = reply_data.iter().position(|&b| b == b'\n') {
                return Some(
                    String::from_utf8_lossy(&reply_data[..pos])
                        .trim_end_matches('\r')
                        .to_string(),
                );
            }
        }
        tracing::debug!(
            "No reply to text command '{}' on port {}",
            line_str,
            self.port
        );
        None
    }

    /// Marks the node processor on the serial port as restarted (as by a
    /// reboot command): the port is not used for the given time, and then
    /// the node settings are restored (as after a reconnect).
    pub fn set_restarted_with(&self, ready_secs: f64) {
        *self.ready_time.lock().unwrap() = crate::state::monotonic() + ready_secs;
        self.port_state
            .reopen_count
            .fetch_add(1, Ordering::Relaxed);
        if let Some(holder) = &self.curnode_holder {
            *holder.lock().unwrap() = -1; // current multi-node index unknown
        }
    }

    /// serial_node.set_restarted (BOOTLOADER_CHILL_TIME delay)
    pub fn set_restarted(&self) {
        self.set_restarted_with(BOOTLOADER_CHILL_TIME);
    }

    /// serial_node.ProbeSerial.rh_stuck: True if a probe call did not return
    /// in time; the port is not used any more.
    pub fn probe_stuck(&self) -> bool {
        self.probe
            .as_ref()
            .map(|p| p.stuck.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// serial_node.ProbeSerial.end_probe: the port is a normal serial port
    /// from now on.
    pub fn end_probe(&self) {
        if let Some(p) = &self.probe {
            *p.deadline.lock().unwrap() = None;
        }
    }

    /// Raw write for the scanner-mode protocols (serial_node.py raw_write).
    pub fn raw_write(&self, data: &[u8]) -> bool {
        let mut guard = self.serial.lock().unwrap();
        match guard.as_mut() {
            Some(ser) => ser.write_all(data).is_ok(),
            None => false,
        }
    }

    /// Returns the bytes received so far, without waiting (serial_node.py raw_read).
    pub fn raw_read(&self) -> Vec<u8> {
        let mut guard = self.serial.lock().unwrap();
        let Some(ser) = guard.as_mut() else {
            return Vec::new();
        };
        let count = ser.bytes_to_read() as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; count];
        match ser.read(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                buf
            }
            Err(_) => Vec::new(),
        }
    }

    /// RHInterface.scan_tune: writes the frequency without reading it back.
    pub fn scan_tune(&self, frequency: u16) {
        self.write_block(WRITE_FREQUENCY, &frequency.to_be_bytes());
    }

    /// RHInterface.scan_read_frequency.
    pub fn scan_read_frequency(&self) -> Option<u16> {
        self.read_frequency()
    }

    /// RHInterface.scan_dwell_secs: time from tuning until the RSSI belongs to
    /// the new frequency.
    pub fn scan_dwell_secs(&self) -> f64 {
        let loop_secs = (self.loop_time.load(std::sync::atomic::Ordering::Relaxed) as f64
            / 1_000_000.0)
            .clamp(SCAN_MIN_LOOP_SECS, SCAN_MAX_LOOP_SECS);
        SCAN_TUNE_SECS + SCAN_FILTER_SAMPLES * loop_secs
    }

    /// RHInterface.scan_read_rssi: RSSI for the band scanner from the
    /// lap-stats block (also keeping the node's loop time).
    pub fn scan_read_rssi(&self) -> Option<i32> {
        if self.api_level < 18 {
            return None;
        }
        let data = if self.api_level >= 32 {
            self.read_block(READ_LAP_PASS_STATS, 8)?
        } else {
            self.read_block(READ_LAP_STATS, if self.api_level >= 21 { 16 } else { 19 })?
        };
        if data.len() < 8 {
            return None;
        }
        let loop_time = ((data[6] as u32) << 8) | data[7] as u32;
        self.loop_time
            .store(loop_time, std::sync::atomic::Ordering::Relaxed);
        let rssi_val = data[3] as i32;
        // Node.is_valid_rssi: API 18+ nodes have max_rssi_value 255
        if rssi_val > 0 && rssi_val < 255 {
            Some(rssi_val)
        } else {
            None
        }
    }

    /// Closes this node's serial handle (firmware-update flow: the flasher
    /// needs the port to itself).  Reads fail until the port is reopened.
    pub fn close_serial(&self) {
        *self.serial.lock().unwrap() = None;
    }

    /// Re-opens the serial port after a lost/failed connection (USB
    /// re-plug, node reset, ...).  Swaps the new port into the shared
    /// handle in place, so all slot clones pick it up.
    pub fn reopen(&self) -> bool {
        match open_serial_port(&self.port, self.baud) {
            Ok(link) => {
                let mut guard = self.serial.lock().unwrap();
                *guard = Some(link);
                self.port_state
                    .reopen_count
                    .fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(e) => {
                debug!("Reopen {} failed: {}", self.port, e);
                false
            }
        }
    }

    /// Used by the node-firmware-update flow (not yet ported; kept for
    /// the upcoming updatenodes implementation).
    #[allow(dead_code)]
    pub fn jump_to_bootloader(&self) -> bool {
        self.write_block(JUMP_TO_BOOTLOADER, &[])
    }
}

/// serial_node.ProbeSerial shared state: the probe deadline is cleared by
/// `end_probe()` and the stuck flag is set when a call does not return in time.
struct ProbeShared {
    /// serial_node.ProbeSerial.rh_probe_deadline: time when the probing is to end
    deadline: Mutex<Option<f64>>,
    /// serial_node.ProbeSerial.rh_stuck: True if a call did not return in time
    stuck: AtomicBool,
}

/// serial_node.ProbeSerial._run: the time limit for one call is
/// `max(PROBE_MIN_LIMIT_SECS, min(limit_secs, probe_deadline - now))`.
fn probe_call_limit(limit_secs: f64, deadline: f64, now: f64, min_secs: f64) -> f64 {
    min_secs.max(limit_secs.min(deadline - now))
}

/// serial_node.ProbeSerial._run: runs `func` on a worker thread while a probe
/// deadline is active, so that a blocking call (open/close, and reads/writes
/// on Windows) cannot stall the server.  On timeout the port is marked stuck
/// and the call fails with "Port <port> is not responding".
fn run_probe_call<T, F>(
    port: &str,
    deadline: Option<f64>,
    limit_secs: f64,
    min_secs: f64,
    stuck: &AtomicBool,
    now: f64,
    func: F,
) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
{
    let Some(deadline) = deadline else {
        return func();
    };
    if stuck.load(Ordering::Relaxed) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("Port {} is not responding", port),
        ));
    }
    let limit_secs = probe_call_limit(limit_secs, deadline, now, min_secs);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(func());
    });
    match rx.recv_timeout(Duration::from_secs_f64(limit_secs.max(0.0))) {
        Ok(result) => result,
        Err(_) => {
            stuck.store(true, Ordering::Relaxed);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("Port {} is not responding", port),
            ))
        }
    }
}

/// serial_node.ProbeSerial: a serial port that is being checked for a node.
/// The blocking calls are done on a worker thread and limited in time while a
/// probe deadline is set; after `end_probe()` the port is a normal serial port.
pub struct ProbeSerial {
    inner: Arc<Mutex<Option<Box<dyn serialport::SerialPort>>>>,
    port: String,
    shared: Arc<ProbeShared>,
    limits: ProbeLimits,
}

impl ProbeSerial {
    fn new(
        sp: Box<dyn serialport::SerialPort>,
        port: &str,
        shared: Arc<ProbeShared>,
        limits: ProbeLimits,
    ) -> Self {
        ProbeSerial {
            inner: Arc::new(Mutex::new(Some(sp))),
            port: port.to_string(),
            shared,
            limits,
        }
    }

    fn with_inner<T>(
        &self,
        func: impl FnOnce(&mut dyn serialport::SerialPort) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let mut guard = self.inner.lock().unwrap();
        match guard.as_mut() {
            Some(sp) => func(sp.as_mut()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Serial port is closed",
            )),
        }
    }

    fn sp_result<T>(
        &self,
        func: impl FnOnce(&mut dyn serialport::SerialPort) -> serialport::Result<T>,
    ) -> serialport::Result<T> {
        self.with_inner(|sp| func(sp).map_err(std::io::Error::from))
            .map_err(serialport::Error::from)
    }

    /// serial_node.ProbeSerial._run: `func` runs directly when no probe is
    /// active (or on a worker thread with the per-call time limit).
    fn run_limited<T, F>(&self, limit_secs: f64, func: F) -> std::io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn serialport::SerialPort) -> std::io::Result<T> + Send + 'static,
    {
        let deadline = *self.shared.deadline.lock().unwrap();
        let inner = self.inner.clone();
        let shared = self.shared.clone();
        let call = move || {
            let result = {
                let mut guard = inner.lock().unwrap();
                match guard.as_mut() {
                    Some(sp) => func(sp.as_mut()),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotConnected,
                        "Serial port is closed",
                    )),
                }
            };
            // ProbeSerial._run `finally`: returned too late, close the port
            if shared.stuck.load(Ordering::Relaxed) {
                if let Ok(mut guard) = inner.lock() {
                    *guard = None;
                }
            }
            result
        };
        run_probe_call(
            &self.port,
            deadline,
            limit_secs,
            self.limits.min_limit_secs,
            &self.shared.stuck,
            crate::state::monotonic(),
            call,
        )
    }
}

impl std::io::Read for ProbeSerial {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !PROBE_THREAD_IO {
            return self.with_inner(|sp| sp.read(buf));
        }
        let len = buf.len();
        let data = self.run_limited(self.limits.io_limit_secs, move |sp| {
            let mut tmp = vec![0u8; len];
            let n = sp.read(&mut tmp)?;
            tmp.truncate(n);
            Ok(tmp)
        })?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
}

impl std::io::Write for ProbeSerial {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !PROBE_THREAD_IO {
            return self.with_inner(|sp| sp.write(buf));
        }
        let data = buf.to_vec();
        self.run_limited(self.limits.io_limit_secs, move |sp| sp.write(&data))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.with_inner(|sp| sp.flush())
    }
}

impl serialport::SerialPort for ProbeSerial {
    fn name(&self) -> Option<String> {
        Some(self.port.clone())
    }

    fn baud_rate(&self) -> serialport::Result<u32> {
        self.sp_result(|sp| sp.baud_rate())
    }

    fn data_bits(&self) -> serialport::Result<serialport::DataBits> {
        self.sp_result(|sp| sp.data_bits())
    }

    fn flow_control(&self) -> serialport::Result<serialport::FlowControl> {
        self.sp_result(|sp| sp.flow_control())
    }

    fn parity(&self) -> serialport::Result<serialport::Parity> {
        self.sp_result(|sp| sp.parity())
    }

    fn stop_bits(&self) -> serialport::Result<serialport::StopBits> {
        self.sp_result(|sp| sp.stop_bits())
    }

    fn timeout(&self) -> Duration {
        let guard = self.inner.lock().unwrap();
        match guard.as_ref() {
            Some(sp) => sp.timeout(),
            None => Duration::from_millis(250),
        }
    }

    fn set_baud_rate(&mut self, baud_rate: u32) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_baud_rate(baud_rate))
    }

    fn set_data_bits(&mut self, data_bits: serialport::DataBits) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_data_bits(data_bits))
    }

    fn set_flow_control(
        &mut self,
        flow_control: serialport::FlowControl,
    ) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_flow_control(flow_control))
    }

    fn set_parity(&mut self, parity: serialport::Parity) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_parity(parity))
    }

    fn set_stop_bits(&mut self, stop_bits: serialport::StopBits) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_stop_bits(stop_bits))
    }

    fn set_timeout(&mut self, timeout: Duration) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_timeout(timeout))
    }

    fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
        self.sp_result(|sp| sp.write_request_to_send(level))
    }

    fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
        self.sp_result(|sp| sp.write_data_terminal_ready(level))
    }

    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        self.sp_result(|sp| sp.read_clear_to_send())
    }

    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        self.sp_result(|sp| sp.read_data_set_ready())
    }

    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        self.sp_result(|sp| sp.read_ring_indicator())
    }

    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        self.sp_result(|sp| sp.read_carrier_detect())
    }

    fn bytes_to_read(&self) -> serialport::Result<u32> {
        self.sp_result(|sp| sp.bytes_to_read())
    }

    fn bytes_to_write(&self) -> serialport::Result<u32> {
        self.sp_result(|sp| sp.bytes_to_write())
    }

    fn clear(&self, buffer_to_clear: serialport::ClearBuffer) -> serialport::Result<()> {
        if !PROBE_THREAD_IO {
            return self.sp_result(|sp| sp.clear(buffer_to_clear));
        }
        self.run_limited(self.limits.io_limit_secs, move |sp| {
            sp.clear(buffer_to_clear).map_err(std::io::Error::from)
        })
        .map_err(serialport::Error::from)
    }

    fn try_clone(&self) -> serialport::Result<Box<dyn serialport::SerialPort>> {
        let mut guard = self.inner.lock().unwrap();
        match guard.as_mut() {
            Some(sp) => sp.try_clone(),
            None => Err(serialport::Error::new(
                serialport::ErrorKind::InvalidInput,
                "Serial port is closed",
            )),
        }
    }

    fn set_break(&self) -> serialport::Result<()> {
        self.sp_result(|sp| sp.set_break())
    }

    fn clear_break(&self) -> serialport::Result<()> {
        self.sp_result(|sp| sp.clear_break())
    }
}

impl Drop for ProbeSerial {
    fn drop(&mut self) {
        if self.shared.stuck.load(Ordering::Relaxed) {
            return; // (the worker thread closes it)
        }
        let deadline = *self.shared.deadline.lock().unwrap();
        if deadline.is_none() {
            *self.inner.lock().unwrap() = None;
            return;
        }
        // serial_node.ProbeSerial._discard_and_close: unsent data can delay
        // the close
        let _ = self.run_limited(self.limits.io_limit_secs, |sp| {
            let _ = sp.clear(serialport::ClearBuffer::Output);
            Ok(())
        });
        if !self.shared.stuck.load(Ordering::Relaxed) {
            *self.inner.lock().unwrap() = None;
        }
    }
}

fn open_port(port_path: &str, baud: u32) -> std::io::Result<Box<dyn serialport::SerialPort>> {
    serialport::new(port_path, baud)
        .timeout(Duration::from_millis(250))
        .open()
        .map_err(std::io::Error::from)
}

/// Opens a port for probing: with a probe deadline the open is done on a
/// worker thread limited by PROBE_OPEN_LIMIT_SECS (serial_node.new_port_obj
/// with ProbeSerial / open_serial_port).
fn open_port_for_probe(
    port_path: &str,
    baud: u32,
    probe_deadline: Option<f64>,
    limits: &ProbeLimits,
) -> std::io::Result<(Box<dyn serialport::SerialPort>, Option<Arc<ProbeShared>>)> {
    let Some(deadline) = probe_deadline else {
        return Ok((open_port(port_path, baud)?, None));
    };
    let shared = Arc::new(ProbeShared {
        deadline: Mutex::new(Some(deadline)),
        stuck: AtomicBool::new(false),
    });
    let worker_shared = shared.clone();
    let path = port_path.to_string();
    let sp = run_probe_call(
        port_path,
        Some(deadline),
        limits.open_limit_secs,
        limits.min_limit_secs,
        &shared.stuck,
        crate::state::monotonic(),
        move || {
            let sp = open_port(&path, baud)?;
            if worker_shared.stuck.load(Ordering::Relaxed) {
                // returned too late: close the port
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("Port {} is not responding", path),
                ));
            }
            Ok(sp)
        },
    )?;
    Ok((sp, Some(shared)))
}

/// Opens a serial port or a network port ("socket://host:port"): a URL port
/// is connected to with a time limit and its socket tuned (serial_node.py
/// open_serial_port / new_port_obj).
fn open_serial_port(port_path: &str, baud: u32) -> Result<SerialLink, String> {
    if url_port::is_url_port(port_path) {
        url_port::TcpSerialPort::open(port_path, baud)
            .map(SerialLink::Tcp)
            .map_err(|e| e.to_string())
    } else {
        serialport::new(port_path, baud)
            .timeout(std::time::Duration::from_millis(250))
            .open()
            .map(SerialLink::Tty)
            .map_err(|e| {
                debug!("Cannot open {}: {}", port_path, e);
                e.to_string()
            })
    }
}

/// Reads and validates the revision code.  Returns the API level when
/// the verification byte matches (serial_node.py discovery).
fn probe_api_level(node: &SerialNode) -> Option<u16> {
    let data = node.read_block(READ_REVISION_CODE, 2)?;
    let rev_val = unpack_16(&data);
    if (rev_val >> 8) == REVISION_VERIFY_BYTE {
        Some(rev_val & 0xFF)
    } else {
        debug!(
            "Revision-code verification failed at {}: rev_val={:#06x}",
            node.port, rev_val
        );
        None
    }
}

// -- baud-rate cache (Rust-specific convenience; lives in the data dir
// alongside, not inside, the Python-compatible config.json) --

pub fn baud_cache_file_name() -> &'static str {
    "serial_bauds.json"
}

pub fn load_baud_cache(path: &std::path::Path) -> std::collections::HashMap<String, u32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_baud_cache(path: &std::path::Path, map: &std::collections::HashMap<String, u32>) {
    if let Ok(text) = serde_json::to_string_pretty(map) {
        let _ = std::fs::write(path, text);
    }
}

/// Normalizes a configured port name to the cache key ("/dev/ttyAMA0"
/// and "ttyAMA0" map to the same entry).
fn port_cache_key(port: &str) -> String {
    port.trim_start_matches("/dev/").to_string()
}

/// Discovers RH serial nodes on the given port paths, mirroring
/// serial_node.py discover(): tries each baud rate, validates the
/// revision-code verification byte, and expands multi-node processors
/// into per-slot nodes.
///
/// When `cache_path` is given, the last successful baud per port is
/// persisted there and tried first on the next discovery, falling back
/// to the standard SERIAL_BAUD_RATES order on failure.
/// Reads the node's identity and current settings once its revision code was
/// validated (serial_node.py discover read-revision branch).
fn read_node_details(mut base: SerialNode, api_level: u16) -> SerialNode {
    base.api_level = api_level;
    if api_level >= 32 {
        if let Some(d) = base.read_block(READ_RHFEAT_FLAGS, 2) {
            base.feat_flags = unpack_16(&d);
        }
    }
    if api_level >= 34 {
        if let Some(d) = base.read_block(READ_FW_VERSION, 16) {
            base.firmware_version = String::from_utf8_lossy(&d).trim_end_matches('\0').to_string();
        }
        if api_level >= 35 {
            if let Some(d) = base.read_block(READ_FW_PROCTYPE, 16) {
                base.firmware_proctype =
                    String::from_utf8_lossy(&d).trim_end_matches('\0').to_string();
            }
        }
        // read_firmware_timestamp: READ_FW_BUILDDATE + READ_FW_BUILDTIME
        if let Some(d) = base.read_block(READ_FW_BUILDDATE, 16) {
            let date = String::from_utf8_lossy(&d).trim_end_matches('\0').to_string();
            base.firmware_timestamp = match base.read_block(READ_FW_BUILDTIME, 16) {
                Some(t) => format!(
                    "{} {}",
                    date,
                    String::from_utf8_lossy(&t).trim_end_matches('\0')
                ),
                None => date,
            };
        }
    }
    if let Some(f) = base.read_frequency() {
        base.frequency = f;
    }
    if let Some(v) = base.read_enter_at_level() {
        base.enter_at_level = v as i64;
    }
    if let Some(v) = base.read_exit_at_level() {
        base.exit_at_level = v as i64;
    }
    base
}

/// Adds the node(s) found on a port to the list: one for a single-node
/// processor or `multi_count` slots for a multi-node one (serial_node.py
/// discover).
fn push_discovered_nodes(
    nodes: &mut Vec<SerialNode>,
    base: &SerialNode,
    api_level: u16,
    multi_count: i32,
    port_path: &str,
    baud: u32,
) {
    if multi_count <= 1 {
        info!(
            "Serial node {} found at {} (baud {}, API {}, fw {} {})",
            nodes.len() + 1,
            port_path,
            baud,
            api_level,
            base.firmware_proctype,
            base.firmware_version
        );
        nodes.push(base.clone());
        return;
    }
    info!(
        "Serial multi-node found at {} (baud {}, API {}, fw {} {}), count={}",
        port_path, baud, api_level, base.firmware_proctype, base.firmware_version, multi_count
    );
    let holder = Arc::new(Mutex::new(-1i32));
    for slot in 0..multi_count {
        let mut slot_node = base.clone();
        slot_node.node_index = nodes.len() + slot as usize;
        slot_node.multi_node_index = slot;
        slot_node.curnode_holder = Some(holder.clone());
        if let Some(d) = slot_node.read_block(READ_NODE_SLOTIDX, 1) {
            debug!("Slot {} reports slot index {}", slot, d[0]);
        }
        nodes.push(slot_node);
    }
}

/// Discovers RH serial nodes on the given port paths, mirroring
/// serial_node.py discover(): tries each baud rate, validates the
/// revision-code verification byte, and expands multi-node processors
/// into per-slot nodes.  A network node ("socket://host:port") is opened
/// and probed once at 115200 baud (serial_node.py URL port handling).
///
/// When `cache_path` is given, the last successful baud per port is
/// persisted there and tried first on the next discovery, falling back
/// to the standard SERIAL_BAUD_RATES order on failure.
/// Options mirroring serial_node.discover()'s arguments.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoverOptions {
    /// serial_node.discover(..., ports=...): ports given at runtime; their
    /// failures are reported to the user (WARNING) and probing is limited by
    /// PROBE_TIME_LIMIT_SECS with a ProbeSerial wrapper.
    pub runtime_ports: bool,
    /// serial_node.discover(..., isS32BPillFlag=...): the board is an S32_BPill
    pub is_s32_bpill: bool,
}

/// serial_node.discover(): a missing port is logged as a warning, unless it
/// is the port of the S32_BPill; other failures use fail_log_level (WARNING
/// for ports added at runtime, ERROR for configured ports).
fn discover_failure_is_warning(port: &str, options: DiscoverOptions) -> bool {
    let missing_flag = !((options.is_s32_bpill
        && crate::serial_ports::is_onboard_uart_port(port))
        || crate::serial_ports::port_present(port, 0.0));
    missing_flag || options.runtime_ports
}

fn log_discover_failure(port: &str, err: &str, options: DiscoverOptions) {
    if discover_failure_is_warning(port, options) {
        warn!(
            "Error initializing configured serial node '{}':  {}",
            port, err
        );
    } else {
        error!(
            "Error initializing configured serial node '{}':  {}",
            port, err
        );
    }
}

/// serial_node.discover(): fail_log_level — WARNING for ports added at
/// runtime (their failure is reported to the user), ERROR for configured ports.
fn log_discover_fail_level(options: DiscoverOptions, message: &str) {
    if options.runtime_ports {
        warn!("{}", message);
    } else {
        error!("{}", message);
    }
}

/// serial_node.discover(..., ports=[...]): ports added at runtime.
pub fn discover_runtime_nodes(
    port_paths: &[String],
    cache_path: Option<&std::path::Path>,
) -> Vec<SerialNode> {
    discover_nodes_with(
        port_paths,
        cache_path,
        DiscoverOptions {
            runtime_ports: true,
            is_s32_bpill: false,
        },
    )
}

/// Discovers RH serial nodes on the given port paths (serial_node.py
/// discover); a network node ("socket://host:port") is opened and probed
/// once at 115200 baud by discover_nodes_limits. (unit tests and plugged-in
/// url/port experiments; the server itself uses the With/Runtime forms)
#[allow(dead_code)]
pub fn discover_nodes(
    port_paths: &[String],
    cache_path: Option<&std::path::Path>,
) -> Vec<SerialNode> {
    discover_nodes_with(port_paths, cache_path, DiscoverOptions::default())
}

/// Discovers RH serial nodes on the given port paths, mirroring
/// serial_node.py discover(): tries each baud rate, validates the
/// revision-code verification byte, and expands multi-node processors
/// into per-slot nodes.
///
/// When `cache_path` is given, the last successful baud per port is
/// persisted there and tried first on the next discovery, falling back
/// to the standard SERIAL_BAUD_RATES order on failure.
pub fn discover_nodes_with(
    port_paths: &[String],
    cache_path: Option<&std::path::Path>,
    options: DiscoverOptions,
) -> Vec<SerialNode> {
    discover_nodes_limits(port_paths, cache_path, options, ProbeLimits::default())
}

/// discover_nodes_with with explicit probe limits (serial_node.PROBE_*).
pub fn discover_nodes_limits(
    port_paths: &[String],
    cache_path: Option<&std::path::Path>,
    options: DiscoverOptions,
    limits: ProbeLimits,
) -> Vec<SerialNode> {
    let mut baud_cache: std::collections::HashMap<String, u32> = cache_path
        .map(load_baud_cache)
        .unwrap_or_default();
    let mut cache_dirty = false;
    let mut nodes = Vec::new();
    'ports: for port_path in port_paths {
        if url_port::is_url_port(port_path) {
            // network node ("socket://host:port"): nothing resets it on
            // connect, and the baud rate means nothing (serial_node.py
            // discover: URL port)
            if url_port::url_port_address(port_path).is_none() {
                warn!(
                    "Unsupported port URL '{}' (use 'socket://host:port')",
                    port_path
                );
                continue;
            }
            let baud = SERIAL_BAUD_RATES[0]; // serial_node.py SERIAL_BAUD_RATES[-1:] (115200)
            let mut attempt_delay_secs = 0.25f64;
            let mut found = false;
            for _ in 0..2 {
                attempt_delay_secs *= 2.0;
                let link = match open_serial_port(port_path, baud) {
                    Ok(link) => link,
                    Err(e) => {
                        warn!(
                            "Error initializing configured serial node '{}':  {}",
                            port_path, e
                        );
                        continue 'ports;
                    }
                };
                let node = SerialNode::new(port_path, nodes.len(), baud, link);
                std::thread::sleep(std::time::Duration::from_secs_f64(attempt_delay_secs));
                node.clear_input(); // clear any messages that came in during delay
                // for a network port check first (without the node I/O lock)
                // that a node answers
                if !node.open_port_answers() {
                    node.close_serial();
                    continue;
                }
                let api_level = match probe_api_level(&node) {
                    Some(v) => v,
                    None => {
                        node.close_serial();
                        continue;
                    }
                };
                // multi-node processors (api >= 32)
                let mut multi_count: i32 = 1;
                if api_level >= 32 {
                    if let Some(d) = node.read_block(READ_MULTINODE_COUNT, 1) {
                        let c = d[0] as i32;
                        if (0..=32).contains(&c) {
                            multi_count = c;
                        }
                    }
                }
                let base = read_node_details(node, api_level);
                if multi_count == 0 {
                    info!(
                        "Serial node (with zero modules) found at {} (baud {}, API {}, fw {})",
                        port_path, baud, api_level, base.firmware_version
                    );
                } else {
                    push_discovered_nodes(
                        &mut nodes, &base, api_level, multi_count, port_path, baud,
                    );
                }
                found = true;
                break;
            }
            if !found {
                warn!(
                    "Unable to fetch revision code for serial node at \"{}\"",
                    port_path
                );
            }
            continue;
        }
        // preferred baud first (last successful), then the standard order
        let mut baud_order: Vec<u32> = Vec::with_capacity(SERIAL_BAUD_RATES.len() + 1);
        let preferred = baud_cache.get(&port_cache_key(port_path)).copied();
        if let Some(b) = preferred {
            baud_order.push(b);
        }
        for b in SERIAL_BAUD_RATES {
            if Some(b) != preferred {
                baud_order.push(b);
            }
        }
        // serial_node.discover: probe_deadline is set for a port added at runtime
        let probe_deadline = if options.runtime_ports {
            Some(crate::state::monotonic() + limits.time_limit_secs)
        } else {
            None
        };
        let mut found = false;
        let mut failure: Option<String> = None;
        'bauds: for baud in baud_order {
            for attempt in 0..4u32 {
                if let Some(deadline) = probe_deadline {
                    if crate::state::monotonic() >= deadline {
                        failure = Some(format!(
                            "no node found within {:.0} seconds",
                            limits.time_limit_secs
                        ));
                        break 'bauds;
                    }
                }
                let (sp, probe) =
                    match open_port_for_probe(port_path, baud, probe_deadline, &limits) {
                        Ok(v) => v,
                        Err(e) => {
                            failure = Some(e.to_string());
                            break 'bauds; // port not openable; no baud will help
                        }
                    };
                // delay after open (bootloader chill / node boot)
                std::thread::sleep(Duration::from_millis(100 + attempt as u64 * 100));
                let sp: Box<dyn serialport::SerialPort> = match &probe {
                    Some(shared) => Box::new(ProbeSerial::new(
                        sp,
                        port_path,
                        shared.clone(),
                        limits,
                    )),
                    None => sp,
                };
                let mut node =
                    SerialNode::new(port_path, nodes.len(), baud, SerialLink::Tty(sp));
                node.probe = probe.clone();
                node.clear_input();
                let api_level = probe_api_level(&node);
                if node.probe_stuck() {
                    // serial_node.discover: if getattr(node_serial_obj, 'rh_stuck', False)
                    failure = Some("port is not responding".to_string());
                    break 'bauds;
                }
                let Some(api_level) = api_level else {
                    continue; // retry with a longer delay
                };

                // multi-node processors (api >= 32)
                let mut multi_count: i32 = 1;
                if api_level >= 32 {
                    if let Some(d) = node.read_block(READ_MULTINODE_COUNT, 1) {
                        let c = d[0] as i32;
                        if (0..=32).contains(&c) {
                            multi_count = c;
                        } else {
                            log_discover_fail_level(
                                options,
                                &format!(
                                    "Bad READ_MULTINODE_COUNT value fetched from serial node:  {}",
                                    c
                                ),
                            );
                        }
                    }
                }
                if node.probe_stuck() {
                    failure = Some("port is not responding".to_string());
                    break 'bauds;
                }

                // serial_node.discover: end_probe() — the port is a normal
                // serial port again once a node has been found
                node.end_probe();
                let base = read_node_details(node.clone(), api_level);
                if multi_count == 0 {
                    info!(
                        "Serial node (with zero modules) found at {} (baud {}, API {}, fw {})",
                        port_path, baud, api_level, base.firmware_version
                    );
                } else {
                    push_discovered_nodes(&mut nodes, &base, api_level, multi_count, port_path, baud);
                }
                found = true;
                drop(base);
                baud_cache.insert(port_cache_key(port_path), baud);
                cache_dirty = true;
                break 'bauds;
            }
        }
        if !found {
            if let Some(err) = failure {
                // serial_node.discover: except SERIAL_PORT_ERRORS + (ValueError,)
                log_discover_failure(port_path, &err, options);
            } else {
                warn!("Unable to fetch revision code for serial node at \"{}\"", port_path);
            }
        }
    }
    if cache_dirty {
        if let Some(p) = cache_path {
            save_baud_cache(p, &baud_cache);
        }
    }
    nodes
}

/// The part of a node's link that frequency handling needs, so the retry and
/// register-test rules can be exercised without a serial port.
pub trait NodeLink {
    fn read_block(&self, command: u8, size: usize) -> Option<Vec<u8>>;
    fn write_block(&self, command: u8, data: &[u8]) -> bool;
    fn api_level(&self) -> u16;
}

impl NodeLink for SerialNode {
    fn read_block(&self, command: u8, size: usize) -> Option<Vec<u8>> {
        SerialNode::read_block(self, command, size)
    }

    fn write_block(&self, command: u8, data: &[u8]) -> bool {
        SerialNode::write_block(self, command, data)
    }

    fn api_level(&self) -> u16 {
        self.api_level
    }
}


/// Write a 16-bit value and read it back until the node agrees, at most
/// `MAX_RETRY_COUNT` times (RHInterface.set_and_validate_value_16). Returns
/// what the node reports, or the value we wrote when it never answered.
pub fn set_and_validate_value_16(
    link: &dyn NodeLink,
    command: u8,
    read_command: u8,
    value: u16,
) -> u16 {
    let mut out_value = None;
    for _ in 0..=MAX_RETRY_COUNT {
        link.write_block(command, &pack_16(value));
        out_value = link
            .read_block(read_command, 2)
            .map(|d| unpack_16(&d));
        if out_value == Some(value) {
            return value;
        }
    }
    out_value.unwrap_or(value)
}

/// RHInterface.set_frequency: write the frequency, confirm the node stored it,
/// and on API 36+ prove the receiver's register actually took it - the test
/// that reports an RX5808 with broken SPI or an unsupported frequency.
///
/// `false` means the node never confirmed; the caller decides how loudly to
/// say so. A frequency of 0 disables the seat: the receiver is powered down
/// with 1111 (5800 on nodes older than API 24) but the seat keeps 0.
pub fn set_frequency_verified(link: &dyn NodeLink, frequency: u16) -> bool {
    let mut success = false;
    let mut attempts = 0;
    while !success && attempts <= MAX_FREQUENCY_RETRY_COUNT {
        if frequency != 0 {
            set_and_validate_value_16(link, WRITE_FREQUENCY, READ_FREQUENCY, frequency);
        } else {
            let off = if link.api_level() >= 24 { 1111 } else { 5800 };
            set_and_validate_value_16(link, WRITE_FREQUENCY, READ_FREQUENCY, off);
        }

        // The register test only exists on API 36+ nodes, and there is nothing
        // to verify when the seat is being disabled.
        if frequency != 0 && link.api_level() >= 36 {
            std::thread::sleep(RX_REGISTER_SETTLE);
            let stored = link
                .read_block(TEST_RX_REGISTER, 1)
                .map(|d| d[0])
                .unwrap_or(0);
            if stored != 0 {
                success = true;
            } else {
                attempts += 1;
                tracing::debug!(
                    "Frequency not validated (try={}): frequency={}, node={}",
                    attempts,
                    frequency,
                    link.api_level()
                );
            }
        } else {
            success = true;
        }
    }
    success
}

#[cfg(test)]
impl SerialNode {
    /// A node without a serial port, for the hardware unit tests.
    pub fn test_node(port: &str, api_level: u16) -> SerialNode {
        SerialNode {
            port: port.to_string(),
            node_index: 0,
            multi_node_index: -1,
            curnode_holder: None,
            api_level,
            feat_flags: 0,
            firmware_version: String::new(),
            firmware_proctype: String::new(),
            firmware_timestamp: String::new(),
            frequency: 0,
            enter_at_level: 0,
            exit_at_level: 0,
            baud: 115200,
            serial: Arc::new(Mutex::new(None)),
            loop_time: std::sync::atomic::AtomicU32::new(0),
            scan_hold: std::sync::atomic::AtomicBool::new(false),
            port_state: Arc::new(PortState::new(false)),
            reopen_delay_secs: BOOTLOADER_CHILL_TIME,
            ready_time: Arc::new(Mutex::new(0.0)),
            probe: None,
        }
    }

    /// Simulates a successful port reopen (test helper).
    pub fn set_test_reopen_count(&self, count: u32) {
        self.port_state.reopen_count.store(count, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(payload: &[u8]) -> Vec<u8> {
        // payload + valid checksum, as the node would send it
        let mut v = payload.to_vec();
        v.push(calculate_checksum(payload));
        v
    }

    #[test]
    fn checksum_roundtrip() {
        let data = [0x25u8, 0x24];
        assert_eq!(calculate_checksum(&data), 0x49);
        let mut blk = block(&data);
        assert!(validate_checksum(&blk));
        blk[1] ^= 0xFF; // corrupt payload
        assert!(!validate_checksum(&blk));
    }

    #[test]
    fn checksum_overflow_wraps_like_python() {
        // sum of many 0xFF bytes must wrap mod 256 (matches Python sum() & 0xFF)
        let data = [0xFFu8; 300];
        assert_eq!(calculate_checksum(&data), (300u64 * 255 & 0xFF) as u8);
    }

    #[test]
    fn revision_code_verification() {
        // api_level 36 with 0x25 verification byte (real NuclearHazard reply)
        let node_data = [0x25u8, 0x24];
        let rev_val = unpack_16(&node_data);
        assert_eq!(rev_val >> 8, 0x25);
        assert_eq!(rev_val & 0xFF, 36);
        // bad verification byte must be rejected
        assert_ne!((0x24u16 << 8 | 0x24) >> 8, 0x25);
    }

    #[test]
    fn decode_lap_stats_api36_with_peak() {
        // 17-byte payload (api>=32: PASS_STATS + EXTREMUMS concatenated;
        // offsets follow the api>=21 table with 2-byte ms_val):
        // lap_id=1, ms=0x0102, rssi=200, nodePeak=220, passPeak=210,
        // loopTime=0x0010, flags=PEAK|CROSSING, passNadir=90,
        // nodeNadir=50, peakRssi=230, peakFirst=0x00FA,
        // nadirRssi=40, nadirFirst=0x0064
        let d: Vec<u8> = vec![1, 0x01, 0x02, 200, 220, 210, 0x00, 0x10,
            LAPSTATS_FLAG_CROSSING | LAPSTATS_FLAG_PEAK, 90, 50, 230, 0x00, 0xFA, 40, 0x00, 0x64];
        assert_eq!(d.len(), 17);
        let stats = decode_lap_stats(36, &d).expect("decodes");
        assert_eq!(stats.lap_id, 1);
        assert_eq!(stats.ms_val, 0x0102);
        assert_eq!(stats.rssi_val, 200);
        assert_eq!(stats.node_peak_rssi, 220);
        assert_eq!(stats.pass_peak_rssi, 210);
        assert_eq!(stats.loop_time, 0x10);
        assert_eq!(stats.crossing_flag, Some(true));
        assert_eq!(stats.pass_nadir_rssi, 90);
        assert_eq!(stats.node_nadir_rssi, 50);
        assert_eq!(stats.pn_peak_rssi, 230);
        assert_eq!(stats.pn_peak_first_ms, 0xFA);
        assert_eq!(stats.pn_nadir_rssi, 0); // PEAK flag set: nadir history not reported
    }

    #[test]
    fn decode_lap_stats_rejects_invalid_rssi() {
        // rssi byte 0 -> Python rejects the reading (fields stay default)
        let d = vec![0u8; 16];
        let stats = decode_lap_stats(36, &d).expect("decodes");
        assert_eq!(stats.rssi_val, 0);
        assert_eq!(stats.node_peak_rssi, 0);
        assert_eq!(stats.crossing_flag, None);
    }

    #[test]
    fn decode_lap_stats_legacy_api12_uses_old_offsets() {
        // api<13 offsets: lap_id=0, ms u32@1, rssi=5, nodePeak=7,
        // passPeak=9, loopTime=11, flags=15, passNadir=16, nodeNadir=18,
        // peak=20, peakFirst=22, nadir=24, nadirFirst=26 (28 bytes)
        let mut d = vec![0u8; 28];
        d[0] = 3;
        d[1..5].copy_from_slice(&[0, 0, 0, 10]); // ms_val u32
        d[5] = 150; // rssi
        d[7] = 170; // nodePeak
        d[9] = 160; // passPeak
        d[11] = 0x00; d[12] = 0x14; // loopTime u16 = 20
        d[15] = LAPSTATS_FLAG_CROSSING; // flags
        d[16] = 80; // passNadir
        d[18] = 40; // nodeNadir
        let stats = decode_lap_stats(12, &d).expect("decodes");
        assert_eq!(stats.lap_id, 3);
        assert_eq!(stats.ms_val, 10);
        assert_eq!(stats.rssi_val, 150);
        assert_eq!(stats.node_peak_rssi, 170);
        assert_eq!(stats.pass_peak_rssi, 160);
        assert_eq!(stats.loop_time, 20);
        assert_eq!(stats.crossing_flag, Some(true));
        assert_eq!(stats.pass_nadir_rssi, 80);
        // node nadir is only reported on API >= 13 (matches Python)
        assert_eq!(stats.node_nadir_rssi, 0);
    }

    #[test]
    fn port_cache_key_normalizes() {
        assert_eq!(port_cache_key("/dev/ttyAMA0"), "ttyAMA0");
        assert_eq!(port_cache_key("ttyAMA0"), "ttyAMA0");
    }

    // -- frequency setting (RHInterface.set_frequency) ---------------------

    #[derive(Default)]
    struct FakeSeat {
        api: u16,
        frequency: std::cell::Cell<u16>,
        /// read-backs that disagree before the node agrees
        bad_readbacks: std::cell::Cell<u32>,
        /// TEST_RX_REGISTER replies; empty means "always passes"
        register_results: std::cell::RefCell<std::collections::VecDeque<u8>>,
        writes: std::cell::RefCell<Vec<(u8, Vec<u8>)>>,
        register_reads: std::cell::Cell<u32>,
    }

    impl FakeSeat {
        fn with_api(api: u16) -> Self {
            FakeSeat {
                api,
                ..Default::default()
            }
        }
    }

    impl NodeLink for FakeSeat {
        fn read_block(&self, command: u8, size: usize) -> Option<Vec<u8>> {
            match command {
                READ_FREQUENCY if size == 2 => {
                    if self.bad_readbacks.get() > 0 {
                        self.bad_readbacks.set(self.bad_readbacks.get() - 1);
                        Some(pack_16(self.frequency.get().wrapping_sub(1)))
                    } else {
                        Some(pack_16(self.frequency.get()))
                    }
                }
                TEST_RX_REGISTER if size == 1 => {
                    self.register_reads.set(self.register_reads.get() + 1);
                    Some(vec![self.register_results.borrow_mut().pop_front().unwrap_or(1)])
                }
                _ => None,
            }
        }

        fn write_block(&self, command: u8, data: &[u8]) -> bool {
            if command == WRITE_FREQUENCY && data.len() == 2 {
                self.frequency.set(unpack_16(data));
            }
            self.writes.borrow_mut().push((command, data.to_vec()));
            true
        }

        fn api_level(&self) -> u16 {
            self.api
        }
    }

    fn frequency_writes(seat: &FakeSeat) -> Vec<Vec<u8>> {
        seat.writes
            .borrow()
            .iter()
            .filter(|(cmd, _)| *cmd == WRITE_FREQUENCY)
            .map(|(_, data)| data.clone())
            .collect()
    }

    #[test]
    fn a_confirmed_frequency_is_written_once() {
        // API 35: no register test exists, the read-back is the confirmation.
        let seat = FakeSeat::with_api(35);
        assert!(set_frequency_verified(&seat, 5800));
        assert_eq!(frequency_writes(&seat), vec![pack_16(5800)]);
        assert_eq!(seat.register_reads.get(), 0);
    }

    #[test]
    fn a_wrong_readback_is_retried() {
        let seat = FakeSeat::with_api(35);
        seat.bad_readbacks.set(1);
        assert!(set_frequency_verified(&seat, 5740));
        assert_eq!(
            frequency_writes(&seat).len(),
            2,
            "the write is repeated until the node reports the value back"
        );
        assert_eq!(seat.frequency.get(), 5740);
    }

    #[test]
    fn api36_must_pass_the_rx_register_test() {
        let seat = FakeSeat::with_api(36);
        seat.register_results
            .borrow_mut()
            .extend([0u8, 0, 0, 0, 0]);
        assert!(
            !set_frequency_verified(&seat, 5800),
            "a seat that never stores the frequency must report failure"
        );
        assert_eq!(seat.register_reads.get(), MAX_FREQUENCY_RETRY_COUNT + 1);
        assert_eq!(
            frequency_writes(&seat).len(),
            (MAX_FREQUENCY_RETRY_COUNT + 1) as usize,
            "each register-test failure retries the whole write"
        );
    }

    #[test]
    fn api36_passes_when_the_register_holds_the_frequency() {
        let seat = FakeSeat::with_api(36);
        assert!(set_frequency_verified(&seat, 5658));
        assert_eq!(seat.register_reads.get(), 1);
        assert_eq!(frequency_writes(&seat), vec![pack_16(5658)]);
    }

    #[test]
    fn the_register_test_runs_after_a_settle_delay() {
        let seat = FakeSeat::with_api(36);
        let started = std::time::Instant::now();
        assert!(set_frequency_verified(&seat, 5800));
        assert!(
            started.elapsed() >= RX_REGISTER_SETTLE,
            "reading the register before the VCOs settle gives false failures"
        );
    }

    #[test]
    fn disabling_a_seat_powers_the_receiver_down() {
        // API 36 node: 1111 tells the board to stop the RX module, and there is
        // nothing to verify - the seat keeps frequency 0.
        let seat = FakeSeat::with_api(36);
        assert!(set_frequency_verified(&seat, 0));
        assert_eq!(frequency_writes(&seat), vec![pack_16(1111)]);
        assert_eq!(seat.register_reads.get(), 0);
    }

    #[test]
    fn older_nodes_power_down_at_5800() {
        let seat = FakeSeat::with_api(20);
        assert!(set_frequency_verified(&seat, 0));
        assert_eq!(frequency_writes(&seat), vec![pack_16(5800)]);
    }

    // -- network serial ports (url_port.py / serial_node.py URL handling) ----

    #[test]
    fn discovers_nodes_over_socket_url() {
        let fake = crate::url_port::fake_node::FakeNode::start(2);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let nodes = discover_nodes(&[url], None);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].api_level, 36);
        assert_eq!(nodes[0].firmware_version, "1.2.3");
        assert_eq!(
            nodes.iter().map(|n| n.multi_node_index).collect::<Vec<_>>(),
            vec![0, 1]
        );
        // one connection for the multi-node processor
        assert!(Arc::ptr_eq(&nodes[0].serial, &nodes[1].serial));
        // a network port is reopened after the short network delay
        assert_eq!(nodes[0].reopen_delay_secs, REOPEN_S32_DELAY_SECS);

        // protocol I/O over the socket: the seat is selected, then read/write
        let data = nodes[1].read_block(0x0D, 8).expect("read block");
        assert_eq!(data, vec![0, 0x03, 0xE8, 50, 120, 0, 0x07, 0xD0]);
        assert_eq!(fake.cur(), 1);
        assert!(nodes[0].write_block(0x51, &pack_16(5917)));
        let read = nodes[0].read_block(0x03, 2).expect("read frequency");
        assert_eq!(unpack_16(&read), 5917);
        assert_eq!(fake.freq(0), 5917);
    }

    #[test]
    fn unsupported_urls_are_skipped() {
        let fake = crate::url_port::fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let nodes = discover_nodes(
            &[
                format!("rfc2217://127.0.0.1:{}", fake.port()),
                format!(" {}", url),
                "nosuch://x:1".to_string(),
                url.clone(),
            ],
            None,
        );
        assert_eq!(nodes.len(), 1);
    }

    #[test]
    fn unreachable_url_port_is_empty_quickly() {
        let free = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let url = format!("socket://127.0.0.1:{}", free);
        let start = std::time::Instant::now();
        let nodes = discover_nodes(&[url], None);
        assert!(nodes.is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn unanswered_command_does_not_mark_a_network_port_lost() {
        // mirror src/tests/test_socket_ports.py::test_unanswered_command: a
        // node that does not answer one command is not a lost connection
        let fake = crate::url_port::fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let nodes = discover_nodes(&[url], None);
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        fake.set_ignore(0x23);
        for _ in 0..4 {
            assert!(node.read_block(0x23, 1).is_none());
            assert!(node.read_block(0x0D, 8).is_some());
        }
        assert!(!node.reopen_pending());
        assert!(fake.read_replies() > 0);
    }

    #[test]
    fn silent_network_port_is_lost_and_reopened() {
        let fake = crate::url_port::fake_node::FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        let nodes = discover_nodes(&[url], None);
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert!(node.read_block(0x0D, 8).is_some());

        // a far end that stops answering (cable pulled) gives only timeouts:
        // the port is marked lost after NET_NO_DATA_LIMIT reads and
        // NET_NO_DATA_SECS quiet, and its connection is closed
        fake.set_silent(true);
        let mut reads = 0;
        while !node.reopen_pending() && reads < 30 {
            node.read_block(0x0D, 8);
            reads += 1;
        }
        assert!(node.reopen_pending(), "port not marked lost");
        assert!(!node.open_port_alive());
        assert!(node.read_block(0x0D, 8).is_none());

        // answering again: the port is reopened in the background after the
        // retry delay (url_port.next_retry_delay)
        fake.set_silent(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            node.port_available();
            if !node.reopen_pending() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "port not reopened (wait {:?})",
                *node.port_state.reopen_wait.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(node.reopen_count(), 1);
        assert!(node.read_block(0x0D, 8).is_some());
    }

    // -- probing a runtime-added port (serial_node.py ProbeSerial) ------------

    #[test]
    fn probe_call_limit_is_clamped_to_the_probe_deadline() {
        // serial_node.ProbeSerial._run:
        //   limit_secs = max(PROBE_MIN_LIMIT_SECS, min(limit_secs, deadline - now))
        assert_eq!(probe_call_limit(5.0, 100.0, 96.0, 1.0), 4.0);
        assert_eq!(probe_call_limit(5.0, 100.0, 92.0, 1.0), 5.0);
        assert_eq!(probe_call_limit(20.0, 100.0, 98.0, 1.0), 2.0);
        // past the deadline a call still gets the minimum time
        assert_eq!(probe_call_limit(5.0, 100.0, 101.0, 1.0), 1.0);
        assert_eq!(probe_call_limit(0.5, 100.0, 99.0, 0.2), 0.5);
    }

    #[test]
    fn probe_call_without_deadline_runs_directly() {
        let stuck = AtomicBool::new(false);
        let result = run_probe_call("port", None, 0.05, 0.05, &stuck, 0.0, || Ok(42));
        assert_eq!(result.unwrap(), 42);
        assert!(!stuck.load(Ordering::Relaxed));
    }

    #[test]
    fn probe_call_passes_through_the_worker_error() {
        let stuck = AtomicBool::new(false);
        let result: std::io::Result<()> = run_probe_call(
            "port",
            Some(10.0),
            5.0,
            1.0,
            &stuck,
            10.0,
            || Err(std::io::Error::new(std::io::ErrorKind::NotFound, "boom")),
        );
        let err = result.expect_err("worker error must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(err.to_string(), "boom");
        assert!(!stuck.load(Ordering::Relaxed));
    }

    #[test]
    fn probe_call_that_does_not_return_in_time_marks_the_port_stuck() {
        let stuck = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let result: std::io::Result<()> = run_probe_call(
            "/dev/ttyUSB0",
            Some(10.0),
            5.0,
            0.05,
            &stuck,
            10.0,
            || {
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            },
        );
        let err = result.expect_err("a slow call must fail");
        assert!(err.to_string().contains("/dev/ttyUSB0 is not responding"));
        assert!(stuck.load(Ordering::Relaxed));
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn probe_call_uses_the_deadline_as_the_budget() {
        // a call limited by the remaining probe time, not by the per-call
        // limit (5 s): with 50 ms left it must give up quickly
        let stuck = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let result: std::io::Result<()> = run_probe_call(
            "port",
            Some(10.0),
            5.0,
            0.05,
            &stuck,
            9.95,
            || {
                std::thread::sleep(Duration::from_millis(400));
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn probe_call_refuses_after_the_port_is_stuck() {
        let stuck = AtomicBool::new(true);
        let result: std::io::Result<u8> = run_probe_call(
            "port",
            Some(10.0),
            5.0,
            1.0,
            &stuck,
            10.0,
            || panic!("must not run on a stuck port"),
        );
        assert!(result.is_err());
    }

    // -- missing-port log level (serial_node.discover) ------------------------

    #[test]
    fn missing_port_is_logged_as_warning_unless_s32_bpill_onboard_uart() {
        // the four cases of test_missing_port_log_level in
        // src/tests/test_socket_ports.py
        let configured = DiscoverOptions {
            runtime_ports: false,
            is_s32_bpill: false,
        };
        let s32 = DiscoverOptions {
            runtime_ports: false,
            is_s32_bpill: true,
        };
        let runtime = DiscoverOptions {
            runtime_ports: true,
            is_s32_bpill: false,
        };
        assert!(discover_failure_is_warning("/dev/ttyAMA97", configured));
        assert!(!discover_failure_is_warning("/dev/ttyAMA97", s32));
        assert!(discover_failure_is_warning("/dev/ttyACM97", s32));
        assert!(discover_failure_is_warning("/dev/ttyACM97", runtime));

        // a present port that fails is a real failure: ERROR when configured,
        // WARNING when added at runtime (never "missing")
        let dir = std::env::temp_dir().join(format!("rh_probe_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let present = dir.join("port");
        std::fs::write(&present, b"").unwrap();
        let present = present.to_string_lossy().to_string();
        assert!(!discover_failure_is_warning(&present, configured));
        assert!(discover_failure_is_warning(&present, runtime));
        assert!(!discover_failure_is_warning(&present, s32));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_port_discovery_returns_immediately() {
        let paths = vec!["/dev/rh-no-such-port".to_string()];
        let started = std::time::Instant::now();
        let nodes = discover_nodes_with(
            &paths,
            None,
            DiscoverOptions {
                runtime_ports: true,
                is_s32_bpill: false,
            },
        );
        assert!(nodes.is_empty());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
