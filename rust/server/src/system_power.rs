//! System shutdown/reboot — port of util/system_power.py.
//!
//! Detects whether this machine can shut down or reboot (and how), and returns
//! the command that does it. The settings page shows or hides the shutdown and
//! reboot buttons based on GENERAL.SHOW_SHUTDOWN_BUTTONS; when that is unset,
//! the presence of a Raspberry Pi or of a working Linux power-off method
//! decides.

use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

use crate::state::SharedState;

pub const CHECK_TIMEOUT_SECS: f64 = 5.0;

pub const METHOD_SYSTEMCTL: &str = "systemctl"; // permission via system login service
pub const METHOD_SUDO: &str = "sudo"; // permission via 'sudo' without password
pub const METHOD_NONE: &str = "none"; // no permission detected

/// The Linux power-off check result (None until it has been run).
static LINUX_METHOD: OnceLock<&'static str> = OnceLock::new();

fn is_windows() -> bool {
    cfg!(windows)
}

fn is_linux() -> bool {
    cfg!(target_os = "linux")
}

/// Python `subprocess.run(...)`: the stdout when the command exits 0, ignored
/// otherwise. The probe is bounded by CHECK_TIMEOUT_SECS.
fn run_check(args: &[&str]) -> Option<String> {
    let program = args.first()?.to_string();
    let rest: Vec<String> = args[1..].iter().map(|s| s.to_string()).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let output = Command::new(&program)
            .args(&rest)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let _ = tx.send(output.ok().map(|o| (o.status.success(), o.stdout)));
    });
    match rx.recv_timeout(Duration::from_secs_f64(CHECK_TIMEOUT_SECS)) {
        Ok(Some((true, stdout))) => Some(String::from_utf8_lossy(&stdout).to_string()),
        _ => None,
    }
}

/// True if systemd's login service lets this server power off and reboot.
fn is_login_service_allowed(func_name: &str) -> bool {
    let reply = run_check(&[
        "busctl",
        "--system",
        "call",
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        func_name,
    ]);
    matches!(reply.as_deref().map(str::trim), Some("s \"yes\""))
}

/// The way this Linux host can power off/reboot: systemctl, sudo, or none.
pub fn get_linux_method() -> &'static str {
    LINUX_METHOD.get_or_init(|| {
        if is_login_service_allowed("CanPowerOff") && is_login_service_allowed("CanReboot") {
            METHOD_SYSTEMCTL
        } else if run_check(&["sudo", "-k", "-n", "shutdown", "--help"]).is_some() {
            METHOD_SUDO
        } else {
            METHOD_NONE
        }
    })
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// GENERAL.SHOW_SHUTDOWN_BUTTONS as a bool, or None when it was not set.
fn show_shutdown_option(state: &SharedState) -> Option<bool> {
    match crate::db::get_config_value(state, "GENERAL", "SHOW_SHUTDOWN_BUTTONS") {
        Some(value) if !value.is_null() => Some(json_truthy(&value)),
        _ => None,
    }
}

/// True when the settings page should offer the shutdown/reboot buttons
/// (is_buttons_shown in util/system_power.py).
pub fn is_buttons_shown(state: &SharedState) -> bool {
    if let Some(shown) = show_shutdown_option(state) {
        return shown;
    }
    if crate::fwupd::is_raspberry_pi() {
        return true;
    }
    is_linux() && get_linux_method() != METHOD_NONE
}

/// The system command that shuts down (or reboots) this host, or None when
/// shut down/reboot is not available here (util/system_power.get_command).
pub fn get_command(state: &SharedState, reboot: bool) -> Option<String> {
    // The hardware shutdown button (used on a Raspberry Pi) works regardless of
    // the SHOW_SHUTDOWN_BUTTONS option.
    if crate::fwupd::is_raspberry_pi() {
        return Some(if reboot {
            "sudo reboot now".to_string()
        } else {
            "sudo shutdown now".to_string()
        });
    }
    if !is_buttons_shown(state) {
        return None;
    }
    if is_windows() {
        Some(if reboot {
            "shutdown /r /t 10".to_string()
        } else {
            "shutdown /s /t 10".to_string()
        })
    } else if is_linux() {
        if get_linux_method() == METHOD_SYSTEMCTL {
            Some(if reboot {
                "systemctl reboot".to_string()
            } else {
                "systemctl poweroff".to_string()
            })
        } else {
            Some(if reboot {
                "sudo -n shutdown -r now".to_string()
            } else {
                "sudo -n shutdown now".to_string()
            })
        }
    } else {
        None
    }
}

/// Runs the system command produced by `get_command` (the `os.system` call).
pub fn execute(command: &str) {
    let mut parts = command.split_whitespace();
    let Some(program) = parts.next() else { return };
    let args: Vec<&str> = parts.collect();
    if let Err(err) = Command::new(program).args(&args).status() {
        tracing::warn!("Failed to execute system command '{}': {}", command, err);
    }
}
