//! Character LED handler (rh_led_handler_character): discovery/config
//! gating, effect selection and the socket effect flow.
//!
//! led.rs registers the bundled plugin's effects (textLapNumber, textLapTime,
//! textPosition, scrollLapTime, textMessage, textRaceWin, textStaging, and
//! textLapGrid only for a panel with >= 16 rows), exposes them through the
//! `led_effects` / `led_effect_setup` load-data events and runs them through
//! `use_led_effect` and event assignments.

mod common;

use common::*;
use serde_json::json;
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(15);

fn led_config(rows: u64, count: u64) -> serde_json::Value {
    json!({
        "SECRETS": {"ADMIN_USERNAME": "", "ADMIN_PASSWORD": ""},
        "GENERAL": {"HTTP_PORT": 0, "DEBUG": false, "MOCK_NODE_SIGNAL": "0"},
        "LED": {
            "LED_COUNT": count,
            "LED_ROWS": rows,
            "PANEL_ROTATE": 0,
            "INVERTED_PANEL_ROWS": false,
            "ledBrightness": 32,
        },
    })
}

fn effect_names(payload: &serde_json::Value) -> Vec<String> {
    payload["effects"]
        .as_array()
        .expect("effects array")
        .iter()
        .filter_map(|e| e["name"].as_str().map(|s| s.to_string()))
        .collect()
}

#[test]
fn led_effects_include_character_effects_but_grid_only_on_a_panel() {
    let mut server = spawn_server_with_config(&led_config(8, 128));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    client.emit(
        "load_data",
        &json!({"load_types": ["led_effects"]}),
    );
    let payload = client.wait_for("led_effects", T);
    let names = effect_names(&payload);
    for expected in ["stripColorSolid", "stripColor2_1", "rainbowCycle"] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing {}: {:?}",
            expected,
            names
        );
    }
    // the character text effects are manual:False (not offered on the manual
    // list), and 8 rows is not a 16-row panel: discover() does not add
    // textLapGrid
    for not_manual in ["textLapNumber", "textMessage", "textLapGrid"] {
        assert!(!names.iter().any(|n| n == not_manual), "{} listed", not_manual);
    }

    // the character effects are registered for event wiring regardless
    client.emit(
        "load_data",
        &json!({"load_types": ["led_effect_setup"]}),
    );
    let setup = client.wait_for("led_effect_setup_data", T);
    let lap = setup["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "raceLapRecorded")
        .expect("raceLapRecorded event");
    let lap_names: Vec<String> = lap["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str().map(|s| s.to_string()))
        .collect();
    for expected in ["textLapNumber", "textLapTime", "scrollLapTime"] {
        assert!(
            lap_names.iter().any(|n| n == expected),
            "missing {} in raceLapRecorded: {:?}",
            expected,
            lap_names
        );
    }

    client.disconnect();
    server.stop();
}

#[test]
fn led_effect_setup_lists_character_effects_and_selection() {
    let mut server = spawn_server_with_config(&led_config(16, 512));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // on a panel with 16 rows the grid effect is registered and manual
    client.emit(
        "load_data",
        &json!({"load_types": ["led_effects"]}),
    );
    let payload = client.wait_for("led_effects", T);
    let names = effect_names(&payload);
    assert!(
        names.iter().any(|n| n == "textLapGrid"),
        "grid effect missing: {:?}",
        names
    );

    client.emit(
        "load_data",
        &json!({"load_types": ["led_effect_setup"]}),
    );
    let setup = client.wait_for("led_effect_setup_data", T);
    let events = setup["events"].as_array().expect("setup events");
    let stage = events
        .iter()
        .find(|e| e["event"] == "raceStage")
        .expect("raceStage event");
    assert!(
        stage["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "textStaging" && e["label"] == "* Text: Countdown"),
        "raceStage should recommend textStaging: {:?}",
        stage
    );
    // default assignment from init_LED_effects
    assert_eq!(stage["selected"], "stripColor2_1");
    let lap = events
        .iter()
        .find(|e| e["event"] == "raceLapRecorded")
        .expect("raceLapRecorded event");
    assert!(lap["effects"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == "textLapNumber"));

    // select a character effect for the lap event
    client.emit(
        "set_led_event_effect",
        &json!({"event": "raceLapRecorded", "effect": "textLapTime"}),
    );
    std::thread::sleep(Duration::from_millis(500));
    // persisted into LED.ledEffects (JSON string) and reflected in the setup
    let config: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(server.data_dir.join("config.json")).unwrap(),
    )
    .unwrap();
    let stored = config
        .pointer("/LED/ledEffects")
        .and_then(|v| v.as_str())
        .unwrap_or("{}");
    let map: serde_json::Value = serde_json::from_str(stored).unwrap();
    assert_eq!(map["raceLapRecorded"], "textLapTime");
    client.drain();
    client.emit(
        "load_data",
        &json!({"load_types": ["led_effect_setup"]}),
    );
    let setup = client.wait_for("led_effect_setup_data", T);
    let lap = setup["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "raceLapRecorded")
        .unwrap();
    assert_eq!(lap["selected"], "textLapTime");

    client.disconnect();
    server.stop();
}

#[test]
fn character_message_effect_renders_through_the_led_manager() {
    let mut server = spawn_server_with_config(&led_config(16, 256));
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    // select Text Scroll: Message on the standard message event, then send one
    client.emit(
        "set_led_event_effect",
        &json!({"event": "messageStandard", "effect": "textMessage"}),
    );
    std::thread::sleep(Duration::from_millis(300));
    client.emit(
        "broadcast_message",
        &json!({"message": "GO", "interrupt": false}),
    );
    let msg = client.wait_for("priority_message", T);
    assert_eq!(msg["message"], "GO");

    // trigger the same character effect directly with a red colour: the ANSI
    // strip backend writes the rendered pixels into the server log
    client.emit(
        "use_led_effect",
        &json!({
            "effect": "textMessage",
            "args": {"message": "HI"},
            "color": "#ff0000",
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_red = false;
    while Instant::now() < deadline {
        if server.log_tail().contains("\x1b[48;2;255;0;0m") {
            saw_red = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        saw_red,
        "character text effect did not render red pixels; log tail:\n{}",
        server.log_tail()
    );

    client.disconnect();
    server.stop();
}
