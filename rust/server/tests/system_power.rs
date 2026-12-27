//! System power buttons: GENERAL.SHOW_SHUTDOWN_BUTTONS (with the
//! RH_SHOW_SHUTDOWN_BUTTONS environment override) decides whether the settings
//! page offers the Shut Down / Reboot buttons, instead of the old "raspberry pi
//! only" rule (util/system_power.py + server.py render_settings).

mod common;

use common::*;
use serde_json::{json, Value};

fn config_with(show: Option<Value>) -> Value {
    let mut general = json!({
        "HTTP_PORT": 0,
        "DEBUG": false,
        "MOCK_NODE_SIGNAL": "0",
    });
    if let Some(value) = show {
        general["SHOW_SHUTDOWN_BUTTONS"] = value;
    }
    json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": general,
    })
}

fn page_body(server: &ServerHandle, path: &str) -> String {
    let mut resp = ureq::get(&format!("{}{}", server.base_url, path))
        .call()
        .expect("page request");
    resp.body_mut().read_to_string().unwrap_or_default()
}

fn has_shutdown_button(body: &str) -> bool {
    body.contains("data-mfp-src=\"#shutdown_confirm\"")
        && body.contains("data-mfp-src=\"#reboot_confirm\"")
}

#[test]
fn settings_page_shows_shutdown_buttons_when_enabled() {
    let mut server = spawn_server_with_config(&config_with(Some(json!(true))));
    let body = page_body(&server, "/settings");
    assert!(
        has_shutdown_button(&body),
        "SHOW_SHUTDOWN_BUTTONS=true must render the shut down / reboot buttons"
    );
    server.stop();
}

#[test]
fn settings_page_hides_shutdown_buttons_when_disabled() {
    let mut server = spawn_server_with_config(&config_with(Some(json!(false))));
    let body = page_body(&server, "/settings");
    assert!(
        !has_shutdown_button(&body),
        "SHOW_SHUTDOWN_BUTTONS=false must hide the shut down / reboot buttons"
    );
    server.stop();
}

#[test]
fn rh_show_shutdown_buttons_env_enables_the_option() {
    // No SHOW_SHUTDOWN_BUTTONS in config, env var asks for the buttons: the
    // server stores True at startup (server.py start()).
    let mut server = spawn_server_with_config_env(
        &config_with(None),
        &[("RH_SHOW_SHUTDOWN_BUTTONS", "1")],
    );
    let body = page_body(&server, "/settings");
    assert!(
        has_shutdown_button(&body),
        "RH_SHOW_SHUTDOWN_BUTTONS=1 must enable the shut down / reboot buttons"
    );
    server.stop();
}

#[test]
fn explicit_false_beats_rh_show_shutdown_buttons_env() {
    // The env override only applies when the config value is unset.
    let mut server = spawn_server_with_config_env(
        &config_with(Some(json!(false))),
        &[("RH_SHOW_SHUTDOWN_BUTTONS", "1")],
    );
    let body = page_body(&server, "/settings");
    assert!(
        !has_shutdown_button(&body),
        "an explicit false must win over RH_SHOW_SHUTDOWN_BUTTONS"
    );
    server.stop();
}

#[test]
fn advanced_settings_page_offers_show_shutdown_buttons_toggle() {
    let mut server = spawn_server_with_config(&config_with(Some(json!(true))));
    let body = page_body(&server, "/advanced-settings");
    assert!(
        body.contains("set-show-shutdown-buttons"),
        "advanced settings must offer the SHOW_SHUTDOWN_BUTTONS toggle"
    );
    assert!(
        body.contains("data-key=\"SHOW_SHUTDOWN_BUTTONS\""),
        "the toggle must be bound to the SHOW_SHUTDOWN_BUTTONS key"
    );
    server.stop();
}
