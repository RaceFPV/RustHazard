//! Real hardware interface — wires serial nodes into the server's race
//! state.  Replaces the mock node system when SERIAL_PORTS is configured.
//!
//! Supports two node types:
//! - Full RH LAP_STATS nodes (STM32): the node does crossing detection
//!   on-board and reports everything in a single block read
//! - Simple nodes (ESP32 etc.): no LAP_STATS; the server polls RSSI
//!   peak/nadir and does threshold-based crossing detection itself

use crate::race as race_ops;
use crate::serial::{self, SerialNode};
use crate::state::*;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::info;

pub struct HardwareInterface {
    pub nodes: Vec<Arc<SerialNode>>,
    pub port_names: Vec<String>,
    /// device identity of each adopted port, remembered so a board that
    /// re-enumerates under a new name is not adopted a second time
    pub usb_ids: Vec<Option<String>>,
    /// USB serial devices that answered no node protocol; not probed again
    /// (the C5VTX rig on COM4 otherwise looks new on every scan)
    rejected_ids: std::collections::HashSet<String>,
    /// monotonic time of the last reopen attempt, per port
    port_reopen_at: std::collections::HashMap<String, f64>,
    /// exponentially growing reopen delay per port, cleared when it answers
    port_reopen_backoff: std::collections::HashMap<String, f64>,
    /// a port was reopened; wait for READ_REVISION_CODE before restoring
    /// frequency/levels (Python's _check_restore_node_settings)
    restore_pending: Vec<bool>,
    pub lap_stats_supported: Vec<bool>,
    pub last_rssi: Vec<i64>,
    pub last_crossing: Vec<bool>,
    pub last_peak: Vec<i64>,
    pub last_lap_id: Vec<i32>,
    pub server_crossing_active: Vec<bool>,
    pub server_crossing_start: Vec<f64>,
    /// current enter/exit-at levels (cache; nodes are behind Arc)
    pub cur_enter_at: Vec<i64>,
    pub cur_exit_at: Vec<i64>,
    /// consecutive failed read cycles per node (drives port reopen)
    pub read_fail_streak: Vec<u32>,
    /// set after a port reopen: next lap read syncs the lap counter
    /// without recording a pass (rh_lap_check_pending)
    pub lap_check_pending: Vec<bool>,
    /// last serial reopen_count seen per node (node.rh_restored_count):
    /// a change means the board restarted and its settings must be restored
    restored_count: Vec<u32>,
    /// ports reported as lost (RHInterface.lost_ports); their nodes are
    /// displayed with zero RSSI and are not crossing
    pub lost_ports: HashSet<String>,
    /// port -> monotonic time first seen lost
    /// (server.check_lost_serial_ports.lost_times)
    lost_times: HashMap<String, f64>,
    /// lost ports that were warned about
    /// (server.check_lost_serial_ports.warned_ports)
    warned_ports: HashSet<String>,
    /// S32_BPill board flag (serial_node.discover isS32BPillFlag): set from
    /// the GENERAL.FORCE_S32_BPILL_FLAG config item (Rust has no GPIO detect)
    is_s32_bpill: bool,
    /// a node whose serial port was lost; waiting for data after reconnect
    /// (node.history_gap_flag / node.history_gap_settle_time)
    history_gap_flag: Vec<bool>,
    history_gap_settle_time: Vec<Option<f64>>,
    /// monotonic time of the last successful lap-stats read per node
    /// (node.last_read_ok_time)
    last_read_ok_time: Vec<Option<f64>>,
}

/// consecutive failed update passes before attempting a port reopen
const REOPEN_AFTER_FAILS: u32 = 10;
/// LOST_PORT_WARN_SECS: time a node port is lost before warning and
/// displaying zero RSSI (server.py)
pub const LOST_PORT_WARN_SECS: f64 = 3.0;
/// LOST_PORT_CHECK_INTERVAL_SECS: how often lost ports are checked (server.py)
pub const LOST_PORT_CHECK_INTERVAL_SECS: f64 = 1.0;

/// Result of one check_lost_serial_ports pass.
#[derive(Default)]
pub struct LostPortCheck {
    /// the lost-port set changed (update the node-port UI message)
    pub changed: bool,
    /// reconnected ports, for the 'node_port_reconnected' event
    pub reconnected_ports: Vec<String>,
    /// priority_message texts to broadcast (lost and reconnected)
    pub messages: Vec<String>,
}

/// server.get_port_seats_str: text for a seat list, such as " (seats 1-8)"
/// or " (seats 1, 3)"; blank when there are no seats.  Two seats are always
/// listed individually; three or more consecutive seats collapse to a range.
pub fn port_seats_str(seats: &[usize]) -> String {
    if seats.is_empty() {
        return String::new();
    }
    let mut seats = seats.to_vec();
    seats.sort_unstable();
    let seats_str = if seats.len() > 2 && seats[seats.len() - 1] - seats[0] == seats.len() - 1 {
        format!("{}-{}", seats[0], seats[seats.len() - 1])
    } else {
        seats
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        " ({} {})",
        if seats.len() == 1 { "seat" } else { "seats" },
        seats_str
    )
}

/// RHInterface.HISTORY_GAP_SETTLE_SECS: time after node settings are restored
/// before its RSSI is used to end a history gap
const HISTORY_GAP_SETTLE_SECS: f64 = 0.5;

/// Identity of the physical USB device behind a serial port.  On Windows the
/// USB descriptor (VID/PID/serial) is the only stable identity: COM names
/// change across a replug, and there is no /dev/serial/by-id.  Without this
/// every scan treated every free USB serial port as a new node and probed it
/// forever (including the C5VTX rig on COM4).
fn usb_identity(port: &str) -> Option<String> {
    if crate::url_port::is_url_port(port) {
        return None; // network ports have no USB identity
    }
    if cfg!(windows) {
        let wanted = port
            .trim_start_matches("\\\\.\\")
            .trim_start_matches("/dev/");
        let ports = serialport::available_ports().ok()?;
        for info in ports {
            if !info.port_name.eq_ignore_ascii_case(wanted) {
                continue;
            }
            if let serialport::SerialPortType::UsbPort(usb) = info.port_type {
                let serial = usb.serial_number.unwrap_or_default();
                return Some(format!("usb:{:04x}:{:04x}:{}", usb.vid, usb.pid, serial));
            }
            return None;
        }
        return None;
    }
    let target = std::fs::canonicalize(port).ok()?;
    for entry in std::fs::read_dir("/dev/serial/by-id").ok()?.flatten() {
        if std::fs::canonicalize(entry.path()).ok().as_deref() == Some(target.as_path()) {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

/// The current port name for a known device identity, if it is attached.
/// Used when a replug moved the board from COM20 to another COM number.
fn port_for_identity(id: &str) -> Option<String> {
    if cfg!(windows) {
        let ports = serialport::available_ports().ok()?;
        for info in ports {
            if usb_identity(&info.port_name).as_deref() == Some(id) {
                return Some(info.port_name);
            }
        }
        return None;
    }
    for entry in std::fs::read_dir("/dev/serial/by-id").ok()?.flatten() {
        if entry.file_name().to_string_lossy() == id {
            return Some(entry.path().to_string_lossy().into_owned());
        }
    }
    None
}

/// A candidate is new only if its device is not already represented. Unknown
/// identity keeps the old behaviour, so nothing is lost on platforms without
/// by-id links.
fn is_new_device(id: Option<String>, known: &std::collections::HashSet<String>) -> bool {
    match id {
        Some(id) => !known.contains(&id),
        None => true,
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn known_identity_is_not_new() {
        let mut known = std::collections::HashSet::new();
        known.insert("usb-Espressif_38:44:BE:BE:64:C0-if00".to_string());
        assert!(!is_new_device(
            Some("usb-Espressif_38:44:BE:BE:64:C0-if00".into()), &known));
        assert!(is_new_device(
            Some("usb-Espressif_other-if00".into()), &known));
        assert!(is_new_device(None, &known), "unknown identity must not block");
    }
}

impl HardwareInterface {
    pub fn new(port_names: &[String], is_s32_bpill: bool) -> Self {
        HardwareInterface {
            nodes: Vec::new(),
            port_names: port_names.to_vec(),
            usb_ids: Vec::new(),
            rejected_ids: std::collections::HashSet::new(),
            port_reopen_at: std::collections::HashMap::new(),
            port_reopen_backoff: std::collections::HashMap::new(),
            restore_pending: Vec::new(),
            lap_stats_supported: Vec::new(),
            last_rssi: Vec::new(),
            last_crossing: Vec::new(),
            last_peak: Vec::new(),
            last_lap_id: Vec::new(),
            server_crossing_active: Vec::new(),
            server_crossing_start: Vec::new(),
            cur_enter_at: Vec::new(),
            cur_exit_at: Vec::new(),
            read_fail_streak: Vec::new(),
            lap_check_pending: Vec::new(),
            restored_count: Vec::new(),
            lost_ports: HashSet::new(),
            lost_times: HashMap::new(),
            warned_ports: HashSet::new(),
            is_s32_bpill,
            history_gap_flag: Vec::new(),
            history_gap_settle_time: Vec::new(),
            last_read_ok_time: Vec::new(),
        }
    }

    pub fn discover(&mut self, cache_path: Option<&std::path::Path>) {
        let port_paths: Vec<String> = self
            .port_names
            .iter()
            .map(|p| {
                if crate::url_port::is_url_port(p)
                    || p.starts_with("/dev/")
                    || cfg!(windows)
                {
                    // Windows port names (e.g. "COM3") and network URLs are
                    // used as-is
                    p.clone()
                } else {
                    format!("/dev/{}", p)
                }
            })
            .collect();
        // serial_node.discover(idxOffset, config, isS32BPillFlag): configured
        // ports (no 'ports' argument)
        let discovered = serial::discover_nodes_with(
            &port_paths,
            cache_path,
            serial::DiscoverOptions {
                runtime_ports: false,
                is_s32_bpill: self.is_s32_bpill,
            },
        );
        self.nodes = discovered.into_iter().map(Arc::new).collect();
        let n = self.nodes.len();
        // nodes with API level >= 13 do on-board crossing detection and
        // report full lap stats; older nodes need server-side detection
        self.lap_stats_supported = self.nodes.iter().map(|nd| nd.api_level >= 13).collect();
        self.last_rssi = vec![0; n];
        self.last_crossing = vec![false; n];
        self.last_peak = vec![0; n];
        self.last_lap_id = vec![-1; n];
        self.server_crossing_active = vec![false; n];
        self.server_crossing_start = vec![0.0; n];
        self.cur_enter_at = self.nodes.iter().map(|nd| nd.enter_at_level).collect();
        self.cur_exit_at = self.nodes.iter().map(|nd| nd.exit_at_level).collect();
        self.read_fail_streak = vec![0; n];
        self.lap_check_pending = vec![false; n];
        self.restore_pending = vec![false; n];
        self.restored_count = vec![0; n];
        self.lost_ports.clear();
        self.lost_times.clear();
        self.warned_ports.clear();
        self.history_gap_flag = vec![false; n];
        self.history_gap_settle_time = vec![None; n];
        self.last_read_ok_time = vec![None; n];
        self.usb_ids = self.nodes.iter().map(|nd| usb_identity(&nd.port)).collect();
    }

    pub fn num_nodes(&self) -> usize {
        self.nodes.len()
    }

    #[allow(dead_code)]
    pub fn node_frequencies(&self) -> Vec<u16> {
        self.nodes.iter().map(|n| n.frequency).collect()
    }

    /// Sets a seat's frequency and returns whether the node confirmed it.
    /// API 36+ nodes also run the RX register test (RHInterface.set_frequency),
    /// which is how a receiver with broken SPI - or a frequency it cannot tune
    /// - is caught instead of silently racing on nothing.
    pub fn set_frequency(&self, node_index: usize, freq: u16) -> bool {
        let Some(node) = self.nodes.get(node_index) else {
            return false;
        };
        if node.scan_hold() {
            // settings are kept and sent later (RHInterface._settings_deferred):
            // the band scanner has the node; scan_end restores the profile's
            // frequency when the scan is done
            return true;
        }
        let confirmed = node.set_frequency(freq);
        if !confirmed {
            tracing::warn!(
                "Node {} failed register test; check RX SPI communications (frequency {})",
                node_index + 1,
                freq
            );
        }
        confirmed
    }

    pub fn set_enter_at_level(&mut self, node_index: usize, level: i64) {
        if let Some(node) = self.nodes.get(node_index) {
            if !node.scan_hold() {
                node.write_enter_at_level(level as u16);
            }
        }
        if let Some(v) = self.cur_enter_at.get_mut(node_index) {
            *v = level;
        }
    }

    pub fn set_exit_at_level(&mut self, node_index: usize, level: i64) {
        if let Some(node) = self.nodes.get(node_index) {
            if !node.scan_hold() {
                node.write_exit_at_level(level as u16);
            }
        }
        if let Some(v) = self.cur_exit_at.get_mut(node_index) {
            *v = level;
        }
    }

    pub fn force_end_crossing(&self, node_index: usize) {
        if let Some(node) = self.nodes.get(node_index) {
            node.force_end_crossing();
        }
    }

    /// RHInterface.get_open_serial_ports: {port: connected} for the ports
    /// used by nodes (connected is False for a lost port).
    pub fn get_open_serial_ports(&self) -> HashMap<String, bool> {
        let mut ports = HashMap::new();
        for node in &self.nodes {
            ports.insert(node.port.clone(), !node.reopen_pending());
        }
        ports
    }

    /// RHInterface.set_lost_ports: the serial ports reported as lost; their
    /// nodes are displayed with zero RSSI and are not crossing.
    pub fn set_lost_ports(&mut self, ports: impl IntoIterator<Item = String>) {
        self.lost_ports = ports.into_iter().collect();
    }

    /// RHInterface.is_port_restored: True if the given (open) serial port is
    /// ready for use: not being reopened, and with node settings restored
    /// after a reconnect.
    pub fn is_port_restored(&self, port: &str) -> bool {
        let mut any_node = false;
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.port != port {
                continue;
            }
            any_node = true;
            let restored = self.restored_count.get(idx).copied().unwrap_or(0);
            if !node.reopen_pending() && node.reopen_count() == restored {
                return true;
            }
        }
        !any_node
    }

    /// server.get_port_seats_str: text for the seats of the nodes on the
    /// given port, such as " (seats 1-8)" (blank if none).
    pub fn get_port_seats_str(&self, port: &str) -> String {
        let seats: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.port == port)
            .map(|(idx, _)| idx + 1)
            .collect();
        port_seats_str(&seats)
    }

    /// server.check_lost_serial_ports: warns when the connection to a node
    /// port is lost (e.g. USB node unplugged) and notifies when it is
    /// restored.  'lost_ports' is updated when the lost set changed.
    pub fn check_lost_serial_ports(&mut self, now: f64) -> LostPortCheck {
        let port_status = self.get_open_serial_ports();
        let mut result = LostPortCheck::default();
        let mut tracked_ports: Vec<String> = self.lost_times.keys().cloned().collect();
        tracked_ports.sort();
        for port in tracked_ports {
            // ports removed or reconnected
            if port_status.get(&port).copied().unwrap_or(true) {
                if self.warned_ports.contains(&port)
                    && port_status.contains_key(&port)
                    && !self.is_port_restored(&port)
                {
                    continue; // reconnected, but node settings not yet restored
                }
                self.lost_times.remove(&port);
                if self.warned_ports.remove(&port) {
                    result.changed = true;
                    if port_status.contains_key(&port) {
                        tracing::info!("Node port '{}' reconnected", port);
                        result
                            .messages
                            .push(format!("Node port '{}' reconnected", port));
                        result.reconnected_ports.push(port);
                    }
                }
            }
        }
        let mut ports: Vec<String> = port_status.keys().cloned().collect();
        ports.sort();
        for port in ports {
            let connected = port_status[&port];
            if connected || self.warned_ports.contains(&port) {
                continue;
            }
            let lost_since = *self.lost_times.entry(port.clone()).or_insert(now);
            if now - lost_since >= LOST_PORT_WARN_SECS {
                self.warned_ports.insert(port.clone());
                result.changed = true;
                let seats_str = self.get_port_seats_str(&port);
                tracing::warn!(
                    "Lost connection to node port '{}'{}; it may need to be reconnected",
                    port,
                    seats_str
                );
                result.messages.push(format!(
                    "Lost connection to node port '{}'{}; it may need to be reconnected",
                    port, seats_str
                ));
            }
        }
        if result.changed {
            // nodes on lost ports are displayed with zero RSSI
            let warned = self.warned_ports.clone();
            self.set_lost_ports(warned);
        }
        result
    }

    /// One update pass over all hardware nodes.
    pub fn update(&mut self, state: &SharedState, now: f64) {
        let (racing, race_status) = {
            let race = state.race.lock().unwrap();
            (race.race_status == RACE_STATUS_RACING, race.race_status)
        };

        for idx in 0..self.nodes.len() {
            if idx >= self.lap_stats_supported.len() {
                break;
            }
            let node = self.nodes[idx].clone();

            if node.scan_hold() {
                continue; // in use by band scanner (no polling)
            }

            // a network port was just lost (serial_node.handle_port_error):
            // remember where the RSSI history has a gap (RHInterface.update
            // history_gap_flag / BaseHardwareInterface.add_history_gap_entry)
            if node.reopen_pending()
                && !self.history_gap_flag.get(idx).copied().unwrap_or(false)
            {
                self.history_gap_flag[idx] = true;
                self.history_gap_settle_time[idx] = None;
                if let Some(last_ok) = self.last_read_ok_time.get(idx).copied().flatten() {
                    let has_history = state
                        .mock
                        .lock()
                        .unwrap()
                        .get(idx)
                        .map(|m| !m.history_times.is_empty())
                        .unwrap_or(false);
                    if has_history {
                        self.add_history_gap_entry(state, idx, last_ok);
                    }
                }
            }

            // serial reopen_count changed: the board restarted (a module reboot
            // marks it via set_restarted), or a lost port was reopened, so
            // restore its node settings once it answers again
            // (_check_restore_node_settings).  restored_count is advanced only
            // when the restore succeeded, so is_port_restored stays false
            // until the node is fully back.
            if self.restored_count.get(idx).copied().unwrap_or(0) != node.reopen_count() {
                self.lap_check_pending[idx] = true;
                self.restore_pending[idx] = true;
            }

            // A port was just reopened.  Do not write anything until the
            // node answers a harmless revision read - writing to a board
            // that is still booting is what kept the C5 in a reset loop.
            if self.restore_pending.get(idx).copied().unwrap_or(false) {
                if node.read_block(serial::READ_REVISION_CODE, 2).is_some() {
                    // The desired state comes from the current profile, not
                    // node.frequency: after a reboot the board is back on its
                    // firmware-seeded channels while node.frequency still
                    // holds the value read at the previous boot. Restoring
                    // the cached value left every seat but the first one
                    // mistuned after a replug.
                    let want = crate::db::with_db(state, |conn| {
                        let pid = crate::db::current_profile_id(conn);
                        crate::db::profile_frequencies(conn, pid)
                            .get(idx)
                            .map(|(_, _, f)| *f)
                            .unwrap_or(0)
                    });
                    if want > 0 && !node.set_frequency(want as u16) {
                        // keep the restore pending: try again on the next pass
                        tracing::warn!(
                            "Node {} failed to take its profile frequency {} after reopen",
                            idx + 1,
                            want
                        );
                    } else {
                        let (e, x) = crate::autoadjust::node_levels(state, idx);
                        self.cur_enter_at[idx] = e;
                        self.cur_exit_at[idx] = x;
                        let _ = node.write_enter_at_level(e as u16);
                        let _ = node.write_exit_at_level(x as u16);
                        self.restore_pending[idx] = false;
                        // node.rh_restored_count = reopen_count
                        // (RHInterface._check_restore_node_settings):
                        // is_port_restored becomes true only now
                        self.restored_count[idx] = node.reopen_count();
                        self.port_reopen_backoff.remove(&node.port);
                        // _check_restore_node_settings: the RSSI is used to end a
                        // history gap after this settle time
                        self.history_gap_settle_time[idx] =
                            Some(now + HISTORY_GAP_SETTLE_SECS);
                        tracing::info!(
                            "Node {} answered after reopen; frequency {} and levels restored",
                            idx + 1,
                            want
                        );
                    }
                }
            }

            if self.lap_stats_supported[idx] {
                // Full LAP_STATS node (STM32 etc.) — crossing detection
                // done on-board, reported in the block read
                match node.read_lap_stats() {
                    Some(stats) => {
                        self.process_lap_stats(state, idx, &node, stats, racing, race_status, now)
                    }
                    None => self.handle_read_failure(idx, &node),
                }
            } else {
                // Simple node — server-side crossing detection
                self.poll_simple_node(state, idx, &node, racing, now);
            }
        }
    }

    /// Scans /dev for newly-attached serial nodes and adds them at
    /// runtime (check_serial_ports_appeared in server.py).  Candidate
    /// ports are ttyUSB*/ttyACM* devices not already managed; `exclude`
    /// filters configured/other-service ports.
    pub fn hotplug_scan(&mut self, state: &SharedState, exclude: &[String]) {
        let managed: std::collections::HashSet<String> = self
            .port_names
            .iter()
            .chain(self.nodes.iter().map(|n| &n.port))
            .map(|p| p.trim_start_matches("/dev/").to_string())
            .collect();
        let mut candidates: Vec<String> = Vec::new();
        if cfg!(windows) {
            // Windows: enumerate USB serial adapters via the serialport API
            let ports = match serialport::available_ports() {
                Ok(ports) => ports,
                Err(_) => return,
            };
            for port in ports {
                if !matches!(
                    port.port_type,
                    serialport::SerialPortType::UsbPort(_)
                ) {
                    continue;
                }
                if managed.contains(&port.port_name)
                    || exclude.iter().any(|e| e.contains(&port.port_name))
                {
                    continue;
                }
                candidates.push(port.port_name);
            }
        } else {
            let dir = match std::fs::read_dir("/dev") {
                Ok(d) => d,
                Err(_) => return,
            };
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !(name.starts_with("ttyUSB") || name.starts_with("ttyACM")) {
                    continue;
                }
                if managed.contains(&name) || exclude.iter().any(|e| e.contains(&name)) {
                    continue;
                }
                candidates.push(name);
            }
        }
        if candidates.is_empty() {
            return;
        }
        let race_status = state.race.lock().unwrap().race_status;
        if race_status == RACE_STATUS_RACING || race_status == RACE_STATUS_STAGING {
            return; // no discovery while a race is live (Python parity)
        }
        let port_paths: Vec<String> = candidates
            .iter()
            .map(|c| {
                if cfg!(windows) {
                    c.clone()
                } else {
                    format!("/dev/{}", c)
                }
            })
            .collect();
        // A board that drops off and re-enumerates comes back under a new
        // ttyACM name. Match on the by-id identity remembered when the node was
        // adopted, so one board cannot be adopted twice: without this, every
        // reset grows the seat count by eight (8 -> 16 -> 24).
        let mut known_ids: std::collections::HashSet<String> =
            self.usb_ids.iter().flatten().cloned().collect();
        // A device that already failed the node-protocol probe is not a node;
        // do not keep resetting it on every five-second scan.
        known_ids.extend(self.rejected_ids.iter().cloned());
        for p in exclude.iter() {
            if let Some(id) = usb_identity(p) {
                known_ids.insert(id);
            }
        }
        let port_paths: Vec<String> = port_paths
            .into_iter()
            .filter(|p| is_new_device(usb_identity(p), &known_ids))
            .collect();
        if port_paths.is_empty() {
            return;
        }
        tracing::info!("New serial port(s) detected: {:?}", port_paths);
        // check_serial_ports_appeared -> add_serial_ports: ports added at runtime
        let found = serial::discover_nodes_with(
            &port_paths,
            None,
            serial::DiscoverOptions {
                runtime_ports: true,
                is_s32_bpill: self.is_s32_bpill,
            },
        );
        for p in &port_paths {
            if !found.iter().any(|n| n.port == *p) {
                if let Some(id) = usb_identity(p) {
                    self.rejected_ids.insert(id.clone());
                    tracing::info!(
                        "Ignoring {}: no RotorHazard node answered (device {})",
                        p,
                        id
                    );
                }
            }
        }
        self.adopt_nodes(state, found);
        if self.nodes.len() > self.lap_stats_supported.len() {
            // keep the vectors consistent even on partial discovery
            self.pad_state_vectors();
        }
        // grow the mock-seat state so the UI/heartbeat cover the new seats
        {
            let mut mock = state.mock.lock().unwrap();
            while mock.len() < self.nodes.len() {
                mock.push(MockNodeState::new());
            }
        }
        // grow the seat count so the UI shows the new seats
        state.set_node_count(self.nodes.len());
        crate::socket::broadcast(state, "node_data", crate::payloads::build_node_data_live(state));
    }

    /// Names of the serial ports currently used by nodes (RHInterface
    /// get_serial_port_names).
    pub fn get_serial_port_names(&self) -> Vec<String> {
        let mut ports: Vec<String> = Vec::new();
        for node in &self.nodes {
            if !ports.iter().any(|p| p == &node.port) {
                ports.push(node.port.clone());
            }
        }
        ports
    }

    /// Opens the given serial ports at runtime and returns the nodes found on
    /// them (RHInterface.add_serial_ports; server.py apply_serial_ports_change).
    pub fn add_serial_ports(
        &mut self,
        state: &SharedState,
        ports: &[String],
    ) -> Vec<Arc<SerialNode>> {
        if ports.is_empty() {
            return Vec::new();
        }
        let found = serial::discover_runtime_nodes(ports, None);
        self.adopt_nodes(state, found)
    }

    /// Adopts discovered nodes into the interface: state vectors, profile
    /// frequency and enter/exit levels (shared by hotplug_scan and
    /// add_serial_ports).
    fn adopt_nodes(
        &mut self,
        state: &SharedState,
        found: Vec<SerialNode>,
    ) -> Vec<Arc<SerialNode>> {
        let mut adopted = Vec::new();
        for mut node in found {
            let idx = self.nodes.len();
            node.node_index = idx;
            if !self.port_names.iter().any(|p| p == &node.port) {
                self.port_names.push(node.port.clone());
            }
            tracing::info!(
                "Serial node {} at {} (API {}, fw {})",
                idx + 1,
                node.port,
                node.api_level,
                node.firmware_version
            );
            self.lap_stats_supported.push(node.api_level >= 13);
            self.last_rssi.push(0);
            self.last_crossing.push(false);
            self.last_peak.push(0);
            self.last_lap_id.push(-1);
            self.server_crossing_active.push(false);
            self.server_crossing_start.push(0.0);
            self.cur_enter_at.push(node.enter_at_level);
            self.cur_exit_at.push(node.exit_at_level);
            self.read_fail_streak.push(0);
            self.lap_check_pending.push(false);
            self.restore_pending.push(false);
            self.restored_count.push(0);
            self.history_gap_flag.push(false);
            self.history_gap_settle_time.push(None);
            self.last_read_ok_time.push(None);
            self.usb_ids.push(usb_identity(&node.port));
            let arc = Arc::new(node);
            // adopt the DB profile's frequency for the new seat
            let dbf = crate::db::with_db(state, |conn| {
                let pid = crate::db::current_profile_id(conn);
                crate::db::profile_frequencies(conn, pid)
                    .get(idx)
                    .map(|(_, _, f)| *f)
                    .unwrap_or(0)
            });
            // Always write the profile frequency: a freshly booted board
            // sits on its firmware's default channels, and the in-memory value
            // may already match the profile while the hardware does not.
            if dbf != 0 && !arc.set_frequency(dbf as u16) {
                tracing::warn!(
                    "Node {} failed register test applying its profile frequency; check RX SPI communications",
                    idx + 1
                );
            }
            let (enter, exit) = crate::autoadjust::node_levels(state, idx);
            let _ = arc.write_enter_at_level(enter as u16);
            let _ = arc.write_exit_at_level(exit as u16);
            self.nodes.push(arc.clone());
            adopted.push(arc);
        }
        adopted
    }

    /// Closes the given serial ports at runtime and returns the nodes removed
    /// with them (RHInterface.remove_serial_ports).
    pub fn remove_serial_ports(&mut self, ports: &[String]) -> Vec<Arc<SerialNode>> {
        let removed: Vec<usize> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| ports.contains(&node.port))
            .map(|(idx, _)| idx)
            .collect();
        let removed_nodes: Vec<Arc<SerialNode>> = removed
            .iter()
            .map(|&idx| self.nodes[idx].clone())
            .collect();
        for node in &removed_nodes {
            node.close_serial();
        }
        for &idx in removed.iter().rev() {
            self.nodes.remove(idx);
            self.remove_state_at(idx);
        }
        for port in ports {
            self.port_names.retain(|p| p != port);
        }
        self.reindex_nodes();
        removed_nodes
    }

    fn remove_state_at(&mut self, idx: usize) {
        fn drop_at<T>(v: &mut Vec<T>, idx: usize) {
            if idx < v.len() {
                v.remove(idx);
            }
        }
        drop_at(&mut self.lap_stats_supported, idx);
        drop_at(&mut self.last_rssi, idx);
        drop_at(&mut self.last_crossing, idx);
        drop_at(&mut self.last_peak, idx);
        drop_at(&mut self.last_lap_id, idx);
        drop_at(&mut self.server_crossing_active, idx);
        drop_at(&mut self.server_crossing_start, idx);
        drop_at(&mut self.cur_enter_at, idx);
        drop_at(&mut self.cur_exit_at, idx);
        drop_at(&mut self.read_fail_streak, idx);
        drop_at(&mut self.lap_check_pending, idx);
        drop_at(&mut self.restore_pending, idx);
        drop_at(&mut self.restored_count, idx);
        drop_at(&mut self.usb_ids, idx);
    }

    fn reindex_nodes(&mut self) {
        for (i, node) in self.nodes.iter_mut().enumerate() {
            if node.node_index != i {
                let mut copy = SerialNode::clone(node);
                copy.node_index = i;
                *node = Arc::new(copy);
            }
        }
    }

    fn pad_state_vectors(&mut self) {
        let n = self.nodes.len();
        let pad = |v: &mut Vec<i64>| while v.len() < n { v.push(0) };
        pad(&mut self.last_rssi);
        pad(&mut self.last_peak);
        while self.last_crossing.len() < n { self.last_crossing.push(false); }
        while self.lap_stats_supported.len() < n { self.lap_stats_supported.push(false); }
        while self.last_lap_id.len() < n { self.last_lap_id.push(-1); }
        while self.server_crossing_active.len() < n { self.server_crossing_active.push(false); }
        while self.server_crossing_start.len() < n { self.server_crossing_start.push(0.0); }
        while self.cur_enter_at.len() < n { self.cur_enter_at.push(0); }
        while self.cur_exit_at.len() < n { self.cur_exit_at.push(0); }
        while self.read_fail_streak.len() < n { self.read_fail_streak.push(0); }
        while self.lap_check_pending.len() < n { self.lap_check_pending.push(false); }
        while self.history_gap_flag.len() < n { self.history_gap_flag.push(false); }
        while self.history_gap_settle_time.len() < n { self.history_gap_settle_time.push(None); }
        while self.last_read_ok_time.len() < n { self.last_read_ok_time.push(None); }
    }

    /// Records a failed read pass and reopens the port after a sustained
    /// failure.  A reopen is attempted once per port per backoff window: the
    /// old code reopened for every seat, i.e. eight opens back-to-back, which
    /// kept a booting C5 in a reset loop (88 opens in four minutes on the
    /// bench).  Settings are restored only after the node answers a revision
    /// read (_check_restore_node_settings in Python).
    fn handle_read_failure(&mut self, idx: usize, node: &SerialNode) {
        if idx >= self.read_fail_streak.len() {
            return;
        }
        if crate::url_port::is_url_port(&node.port) {
            // a network port is closed and reopened by SerialNode itself
            // (serial_node._url_port_silent / _url_port_reopen) with its own
            // retry backoff; only the history gap is tracked here
            return;
        }
        // serial_node.handle_port_error: a read error marks the port lost
        // (rh_reopen_pending) until it is reopened
        node.set_reopen_pending(true);
        self.read_fail_streak[idx] += 1;
        if self.read_fail_streak[idx] < REOPEN_AFTER_FAILS {
            return;
        }
        let now = monotonic();
        let last = self.port_reopen_at.get(&node.port).copied().unwrap_or(0.0);
        let backoff = self
            .port_reopen_backoff
            .get(&node.port)
            .copied()
            .unwrap_or(3.0);
        if now - last < backoff {
            return;
        }
        self.port_reopen_at.insert(node.port.clone(), now);
        self.port_reopen_backoff
            .insert(node.port.clone(), (backoff * 2.0).min(30.0));
        // one reopen per port per window, not one per seat
        for (i, other) in self.nodes.iter().enumerate() {
            if other.port == node.port {
                self.read_fail_streak[i] = 0;
            }
        }
        info!(
            "Node {} read failures; attempting port reopen at {}",
            idx + 1,
            node.port
        );
        // A replug can move the board to a different COM number.  Rebind the
        // seats to the port that now carries the same USB device identity.
        if let Some(id) = self.usb_ids.get(idx).cloned().flatten() {
            if let Some(new_port) = port_for_identity(&id) {
                if new_port != node.port {
                    info!("Device {} reappeared at {}; rebinding seats", id, new_port);
                    self.rebind_port(&node.port, &new_port);
                }
            }
        }
        let current = self
            .nodes
            .get(idx)
            .cloned()
            .unwrap_or_else(|| std::sync::Arc::new(node.clone()));
        if current.reopen() {
            // A reboot resets every seat on the board, not just the one whose
            // read failed: mark them all so each restores its own profile
            // frequency (Python's rh_reopen_count is shared the same way).
            for (i, other) in self.nodes.iter().enumerate() {
                if other.port == current.port {
                    self.read_fail_streak[i] = 0;
                    self.lap_check_pending[i] = true;
                    self.restore_pending[i] = true;
                }
            }
            info!(
                "Node {} port reopened at {}; waiting for the board to answer before restoring settings",
                idx + 1,
                current.port
            );
        }
    }

    /// Points every seat on `old_port` at `new_port` (a replug changed the
    /// COM name).  The seats share one serial handle, so one reopen covers
    /// the whole board.
    fn rebind_port(&mut self, old_port: &str, new_port: &str) {
        for slot in self.nodes.iter_mut() {
            if slot.port == old_port {
                let mut copy = SerialNode::clone(slot);
                copy.port = new_port.to_string();
                *slot = std::sync::Arc::new(copy);
            }
        }
        for name in self.port_names.iter_mut() {
            if name == old_port {
                *name = new_port.to_string();
            }
        }
        if let Some(last) = self.port_reopen_at.remove(old_port) {
            self.port_reopen_at.insert(new_port.to_string(), last);
        }
        if let Some(backoff) = self.port_reopen_backoff.remove(old_port) {
            self.port_reopen_backoff.insert(new_port.to_string(), backoff);
        }
    }

    /// Adds an RSSI history entry at one end of a time with no data from the
    /// node (BaseHardwareInterface.add_history_gap_entry), so that the history
    /// does not join the readings on either side of it.
    fn add_history_gap_entry_with_rssi(
        &self,
        state: &SharedState,
        idx: usize,
        rssi: i64,
        entry_time: f64,
    ) {
        let race_status = state.race.lock().unwrap().race_status;
        if race_status == RACE_STATUS_DONE {
            return;
        }
        let mut mock = state.mock.lock().unwrap();
        if let Some(m) = mock.get_mut(idx) {
            if m.history_times.is_empty() || entry_time > *m.history_times.last().unwrap() {
                m.history_values.push(rssi);
                m.history_times.push(entry_time);
            }
        }
    }

    /// The gap entry uses the node's current RSSI (node.current_rssi).
    fn add_history_gap_entry(&self, state: &SharedState, idx: usize, entry_time: f64) {
        let rssi = state
            .mock
            .lock()
            .unwrap()
            .get(idx)
            .map(|m| m.current_rssi)
            .unwrap_or(0);
        self.add_history_gap_entry_with_rssi(state, idx, rssi, entry_time);
    }

    #[allow(clippy::too_many_arguments)]
    fn process_lap_stats(
        &mut self,
        state: &SharedState,
        idx: usize,
        node: &SerialNode,
        stats: crate::serial::LapStats,
        racing: bool,
        race_status: i64,
        now: f64,
    ) {
        self.read_fail_streak[idx] = 0;
        // a successful read clears the lost-port state (the port answers)
        node.set_reopen_pending(false);
        if idx < self.last_read_ok_time.len() {
            self.last_read_ok_time[idx] = Some(now);
        }

        // node restarted while the port was down: resync the lap counter
        // without recording a pass (rh_lap_check_pending in Python)
        if self.lap_check_pending[idx] {
            self.lap_check_pending[idx] = false;
            if self.last_lap_id[idx] != -1 && stats.lap_id < self.last_lap_id[idx] {
                self.last_lap_id[idx] = -1;
            }
        }

        self.last_rssi[idx] = stats.rssi_val;
        let cross = stats.crossing_flag.unwrap_or(false);
        if cross != self.last_crossing[idx] {
            // crossing status changed: LED gate enter/exit events
            let event = if cross { "crossingEnter" } else { "crossingExit" };
            state
                .led_manager
                .trigger_with_state(state, event, &json!({"node_index": idx}));
            let args = json!({
                "node_index": idx,
                "pilot_id": state.race.lock().unwrap().node_pilots.get(idx).copied().flatten(),
            });
            state.actions_engine.do_actions(state, event, &args);
            crate::socket::emit_plugin_event(state, event, &args);
        }
        self.last_crossing[idx] = cross;

        // new lap detected: register it (process_updates in
        // BaseHardwareInterface.py); the first read only
        // syncs the lap counter, it does not record a pass
        if stats.lap_id != self.last_lap_id[idx] {
            let prev_lap_id = self.last_lap_id[idx];
            self.last_lap_id[idx] = stats.lap_id;
            if prev_lap_id != -1 && racing {
                // lap timestamp is node-relative: now minus ms_val
                let lap_time = now - (stats.ms_val as f64 / 1000.0);
                race_ops::register_lap_at(state, idx, lap_time.max(0.0));
            }
        }

        let mut mock = state.mock.lock().unwrap();
        if let Some(m) = mock.get_mut(idx) {
            m.current_rssi = stats.rssi_val;
            m.crossing_flag = cross;
            m.node_peak_rssi = stats.node_peak_rssi;
            m.node_nadir_rssi = stats.node_nadir_rssi;
            m.pass_peak_rssi = stats.pass_peak_rssi;
            m.pass_nadir_rssi = stats.pass_nadir_rssi;
            m.loop_time = stats.loop_time.max(1);
            m.debug_pass_count += 1;
            // peak/nadir history events feed the calibration engine
            // (api < 18 nodes report no history; DONE races record none)
            if node.api_level >= 18 && race_status != RACE_STATUS_DONE {
                m.history_add_pn(
                    now,
                    stats.pn_peak_rssi,
                    stats.pn_peak_first_ms,
                    stats.pn_peak_last_ms,
                    stats.pn_nadir_rssi,
                    stats.pn_nadir_first_ms,
                    stats.pn_nadir_last_ms,
                );
            }
            if race_status == RACE_STATUS_READY {
                m.prune_history(now);
            }
        }
        drop(mock);

        // BaseHardwareInterface.process_history: after the node settings were
        // restored, end the history gap once the settle time has passed
        if self.history_gap_flag.get(idx).copied().unwrap_or(false) {
            if let Some(settle_time) = self.history_gap_settle_time.get(idx).copied().flatten() {
                if race_status != RACE_STATUS_DONE && now >= settle_time {
                    self.history_gap_flag[idx] = false;
                    let rssi = stats.rssi_val;
                    self.add_history_gap_entry_with_rssi(state, idx, rssi, now);
                }
            }
        }
    }

    fn poll_simple_node(
        &mut self,
        state: &SharedState,
        idx: usize,
        node: &SerialNode,
        racing: bool,
        now: f64,
    ) {
        let was_crossing = self.server_crossing_active[idx];

        let peak_read = node.read_block(serial::READ_NODE_RSSI_PEAK, 1);
        let peak = match peak_read {
            Some(d) => d[0] as i64,
            None => {
                self.handle_read_failure(idx, node);
                return;
            }
        };
        self.read_fail_streak[idx] = 0;
        // a successful read clears the lost-port state (the port answers)
        node.set_reopen_pending(false);
        if idx < self.last_read_ok_time.len() {
            self.last_read_ok_time[idx] = Some(now);
        }

        let enter_at = self.cur_enter_at.get(idx).copied().unwrap_or(node.enter_at_level);
        let exit_at = self.cur_exit_at.get(idx).copied().unwrap_or(node.exit_at_level);

        // crossing state machine:
        // - start: peak rises above enter_at
        // - end: peak drops below exit_at
        if !was_crossing && peak > enter_at {
            self.server_crossing_active[idx] = true;
            self.server_crossing_start[idx] = now;
            self.last_crossing[idx] = true;
            state
                .led_manager
                .trigger_with_state(state, "crossingEnter", &json!({"node_index": idx}));
        } else if was_crossing && peak < exit_at {
            self.server_crossing_active[idx] = false;
            self.last_crossing[idx] = false;
            if racing {
                race_ops::register_lap_at(state, idx, now);
            }
            state
                .led_manager
                .trigger_with_state(state, "crossingExit", &json!({"node_index": idx}));
        }

        let rssi = if self.server_crossing_active[idx] {
            peak
        } else {
            peak.min(enter_at)
        };
        self.last_rssi[idx] = rssi;
        self.last_peak[idx] = peak;

        {
            let mut mock = state.mock.lock().unwrap();
            if let Some(m) = mock.get_mut(idx) {
                m.current_rssi = rssi;
                m.crossing_flag = self.server_crossing_active[idx];
                m.node_peak_rssi = peak.max(m.node_peak_rssi);
                m.pass_peak_rssi = if self.server_crossing_active[idx] { peak } else { m.pass_peak_rssi };
                m.pass_nadir_rssi = if !self.server_crossing_active[idx] { rssi } else { m.pass_nadir_rssi };
            }
        }
    }
}


#[cfg(test)]
mod lost_port_tests {
    use super::*;

    fn iface_with_nodes(nodes: Vec<SerialNode>) -> HardwareInterface {
        let n = nodes.len();
        let mut hw = HardwareInterface::new(&["/dev/ttyTEST".to_string()], false);
        hw.lap_stats_supported = vec![true; n];
        hw.last_rssi = vec![0; n];
        hw.last_crossing = vec![false; n];
        hw.last_peak = vec![0; n];
        hw.last_lap_id = vec![-1; n];
        hw.server_crossing_active = vec![false; n];
        hw.server_crossing_start = vec![0.0; n];
        hw.cur_enter_at = vec![0; n];
        hw.cur_exit_at = vec![0; n];
        hw.read_fail_streak = vec![0; n];
        hw.lap_check_pending = vec![false; n];
        hw.restore_pending = vec![false; n];
        hw.restored_count = vec![0; n];
        hw.nodes = nodes.into_iter().map(Arc::new).collect();
        hw
    }

    #[test]
    fn seat_list_format_matches_python() {
        // get_port_seats_str: two seats are listed individually, three or
        // more consecutive seats collapse to a range
        assert_eq!(port_seats_str(&[]), "");
        assert_eq!(port_seats_str(&[1]), " (seat 1)");
        assert_eq!(port_seats_str(&[1, 2]), " (seats 1, 2)");
        assert_eq!(port_seats_str(&[1, 3]), " (seats 1, 3)");
        assert_eq!(port_seats_str(&[1, 2, 4]), " (seats 1, 2, 4)");
        assert_eq!(port_seats_str(&[1, 2, 3]), " (seats 1-3)");
        assert_eq!(port_seats_str(&[1, 2, 3, 4, 5, 6, 7, 8]), " (seats 1-8)");
        assert_eq!(port_seats_str(&[2, 3, 4]), " (seats 2-4)");
        // unsorted input is sorted first (Python sorted(...))
        assert_eq!(port_seats_str(&[3, 1]), " (seats 1, 3)");
    }

    #[test]
    fn lost_port_lifecycle() {
        let node = SerialNode::test_node("/dev/ttyA", 36);
        let mut hw = iface_with_nodes(vec![node.clone()]);
        assert!(hw.is_port_restored("/dev/ttyA"));
        assert!(hw.is_port_restored("/dev/not-a-node-port"));
        assert_eq!(hw.get_port_seats_str("/dev/ttyA"), " (seat 1)");
        assert_eq!(hw.get_port_seats_str("/dev/not-a-node-port"), "");
        assert_eq!(hw.get_open_serial_ports().get("/dev/ttyA"), Some(&true));

        // healthy port: no warning
        let check = hw.check_lost_serial_ports(100.0);
        assert!(!check.changed);
        assert!(check.messages.is_empty());

        // a read failure marks the port lost (rh_reopen_pending)
        hw.handle_read_failure(0, &node);
        assert!(node.reopen_pending());
        assert!(!hw.is_port_restored("/dev/ttyA"));
        assert_eq!(hw.get_open_serial_ports().get("/dev/ttyA"), Some(&false));

        // under LOST_PORT_WARN_SECS: no warning, lost_ports not set yet
        let check = hw.check_lost_serial_ports(101.0);
        assert!(!check.changed);
        assert!(check.messages.is_empty());
        assert!(hw.lost_ports.is_empty());

        // after LOST_PORT_WARN_SECS: one warning, RSSI zeroing set
        let check = hw.check_lost_serial_ports(104.0);
        assert!(check.changed);
        assert_eq!(
            check.messages,
            vec!["Lost connection to node port '/dev/ttyA' (seat 1); it may need to be reconnected"]
        );
        assert!(hw.lost_ports.contains("/dev/ttyA"));
        // repeated checks do not repeat the warning
        let check = hw.check_lost_serial_ports(105.0);
        assert!(!check.changed);
        assert!(check.messages.is_empty());

        // reopened: pending cleared, reopen_count bumped, but settings not yet
        // restored -> not restored yet and no reconnected message
        node.set_reopen_pending(false);
        node.set_test_reopen_count(1);
        let check = hw.check_lost_serial_ports(106.0);
        assert!(!check.changed);
        assert!(check.messages.is_empty());
        assert!(!hw.is_port_restored("/dev/ttyA"));
        assert!(hw.lost_ports.contains("/dev/ttyA"));

        // settings restored (rh_restored_count = reopen_count): the port is
        // restored and the reconnected message is emitted
        hw.restored_count[0] = 1;
        assert!(hw.is_port_restored("/dev/ttyA"));
        let check = hw.check_lost_serial_ports(107.0);
        assert!(check.changed);
        assert_eq!(check.messages, vec!["Node port '/dev/ttyA' reconnected"]);
        assert_eq!(check.reconnected_ports, vec!["/dev/ttyA".to_string()]);
        assert!(hw.lost_ports.is_empty());
        assert!(hw.lost_times.is_empty());
    }

    #[test]
    fn removed_port_is_not_reported_as_reconnected() {
        let node = SerialNode::test_node("/dev/ttyA", 36);
        let mut hw = iface_with_nodes(vec![node.clone()]);
        node.set_reopen_pending(true);
        hw.check_lost_serial_ports(100.0);
        let check = hw.check_lost_serial_ports(103.0);
        assert!(check.changed);
        assert!(hw.lost_ports.contains("/dev/ttyA"));

        // the port no longer has any nodes (removed from configuration)
        hw.nodes.clear();
        let check = hw.check_lost_serial_ports(104.0);
        assert!(check.changed);
        assert!(
            check.messages.is_empty(),
            "a removed port has no reconnected message"
        );
        assert!(check.reconnected_ports.is_empty());
        assert!(hw.lost_ports.is_empty());
    }

    #[test]
    fn read_failure_sets_reopen_pending_and_keeps_lost_until_reopen() {
        let node = SerialNode::test_node("/dev/rh-no-such-port", 36);
        let mut hw = iface_with_nodes(vec![node.clone()]);
        for _ in 0..REOPEN_AFTER_FAILS {
            hw.handle_read_failure(0, &node);
        }
        // the reopen attempt failed: still lost, no reopen_count bump
        assert!(node.reopen_pending());
        assert_eq!(node.reopen_count(), 0);
        assert!(!hw.is_port_restored("/dev/rh-no-such-port"));
    }

    #[test]
    fn is_port_restored_checks_seats_on_the_port() {
        // seats on one multi-node port share the serial state (Arcs)
        let a = SerialNode::test_node("/dev/ttyA", 36);
        let b = a.clone();
        let mut hw = iface_with_nodes(vec![a.clone(), b.clone()]);
        b.set_reopen_pending(true);
        assert!(a.reopen_pending(), "pending is shared by the seats");
        assert!(!hw.is_port_restored("/dev/ttyA"));

        // reopened and one seat's settings restored: the port counts as
        // restored (Python: any(...))
        a.set_reopen_pending(false);
        a.set_test_reopen_count(1);
        hw.restored_count[0] = 1;
        assert!(hw.is_port_restored("/dev/ttyA"));
        assert_eq!(hw.get_port_seats_str("/dev/ttyA"), " (seats 1, 2)");
    }
}
