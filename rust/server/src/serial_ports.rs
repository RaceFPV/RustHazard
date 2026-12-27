//! Serial-port discovery for the "List Ports" popups and the firmware-update
//! flow (util/SerialPortInfo.py + esp32flasher.py's port helpers).
//!
//! Ports are never opened here: opening a port toggles DTR on many
//! USB-serial adapters, which resets Arduino-based nodes.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Espressif's USB vendor id (native USB of an ESP32 chip)
pub const ESPRESSIF_USB_VID: u16 = 0x303A;
/// an ESP32 without firmware keeps restarting, so its USB port comes and goes
const RECENT_ESPRESSIF_SECS: f64 = 30.0;
/// time to keep checking for a port that is expected but missing
const PORT_RECHECK_SECS: f64 = 2.0;
const PORT_RECHECK_INTERVAL_SECS: f64 = 0.2;

fn recent_espressif_ports() -> &'static Mutex<HashMap<String, Instant>> {
    static RECENT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    RECENT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// SerialPortInfo._norm_key: a key for comparing port names (resolves
/// symlinks on POSIX, upper-cases Windows names).
pub fn norm_key(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    if crate::url_port::is_url_port(path) {
        // network port: compared as given (not a file path)
        return path.to_lowercase();
    }
    if cfg!(windows) {
        let mut p = path.to_uppercase();
        if let Some(rest) = p.strip_prefix("\\\\.\\") {
            p = rest.to_string();
        }
        p
    } else {
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string())
    }
}

/// One serial port visible to the server process (a pyserial ListPortInfo).
#[derive(Clone, Debug, Default)]
pub struct PortInfo {
    pub device: String,
    pub description: Option<String>,
    pub hwid: Option<String>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub location: Option<String>,
}

/// The serial ports visible to the server process (pyserial's list_ports.comports()).
/// None when enumeration is unavailable.
pub fn comports() -> Option<Vec<PortInfo>> {
    let ports = serialport::available_ports().ok()?;
    let now = Instant::now();
    let mut out = Vec::new();
    for p in ports {
        let mut info = PortInfo {
            device: p.port_name.clone(),
            ..Default::default()
        };
        if let serialport::SerialPortType::UsbPort(usb) = &p.port_type {
            info.vid = Some(usb.vid);
            info.pid = Some(usb.pid);
            info.serial_number = usb.serial_number.clone();
            info.manufacturer = usb.manufacturer.clone();
            info.product = usb.product.clone();
            info.description = usb.product.clone().or_else(|| usb.manufacturer.clone());
            let mut hwid = format!("USB VID:PID={:04X}:{:04X}", usb.vid, usb.pid);
            if let Some(sn) = &usb.serial_number {
                if !sn.is_empty() {
                    hwid.push_str(&format!(" SER={}", sn));
                }
            }
            info.hwid = Some(hwid);
            if usb.vid == ESPRESSIF_USB_VID {
                recent_espressif_ports()
                    .lock()
                    .unwrap()
                    .insert(norm_key(&p.port_name), now);
            }
        }
        out.push(info);
    }
    Some(out)
}

fn comports_with_recheck() -> Option<Vec<PortInfo>> {
    let port_infos = comports()?;
    let mut found: HashMap<String, PortInfo> = port_infos
        .iter()
        .map(|p| (norm_key(&p.device), p.clone()))
        .collect();
    let deadline = Instant::now() + Duration::from_secs_f64(PORT_RECHECK_SECS);
    loop {
        let now = Instant::now();
        let recent = recent_espressif_ports().lock().unwrap().clone();
        let missing = recent.iter().any(|(key, seen)| {
            now.duration_since(*seen).as_secs_f64() < RECENT_ESPRESSIF_SECS
                && !found.contains_key(key)
        });
        if !missing || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
        for p in comports().unwrap_or_default() {
            found.entry(norm_key(&p.device)).or_insert(p);
        }
    }
    let mut list: Vec<PortInfo> = found.into_values().collect();
    list.sort_by(|a, b| a.device.cmp(&b.device));
    Some(list)
}

/// Returns True if the device name is an on-board UART name: /dev/ttyS* or /dev/ttyAMA*
/// on Linux, cu.* on macOS.
fn is_host_uart_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    if let Some(rest) = name.strip_prefix("ttyAMA") {
        return digits(rest);
    }
    if let Some(rest) = name.strip_prefix("ttyS") {
        return digits(rest);
    }
    false
}

#[allow(dead_code)]
fn is_onboard_uart_name(name: &str) -> bool {
    if is_host_uart_name(name) {
        return true;
    }
    if let Some(rest) = name.strip_prefix("serial") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    false
}

/// esp32flasher.is_host_uart_port: True if the serial port is an on-board
/// (host) UART such as /dev/serial0 on a Raspberry Pi.
pub fn is_host_uart_port(port: &str) -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return false;
    }
    let port = port.trim();
    if port.is_empty() {
        return false;
    }
    let resolved = std::fs::canonicalize(port).unwrap_or_else(|_| std::path::PathBuf::from(port));
    let name = resolved
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    is_host_uart_name(&name)
}

/// is_onboard_uart_port: True if the serial port is an on-board UART by
/// name (so it does not need to be present).
pub fn is_onboard_uart_port(port: &str) -> bool {
    let port = port.trim();
    let resolved = std::fs::canonicalize(port).unwrap_or_else(|_| std::path::PathBuf::from(port));
    let name = Path::new(port)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rname = resolved
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    is_onboard_uart_name(&name) || is_onboard_uart_name(&rname)
}

/// Returns True if the given device is a Linux on-board UART device node
/// (/dev/ttySN) with no hardware behind it (its sysfs 'type' is 0).
fn is_absent_linux_uart(device: &str) -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return false;
    }
    let name = Path::new(device)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_host_uart_name(&name) || name.starts_with("ttyAMA") {
        return false;
    }
    match std::fs::read_to_string(format!("/sys/class/tty/{}/type", name)) {
        Ok(t) => t.trim() == "0",
        Err(_) => false,
    }
}

fn port_present_now(port: &str) -> bool {
    if !cfg!(windows) {
        let p = port.trim();
        return !p.is_empty() && Path::new(p).exists();
    }
    match comports() {
        Some(ports) => {
            let key = norm_key(port);
            ports.iter().any(|p| norm_key(&p.device) == key)
        }
        None => false,
    }
}

/// Returns True if the given serial port currently exists (without opening it);
/// a missing port is checked again for up to 'wait_secs'.  A network port
/// ("socket://host:port"; not to be called while it is open) exists while a
/// node answers there.
pub fn port_present(port: &str, wait_secs: f64) -> bool {
    if crate::url_port::is_url_port(port) {
        return crate::url_port::url_port_answers(port);
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    loop {
        if port_present_now(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
    }
}

/// Returns True if the given serial port is the native USB port of an
/// Espressif chip (such as an ESP32-C5), without opening it.
pub fn is_espressif_usb_port(port: &str, wait_secs: f64) -> bool {
    if crate::url_port::is_url_port(port) {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    loop {
        let Some(port_infos) = comports() else {
            return false;
        };
        let key = norm_key(port);
        for info in &port_infos {
            if norm_key(&info.device) == key {
                return info.vid == Some(ESPRESSIF_USB_VID);
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs_f64(PORT_RECHECK_INTERVAL_SECS));
    }
}

/// Permission state of a serial port for the server process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessDenied {
    /// adding the user to a group would not give access
    Denied,
    /// adding the user to the group would give access
    AddToGroup { user: String, group: String },
}

#[cfg(unix)]
fn proc_status_numbers(key: &str) -> Vec<u32> {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
                .collect();
        }
    }
    Vec::new()
}

#[cfg(unix)]
fn my_fs_uid() -> Option<u32> {
    proc_status_numbers("Uid:").get(3).copied()
}

#[cfg(unix)]
fn my_group_ids() -> Vec<u32> {
    let mut groups = proc_status_numbers("Groups:");
    if let Some(egid) = proc_status_numbers("Gid:").get(1) {
        groups.push(*egid);
    }
    groups
}

#[cfg(unix)]
fn name_for_id(path: &str, want_id: u32) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 3 {
            continue;
        }
        if fields[2].trim() == want_id.to_string() {
            return Some(fields[0].to_string());
        }
    }
    None
}

/// The access check (mode bits) for a POSIX file, given the process identity.
#[cfg(unix)]
fn access_allows(euid: u32, groups: &[u32], file_uid: u32, file_gid: u32, mode: u32) -> bool {
    if euid == 0 {
        return true;
    }
    if file_uid == euid && (mode & 0o600) == 0o600 {
        return true;
    }
    if groups.contains(&file_gid) && (mode & 0o060) == 0o060 {
        return true;
    }
    (mode & 0o006) == 0o006
}

/// port_access_denied_info: None unless the given serial port exists and is
/// not readable and writable by the server process (POSIX only).
#[cfg(unix)]
pub fn port_access_denied_info(port: &str) -> Option<AccessDenied> {
    use std::os::unix::fs::MetadataExt;
    let port = port.trim();
    let meta = std::fs::metadata(port).ok()?;
    let euid = my_fs_uid().unwrap_or(0);
    let groups = my_group_ids();
    if access_allows(euid, &groups, meta.uid(), meta.gid(), meta.mode()) {
        return None;
    }
    let mode = meta.mode();
    let gid = meta.gid();
    if (mode & 0o060) == 0o060 && gid != 0 && !groups.contains(&gid) {
        if let (Some(user), Some(group)) = (
            name_for_id("/etc/passwd", euid),
            name_for_id("/etc/group", gid),
        ) {
            return Some(AccessDenied::AddToGroup { user, group });
        }
    }
    Some(AccessDenied::Denied)
}

#[cfg(not(unix))]
pub fn port_access_denied_info(_port: &str) -> Option<AccessDenied> {
    None
}

/// Returns {real_device_path: [alias, ...]} for serial-port symlinks (POSIX).
#[cfg(not(windows))]
fn collect_posix_aliases() -> HashMap<String, Vec<String>> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    let mut add = |link_path: &str| {
        let p = Path::new(link_path);
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if !meta.file_type().is_symlink() {
            return;
        }
        let Ok(target) = std::fs::canonicalize(p) else {
            return;
        };
        let name = target
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with("tty")
            || name.starts_with("cu.")
            || name.starts_with("rfcomm")
            || name.starts_with("serial")
        {
            let key = target.to_string_lossy().into_owned();
            let list = aliases.entry(key).or_default();
            if !list.iter().any(|a| a == link_path) {
                list.push(link_path.to_string());
            }
        }
    };
    for dir in ["/dev/serial/by-id", "/dev/serial/by-path"] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut names: Vec<String> = rd
                .flatten()
                .map(|e| e.path().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for n in names {
                add(&n);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir("/dev") {
        let mut paths: Vec<String> = rd
            .flatten()
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        paths.sort();
        for p in paths {
            add(&p);
        }
    }
    aliases
}

/// list_serial_ports: a dict describing the serial ports available to this
/// process: pyserial (bool), ports (list), configured_missing (list).
/// 'open_ports' is {port: connected} for the ports in use; network ports
/// among them are not probed.
pub fn list_serial_ports(configured_ports: &[String], open_ports: &HashMap<String, bool>) -> Value {
    let configured: Vec<String> = configured_ports
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let configured_keys: HashMap<String, String> = configured
        .iter()
        .map(|p| (norm_key(p), p.clone()))
        .collect();
    let open_keys: HashMap<String, bool> = open_ports
        .iter()
        .map(|(p, connected)| (norm_key(p), *connected))
        .collect();

    let port_infos_opt = comports_with_recheck();
    let pyserial = port_infos_opt.is_some();
    let port_infos = port_infos_opt.unwrap_or_default();
    #[cfg(not(windows))]
    let aliases = collect_posix_aliases();
    #[cfg(windows)]
    let aliases: HashMap<String, Vec<String>> = HashMap::new();

    let mut ports: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let make_entry = |device: &str, pinfo: Option<&PortInfo>| -> (String, Value) {
        let key = norm_key(device);
        let alias_list: Vec<String> = aliases.get(&key).cloned().unwrap_or_default();
        let by_id: Vec<&String> = alias_list
            .iter()
            .filter(|a| a.starts_with("/dev/serial/by-id/"))
            .collect();
        let by_path: Vec<&String> = alias_list
            .iter()
            .filter(|a| a.starts_with("/dev/serial/by-path/"))
            .collect();
        let serial_n: Vec<&String> = alias_list
            .iter()
            .filter(|a| {
                a.strip_prefix("/dev/serial")
                    .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                    .unwrap_or(false)
            })
            .collect();
        let serial_number = pinfo.and_then(|p| p.serial_number.clone());
        let recommended = if !by_id.is_empty() && serial_number.is_some() {
            by_id[0].clone()
        } else if !by_path.is_empty() {
            by_path[0].clone()
        } else if !by_id.is_empty() {
            by_id[0].clone()
        } else if !serial_n.is_empty() {
            serial_n[0].clone()
        } else {
            device.to_string()
        };
        let entry = json!({
            "device": device,
            "aliases": alias_list,
            "description": pinfo.and_then(|p| p.description.clone()),
            "hwid": pinfo.and_then(|p| p.hwid.clone()),
            "manufacturer": pinfo.and_then(|p| p.manufacturer.clone()),
            "product": pinfo.and_then(|p| p.product.clone()),
            "serial_number": serial_number,
            "vid": pinfo.and_then(|p| p.vid).map(|v| format!("{:04X}", v)),
            "pid": pinfo.and_then(|p| p.pid).map(|v| format!("{:04X}", v)),
            "location": pinfo.and_then(|p| p.location.clone()),
            "recommended": recommended,
            "configured": configured_keys.get(&key).cloned(),
        });
        (key, entry)
    };

    for pinfo in &port_infos {
        let dev = pinfo.device.clone();
        if dev.is_empty() {
            continue;
        }
        let key = norm_key(&dev);
        if seen.contains(&key) {
            continue;
        }
        if is_absent_linux_uart(&dev) && !configured_keys.contains_key(&key) {
            continue;
        }
        let (key, entry) = make_entry(&dev, Some(pinfo));
        seen.insert(key);
        ports.push(entry);
    }

    // Linux: pyserial skips some on-board UARTs (e.g. /dev/ttyS0 behind
    // /dev/serial0 on Raspberry Pi); include any aliased tty device not yet listed
    if !cfg!(windows) {
        let mut targets: Vec<String> = aliases.keys().cloned().collect();
        targets.sort();
        for target in targets {
            if !seen.contains(&target) && Path::new(&target).exists() {
                let (key, entry) = make_entry(&target, None);
                seen.insert(key);
                ports.push(entry);
            }
        }
    }

    ports.sort_by(|a, b| {
        a["device"]
            .as_str()
            .unwrap_or("")
            .cmp(b["device"].as_str().unwrap_or(""))
    });

    // configured network ports, listed after the local ones (missing while no
    // node answers)
    for cfg in &configured {
        let cfg_key = norm_key(cfg);
        if crate::url_port::is_url_port(cfg) && !seen.contains(&cfg_key) {
            seen.insert(cfg_key.clone());
            let present = match open_keys.get(&cfg_key) {
                Some(connected) => *connected,
                None => crate::url_port::url_port_answers(cfg),
            };
            ports.push(json!({
                "device": cfg,
                "aliases": [],
                "description": if present { "Network node" } else { "Network node (not responding)" },
                "hwid": Value::Null,
                "manufacturer": Value::Null,
                "product": Value::Null,
                "serial_number": Value::Null,
                "vid": Value::Null,
                "pid": Value::Null,
                "location": Value::Null,
                "recommended": cfg,
                "configured": cfg,
            }));
        }
    }

    let configured_missing: Vec<String> = configured_keys
        .iter()
        .filter(|(key, _)| !seen.contains(*key))
        .map(|(_, port)| port.clone())
        .collect();

    json!({
        "pyserial": pyserial,
        "ports": ports,
        "configured_missing": configured_missing,
    })
}


// ---- runtime serial-port change flow ----
// Port of src/server/server.py: set_serial_ports_config,
// apply_serial_ports_change, update_missing_ports_message /
// set_missing_ports_message / check_missing_serial_ports,
// get_missing_serial_ports, apply_nodes_change (serial nodes part),
// addNodesMsgStr / noNodesFoundMsgStr, plus the on_set_config overlap
// re-basing used by the socket handler.

use crate::state::{SharedState, RACE_STATUS_READY};

/// Result of apply_serial_ports_change (server.py's returned dict; the
/// 'restart' flag is internal and the rest goes back through the socket ack).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SerialPortsResult {
    pub restart: bool,
    pub attempted: Vec<String>,
    pub failed: Vec<String>,
    pub restart_ports: Vec<String>,
    pub esp32_ports: Vec<String>,
    pub denied_msgs: Vec<String>,
    pub error: bool,
}

impl SerialPortsResult {
    /// The ack reply payload for set_config (server.py on_set_config).
    pub fn ack_reply(&self) -> Value {
        json!({
            "attempted": self.attempted,
            "failed": self.failed,
            "restart_ports": self.restart_ports,
            "esp32_ports": self.esp32_ports,
            "denied_msgs": self.denied_msgs,
            "error": self.error,
        })
    }
}

/// Re-bases a requested serial-port change on the ports configured while a
/// previous request was waiting (server.py on_set_config overlap handling).
/// Returns (old_ports, new_ports) to apply.
pub fn rebase_serial_ports_change(
    old_ports: &[String],
    current_ports: &[String],
    requested: &[String],
) -> (Vec<String>, Vec<String>) {
    if current_ports == old_ports {
        return (old_ports.to_vec(), requested.to_vec());
    }
    let removed: Vec<&String> = old_ports
        .iter()
        .filter(|p| !requested.contains(p))
        .collect();
    let mut value: Vec<String> = current_ports
        .iter()
        .filter(|p| !removed.contains(p))
        .cloned()
        .collect();
    for port in requested {
        if !old_ports.contains(port) && !current_ports.contains(port) {
            value.push(port.clone());
        }
    }
    (current_ports.to_vec(), value)
}

/// Ports in `added` that name the same device as a port that is already open
/// and not being removed (apply_serial_ports_change's _norm_key check).
pub fn duplicate_open_ports(added: &[String], open: &[String], removed: &[String]) -> Vec<String> {
    let open_keys: Vec<String> = open
        .iter()
        .filter(|p| !removed.contains(p))
        .map(|p| norm_key(p))
        .collect();
    added
        .iter()
        .filter(|p| open_keys.contains(&norm_key(p)))
        .cloned()
        .collect()
}

/// Splits the failed added ports into the permission-denied messages and the
/// ESP32-module ports (apply_serial_ports_change's last block). `denied_msgs`
/// is a list, one per denied port (getPortAccessDeniedMsg narrowing).
pub fn classify_failed_ports(
    failed_ports: &[String],
    denied_fn: impl Fn(&str) -> Option<String>,
    module_fn: impl Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    let mut denied_ports: Vec<String> = Vec::new();
    let mut denied_msgs: Vec<String> = Vec::new();
    for port in failed_ports {
        if let Some(msg) = denied_fn(port) {
            denied_ports.push(port.clone());
            denied_msgs.push(msg);
        }
    }
    let esp32_ports = failed_ports
        .iter()
        .filter(|p| !denied_ports.contains(p) && module_fn(p))
        .cloned()
        .collect();
    (denied_msgs, esp32_ports)
}

/// Filter behind get_missing_serial_ports: ports that are not open, are not
/// the on-board UART of an S32_BPill timer, and are not present.
pub fn missing_ports_filter(
    ports: &[String],
    open_ports: &[String],
    s32_flag: bool,
    port_present_fn: impl Fn(&str) -> bool,
    onboard_fn: impl Fn(&str) -> bool,
) -> Vec<String> {
    ports
        .iter()
        .filter(|port| {
            !open_ports.contains(port)
                && !((s32_flag && onboard_fn(port)) || port_present_fn(port))
        })
        .cloned()
        .collect()
}

/// "add nodes using the Select Nodes function" (addNodesMsgStr).
pub fn add_nodes_msg_str(state: &SharedState) -> String {
    format!(
        "{} <a href=\"#\" class=\"select-nodes-link\">{}</a> {}",
        state.translate("add nodes using the"),
        state.translate("Select Nodes"),
        state.translate("function"),
    )
}

/// "No receiver nodes found; add nodes using the Select Nodes function"
/// (noNodesFoundMsgStr).
pub fn no_nodes_found_msg_str(state: &SharedState) -> String {
    format!(
        "{}; {}",
        state.translate("No receiver nodes found"),
        add_nodes_msg_str(state)
    )
}

/// RHUtils.is_S32_BPill_board: FORCE_S32_BPILL_FLAG in config or an STM32
/// node board (the GPIO pin detection is not available in this port).
fn is_s32_bpill_board(state: &SharedState) -> bool {
    if let Some(v) = crate::db::get_config_value(state, "GENERAL", "FORCE_S32_BPILL_FLAG") {
        if v.as_bool() == Some(true)
            || v.as_str()
                .map(|s| s.eq_ignore_ascii_case("true") || s == "1")
                .unwrap_or(false)
        {
            return true;
        }
    }
    let hw = state.hardware.lock().unwrap();
    hw.as_ref()
        .map(|h| {
            h.nodes
                .iter()
                .any(|n| crate::scanner::is_s32_bpill_node(&n.firmware_proctype, n.feat_flags))
        })
        .unwrap_or(false)
}

/// get_missing_serial_ports: configured node ports that are missing, or have
/// no node and are not present (a network port is not supported here). The
/// lost-port warning set (check_lost_serial_ports.warned_ports) is not part
/// of the Rust port yet.
pub fn get_missing_serial_ports(
    state: &SharedState,
    ports: &[String],
    wait_secs: f64,
) -> Vec<String> {
    let s32_flag = is_s32_bpill_board(state);
    let (open_ports, lost_ports) = {
        let hw = state.hardware.lock().unwrap();
        match hw.as_ref() {
            Some(h) => (h.get_serial_port_names(), h.lost_ports.clone()),
            None => (Vec::new(), std::collections::HashSet::new()),
        }
    };
    let missing = missing_ports_filter(
        ports,
        &open_ports,
        s32_flag,
        |port| port_present(port, wait_secs),
        is_onboard_uart_port,
    );
    // ports already warned about as lost count as missing
    // (check_lost_serial_ports.warned_ports)
    ports
        .iter()
        .filter(|port| lost_ports.contains(*port) || missing.contains(port))
        .cloned()
        .collect()
}

/// set_missing_ports_message: sets or clears the missing-port UI message
/// (with the 'Select Nodes' link if there are no nodes).
pub fn set_missing_ports_message(state: &SharedState, missing_ports: &[String]) {
    if !missing_ports.is_empty() {
        let mut msg_str = if missing_ports.len() == 1 {
            state.translate("Port {0} cannot be accessed and may need to be reconnected")
        } else {
            state.translate("Ports {0} cannot be accessed and may need to be reconnected")
        };
        msg_str = msg_str.replace("{0}", &missing_ports.join(", "));
        if state.node_count() == 0 {
            msg_str.push_str(", ");
            msg_str.push_str(&state.translate("or you may"));
            msg_str.push(' ');
            msg_str.push_str(&add_nodes_msg_str(state));
        }
        state.set_ui_message("node-port", &msg_str, Some("Warning"), Some("missing"));
    } else {
        state.clear_ui_message("node-port");
    }
}

/// check_missing_serial_ports: logs and shows a warning for the configured
/// node ports that are missing at startup; returns the missing ports.
pub fn check_missing_serial_ports(state: &SharedState, ports: &[String]) -> Vec<String> {
    let missing_ports =
        get_missing_serial_ports(state, ports, crate::fwupd::ESP32_PORT_WAIT_SECS);
    for port in &missing_ports {
        tracing::warn!(
            "Node port '{}' cannot be accessed and may need to be reconnected",
            port
        );
    }
    set_missing_ports_message(state, &missing_ports);
    missing_ports
}

/// update_missing_ports_message: updates the missing-port UI message (if
/// shown, or if 'set_flag') after the ports change.
pub fn update_missing_ports_message(state: &SharedState, ports: &[String], set_flag: bool) {
    if !(set_flag || state.is_ui_message_set("node-port")) {
        return;
    }
    let missing_ports = get_missing_serial_ports(state, ports, 0.0);
    set_missing_ports_message(state, &missing_ports);
    if missing_ports.is_empty()
        && state.node_count() == 0
        && !state.is_ui_message_set("stm32")
    {
        state.set_ui_message(
            "node",
            &no_nodes_found_msg_str(state),
            Some("Warning"),
            Some("none"),
        );
    }
    crate::socket::broadcast(
        state,
        "update_server_messages",
        json!(state.ui_server_messages_str()),
    );
}

/// apply_nodes_change: brings the seat state, node count and UI messages in
/// line after nodes were added or removed at runtime (server.py
/// apply_nodes_change, serial-node part).
fn apply_nodes_change(
    state: &SharedState,
    removed_nodes: &[std::sync::Arc<crate::serial::SerialNode>],
    new_nodes: &[std::sync::Arc<crate::serial::SerialNode>],
    update_messages: &dyn Fn(&SharedState),
) {
    let new_count = state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|h| h.nodes.len())
        .unwrap_or(0);
    state.set_node_count(new_count);
    {
        let mut mock = state.mock.lock().unwrap();
        mock.resize_with(new_count, crate::state::MockNodeState::new);
    }
    {
        let mut scan = state.scan.lock().unwrap();
        scan.resize_with(new_count, crate::state::ScanState::default);
    }
    {
        let mut race = state.race.lock().unwrap();
        // init_race_state: the current laps are reset for the new seat set
        race.node_laps = vec![Vec::new(); new_count];
        race.node_pilots = vec![None; new_count];
    }
    update_messages(state);
    if new_count > 0 {
        state.clear_ui_message("node");
    } else if !(state.is_ui_message_set("stm32") || state.is_ui_message_set("node-port")) {
        state.set_ui_message(
            "node",
            &no_nodes_found_msg_str(state),
            Some("Warning"),
            Some("none"),
        );
    }
    crate::socket::broadcast(
        state,
        "node_data",
        crate::payloads::build_node_data_live(state),
    );
    crate::socket::broadcast(
        state,
        "seat_data",
        crate::payloads::build_seat_data(state),
    );
    crate::socket::emit_plugin_event(
        state,
        "nodesChange",
        &json!({
            "num_nodes": new_count,
            "added": new_nodes.len(),
            "removed": removed_nodes.len(),
        }),
    );
}

/// apply_serial_ports_change: opens added and closes removed serial ports
/// without a server restart; returns a dict with 'restart' (True if a restart
/// is still needed), 'attempted' (added ports that were tried), 'failed'
/// (attempted ports that yielded no node), 'esp32_ports' (failed ports on
/// ESP32 modules) and 'denied_msgs' (failed ports the process cannot open).
pub fn apply_serial_ports_change(
    state: &SharedState,
    old_ports: &[String],
    new_ports: &[String],
) -> SerialPortsResult {
    let old_ports: Vec<String> = old_ports.to_vec();
    let new_ports: Vec<String> = new_ports.to_vec();
    let mut configured_ports = new_ports.clone();

    // Python's RHInterface object exists even when no port is configured;
    // create the hardware interface here when the first port is added.
    // (the S32_BPill flag is read before locking: is_s32_bpill_board takes
    // the hardware lock itself)
    let s32_flag = is_s32_bpill_board(state);
    {
        let mut guard = state.hardware.lock().unwrap();
        if guard.is_none() {
            if old_ports == new_ports {
                return SerialPortsResult::default(); // restart: false
            }
            *guard = Some(crate::hardware::HardwareInterface::new(&[], s32_flag));
        }
    }

    let (open_ports, removed_ports, added_ports, dup_ports) = {
        let guard = state.hardware.lock().unwrap();
        let hw = guard.as_ref().unwrap();
        let open_ports = hw.get_serial_port_names();
        let removed_ports: Vec<String> = old_ports
            .iter()
            .filter(|p| !new_ports.contains(p) && open_ports.contains(p))
            .cloned()
            .collect();
        let mut added_ports: Vec<String> = new_ports
            .iter()
            .filter(|p| !old_ports.contains(p) && !open_ports.contains(p))
            .cloned()
            .collect();
        // an added port naming the same device as an open port (e.g.
        // "/dev/serial0" for "/dev/ttyAMA0") is not opened
        let dup_ports = duplicate_open_ports(&added_ports, &open_ports, &removed_ports);
        if !dup_ports.is_empty() {
            tracing::warn!(
                "Serial port(s) {:?} not opened, as the same device is already in use",
                dup_ports
            );
            added_ports.retain(|p| !dup_ports.contains(p));
        }
        (open_ports, removed_ports, added_ports, dup_ports)
    };
    let _ = open_ports;

    if removed_ports.is_empty() && added_ports.is_empty() {
        update_missing_ports_message(state, &new_ports, false);
        return SerialPortsResult {
            restart: false,
            attempted: dup_ports.clone(),
            failed: dup_ports,
            ..Default::default()
        };
    }

    let race_status = state.race.lock().unwrap().race_status;
    if race_status != RACE_STATUS_READY {
        tracing::info!(
            "Race in progress or unsaved; serial port changes will be applied after restart"
        );
        return SerialPortsResult {
            restart: true,
            ..Default::default()
        };
    }

    // stop the band scanner on a port that is about to be opened
    state.scanner.release_ports(state, &added_ports);

    let (removed_nodes, new_nodes) = {
        let mut guard = state.hardware.lock().unwrap();
        let hw = guard.as_mut().unwrap();
        let removed_nodes = if removed_ports.is_empty() {
            Vec::new()
        } else {
            hw.remove_serial_ports(&removed_ports)
        };
        // the fwupd serial object is cleared when its port is removed
        // (RHInterface.remove_serial_ports)
        if let Some(port) = crate::fwupd::port_name(state) {
            if removed_ports
                .iter()
                .any(|p| norm_key(p) == norm_key(&port))
            {
                crate::fwupd::set_port(state, None);
            }
        }
        let new_nodes = if added_ports.is_empty() {
            Vec::new()
        } else {
            hw.add_serial_ports(state, &added_ports)
        };
        (removed_nodes, new_nodes)
    };

    let open_ports_now: Vec<String> = {
        let guard = state.hardware.lock().unwrap();
        guard
            .as_ref()
            .map(|h| h.get_serial_port_names())
            .unwrap_or_default()
    };
    // (an added port that yielded no node is not reported as missing)
    configured_ports = configured_ports
        .iter()
        .filter(|p| !added_ports.contains(p) || open_ports_now.contains(p))
        .cloned()
        .collect();
    update_missing_ports_message(state, &configured_ports, false);

    // a port opened as a node port is no longer selected for firmware update
    // (check_serial_ports_appeared's clearFwupdSelection call)
    if let Some(sel) = crate::fwupd::selection(state) {
        if added_ports
            .iter()
            .any(|p| norm_key(p) == norm_key(&sel.port))
            && open_ports_now.contains(&sel.port)
        {
            crate::fwupd::clear_selection(state);
        }
    }

    if !removed_nodes.is_empty() || !new_nodes.is_empty() {
        if !new_nodes.is_empty() {
            // clear the "unable to communicate with node processor" warning
            state.clear_ui_message("stm32");
        }
        apply_nodes_change(state, &removed_nodes, &new_nodes, &|s| {
            update_missing_ports_message(s, &configured_ports, false);
        });
        tracing::info!(
            "Serial ports changed (removed: {:?}, added: {:?}); {} node(s) removed, {} added, number of nodes now {}",
            removed_ports,
            added_ports,
            removed_nodes.len(),
            new_nodes.len(),
            state.node_count()
        );
        crate::socket::broadcast(state, "refresh_page", Value::Null);
    }
    // (the persistent check_serial_ports_appeared seen_present tracking of
    // failed ports is not ported)
    let failed_ports: Vec<String> = added_ports
        .iter()
        .filter(|p| !open_ports_now.contains(p))
        .cloned()
        .collect();
    let (denied_msgs, esp32_ports) = classify_failed_ports(
        &failed_ports,
        crate::fwupd::port_access_denied_msg,
        crate::fwupd::is_module_port,
    );
    for msg in &denied_msgs {
        tracing::warn!("{}", msg);
    }

    let mut attempted = added_ports.clone();
    attempted.extend(dup_ports.iter().cloned());
    let mut failed = failed_ports;
    failed.extend(dup_ports.iter().cloned());
    SerialPortsResult {
        restart: false,
        attempted,
        failed,
        restart_ports: Vec::new(),
        esp32_ports,
        denied_msgs,
        error: false,
    }
}

/// set_serial_ports_config: applies and saves the serial ports in 'new_ports';
/// returns the result of apply_serial_ports_change (an added port that
/// yielded no node is not put in the configuration).
pub fn set_serial_ports_config(
    state: &SharedState,
    old_serial_ports: &[String],
    new_ports: &[String],
) -> SerialPortsResult {
    let result = apply_serial_ports_change(state, old_serial_ports, new_ports);
    let mut saved: Vec<String> = new_ports.to_vec();
    if !result.failed.is_empty() {
        saved.retain(|p| !result.failed.contains(p));
    }
    crate::fwupd::set_configured_serial_ports(state, &saved);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_key_trims_and_resolves() {
        assert_eq!(norm_key(""), "");
        assert_eq!(norm_key("   "), "");
        assert!(!norm_key(" /dev/definitely-absent-port ").is_empty());
        if cfg!(windows) {
            assert_eq!(norm_key("com5"), "COM5");
            assert_eq!(norm_key("\\\\.\\COM7"), "COM7");
        }
    }

    #[test]
    fn uart_names() {
        assert!(is_host_uart_name("ttyAMA0"));
        assert!(is_host_uart_name("ttyS0"));
        assert!(is_host_uart_name("ttyS12"));
        assert!(!is_host_uart_name("ttyUSB0"));
        assert!(!is_host_uart_name("ttyS"));
        assert!(!is_host_uart_name("ttyS0x"));
        assert!(is_onboard_uart_name("serial0"));
        assert!(is_onboard_uart_name("ttyAMA0"));
        assert!(!is_onboard_uart_name("serial"));
        assert!(!is_onboard_uart_name("serialx"));
        assert!(is_onboard_uart_port("/dev/serial0") || !cfg!(windows));
        assert!(is_host_uart_port("/dev/ttyAMA0") || cfg!(windows) || cfg!(target_os = "macos"));
    }

    #[test]
    fn list_has_expected_shape() {
        let configured = vec!["/dev/rh-not-a-port".to_string(), "".to_string()];
        let out = list_serial_ports(&configured, &HashMap::new());
        assert!(out["pyserial"].is_boolean(), "{}", out);
        assert!(out["ports"].is_array(), "{}", out);
        assert_eq!(out["configured_missing"], json!(["/dev/rh-not-a-port"]));
        for port in out["ports"].as_array().unwrap() {
            for key in [
                "device",
                "aliases",
                "description",
                "hwid",
                "manufacturer",
                "product",
                "serial_number",
                "vid",
                "pid",
                "location",
                "recommended",
                "configured",
            ] {
                assert!(port.get(key).is_some(), "port entry missing {}: {}", key, port);
            }
            assert!(port["aliases"].is_array());
        }
    }

    #[cfg(unix)]
    #[test]
    fn access_check_uses_mode_bits() {
        // root can do anything
        assert!(access_allows(0, &[], 1000, 20, 0o660));
        // owner rw
        assert!(access_allows(1000, &[1000], 1000, 20, 0o660));
        assert!(!access_allows(1001, &[1001], 1000, 20, 0o600));
        // group rw
        assert!(access_allows(1001, &[20], 1000, 20, 0o660));
        assert!(!access_allows(1001, &[30], 1000, 20, 0o660));
        // other rw
        assert!(access_allows(1001, &[30], 1000, 20, 0o666));
        assert!(!access_allows(1001, &[30], 1000, 20, 0o644));
    }

    #[cfg(unix)]
    #[test]
    fn name_for_id_reads_passwd_style_files() {
        let dir = std::env::temp_dir().join(format!("rh_sp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("passwd");
        std::fs::write(&path, "root:x:0:0:root:/root:/bin/sh\ndialout:x:20:\n").unwrap();
        assert_eq!(name_for_id(path.to_str().unwrap(), 20), Some("dialout".to_string()));
        assert_eq!(name_for_id(path.to_str().unwrap(), 999), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn espressif_usb_port_is_false_for_a_missing_port() {
        assert!(!is_espressif_usb_port("/dev/rh-no-such-port", 0.0));
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn url_port_key_is_compared_lowercased() {
        assert_eq!(
            norm_key(" Socket://Gate1.local:2217 "),
            "socket://gate1.local:2217"
        );
    }

    #[test]
    fn network_ports_are_listed_and_probed() {
        use crate::url_port::fake_node::FakeNode;
        let fake = FakeNode::start(1);
        let url = format!("socket://127.0.0.1:{}", fake.port());
        assert!(!is_espressif_usb_port(&url, 0.0));
        assert!(port_present(&url, 0.0));
        let out = list_serial_ports(&[url.clone()], &HashMap::new());
        assert_eq!(out["configured_missing"], json!([]));
        let entry = out["ports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["device"] == json!(url))
            .unwrap_or_else(|| panic!("network port not listed: {}", out));
        assert_eq!(entry["description"], "Network node");
        assert_eq!(entry["recommended"], json!(url));
        assert_eq!(entry["configured"], json!(url));
        assert!(entry["aliases"].as_array().unwrap().is_empty());

        // an open network port is not probed (open_ports decides)
        let dead_url = format!("socket://127.0.0.1:{}", free_port());
        let open: HashMap<String, bool> =
            [(dead_url.clone(), false)].into_iter().collect();
        let out = list_serial_ports(&[url.clone(), dead_url.clone()], &open);
        let entry = out["ports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["device"] == json!(dead_url))
            .unwrap();
        assert_eq!(entry["description"], "Network node (not responding)");

        // not answering: a node that is gone is listed as not responding
        let url_dead = format!("socket://127.0.0.1:{}", free_port());
        assert!(!port_present(&url_dead, 0.0));
        let out = list_serial_ports(&[url_dead.clone()], &HashMap::new());
        assert_eq!(out["configured_missing"], json!([]));
        let entry = out["ports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["device"] == json!(url_dead))
            .unwrap();
        assert_eq!(entry["description"], "Network node (not responding)");
    }
}

#[cfg(test)]
mod port_change_tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn rebase_rebases_overlapping_serial_port_changes() {
        // the four cases of src/tests/test_server.py::test_overlapping_serial_port_changes
        // (configured ports, request while the other request is in flight -> new state)
        // two adds via Select Nodes
        assert_eq!(
            rebase_serial_ports_change(&s(&[]), &s(&["COM5"]), &s(&["COM6"])),
            (s(&["COM5"]), s(&["COM5", "COM6"]))
        );
        // via Advanced Settings
        assert_eq!(
            rebase_serial_ports_change(
                &s(&["COM4"]),
                &s(&["COM4", "COM5"]),
                &s(&["COM4", "COM6"])
            ),
            (s(&["COM4", "COM5"]), s(&["COM4", "COM5", "COM6"]))
        );
        // add, then remove another
        assert_eq!(
            rebase_serial_ports_change(&s(&["COM4"]), &s(&["COM4", "COM5"]), &s(&[])),
            (s(&["COM4", "COM5"]), s(&["COM5"]))
        );
        // the new port is appended after the ports already configured
        assert_eq!(
            rebase_serial_ports_change(
                &s(&["COM4"]),
                &s(&["COM5", "COM4"]),
                &s(&["COM6", "COM4"])
            ),
            (s(&["COM5", "COM4"]), s(&["COM5", "COM4", "COM6"]))
        );
        // no overlapping change: the request is used as-is
        assert_eq!(
            rebase_serial_ports_change(&s(&["COM4"]), &s(&["COM4"]), &s(&["COM4", "COM5"])),
            (s(&["COM4"]), s(&["COM4", "COM5"]))
        );
    }

    #[test]
    fn duplicate_open_ports_match_by_norm_key() {
        let added = s(&["/dev/rh-dup", "/dev/rh-new"]);
        let open = s(&["/dev/rh-dup", "/dev/rh-other"]);
        assert_eq!(
            duplicate_open_ports(&added, &open, &[]),
            s(&["/dev/rh-dup"])
        );
        // a port that is being removed is not open for this comparison
        assert!(duplicate_open_ports(&added, &open, &s(&["/dev/rh-dup"])).is_empty());
        assert!(duplicate_open_ports(&s(&["/dev/rh-new"]), &open, &[]).is_empty());
        // added ports that equal a kept port still match by the normalised
        // key; the caller's port string is returned as given
        assert_eq!(
            duplicate_open_ports(&s(&[" /dev/rh-dup "]), &open, &[]),
            s(&[" /dev/rh-dup "])
        );
    }

    #[test]
    fn denied_failed_ports_are_listed_without_esp32_candidates() {
        let failed = s(&["/dev/denied", "/dev/esp32", "/dev/plain"]);
        let denied = |port: &str| -> Option<String> {
            if port == "/dev/denied" {
                Some("Permission denied for serial port /dev/denied".to_string())
            } else {
                None
            }
        };
        let is_module = |port: &str| port == "/dev/esp32";
        let (denied_msgs, esp32_ports) = classify_failed_ports(&failed, denied, is_module);
        assert_eq!(
            denied_msgs,
            vec!["Permission denied for serial port /dev/denied".to_string()]
        );
        assert_eq!(esp32_ports, vec!["/dev/esp32".to_string()]);
        // no denial: an empty message list and no ESP32 module port
        let (denied_msgs, esp32_ports) =
            classify_failed_ports(&failed, |_| None, |_| false);
        assert!(denied_msgs.is_empty());
        assert!(esp32_ports.is_empty());
    }

    #[test]
    fn missing_ports_filter_uses_open_ports_and_s32_onboard_uart() {
        let ports = s(&["/dev/rh-open", "/dev/rh-missing", "/dev/serial0"]);
        let open = s(&["/dev/rh-open"]);
        let onboard = |p: &str| p == "/dev/serial0";
        // off an S32_BPill both unopened ports are missing
        assert_eq!(
            missing_ports_filter(&ports, &open, false, |_| false, onboard),
            s(&["/dev/rh-missing", "/dev/serial0"])
        );
        // the on-board UART of an S32_BPill is not reported missing
        assert_eq!(
            missing_ports_filter(&ports, &open, true, |_| false, onboard),
            s(&["/dev/rh-missing"])
        );
        // present ports are never missing
        assert!(missing_ports_filter(&ports, &open, false, |_| true, onboard).is_empty());
    }
}
