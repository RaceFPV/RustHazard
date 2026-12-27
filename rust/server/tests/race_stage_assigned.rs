//! Mirror staging honours an assigned start: the primary's
//! server_start_epoch_ms + this secondary's correction_ms is used while it is
//! still ahead (no staging tones, stage time clamped to it); a passed start is
//! ignored with a warning and this timer stages on its own. Upstream
//! RHRace.stage() / server.py on_cluster_event_trigger.

mod common;

use common::*;
use serde_json::json;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const T: Duration = Duration::from_secs(10);

fn epoch_ms_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
}

fn join_mirror(client: &SocketClient) {
    // wait for the server's reply so a loaded machine cannot reorder the
    // trigger before the mirror join is processed
    client.emit("join_cluster_ex", &json!({ "mode": "mirror" }));
    client.wait_for("join_cluster_response", T);
    client.drain();
}

fn trigger_stage(client: &SocketClient, server_start_epoch_ms: f64, correction_ms: f64) {
    client.emit(
        "cluster_event_trigger",
        &json!({
            "evt_name": "raceStage",
            "evt_args": json!({ "server_start_epoch_ms": server_start_epoch_ms }).to_string(),
            "correction_ms": correction_ms,
        }),
    );
}

fn wait_for_status(client: &SocketClient, status: i64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "race never reached status {}", status);
        let rs = client.wait_for("race_status", remaining);
        if rs["race_status"] == status {
            return;
        }
    }
}

#[test]
fn mirror_stage_uses_assigned_start_plus_clock_correction() {
    // start 4s ahead in the primary's clock; the secondary's correction says
    // its own clock is 2s ahead (correction_ms = -2000), so locally the start
    // is ~2s away: assigned_start_epoch = start_time_epoch_ms + correction_ms.
    with_server(|_server, client, _observer| {
        join_mirror(client);
        trigger_stage(client, epoch_ms_now() + 4000.0, -2000.0);
        wait_for_status(client, 3, T);
        let ready = client.wait_for("stage_ready", T);
        assert_eq!(
            ready["staging_tones"], 0,
            "assigned start must ring no staging tones: {}",
            ready
        );
        assert_eq!(
            ready["hide_stage_timer"], true,
            "stage timer hidden on assigned start: {}",
            ready
        );
        let local_start_epoch = ready["server_start_epoch_ms"].as_f64().unwrap_or(0.0);
        let delta = local_start_epoch - epoch_ms_now();
        assert!(
            delta > 800.0 && delta < 3200.0,
            "corrected local start should be ~2s ahead, got {} ms: {}",
            delta,
            ready
        );
        // the race really starts at the assigned instant
        wait_for_status(client, 1, Duration::from_secs(8));
    });
}

#[test]
fn passed_assigned_start_falls_back_to_own_staging() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();
    join_mirror(&client);
    trigger_stage(&client, epoch_ms_now() - 5000.0, -250.0);
    let rs = client.wait_for("race_status", T);
    assert_eq!(rs["race_status"], 3, "expected STAGING: {}", rs);
    let ready = client.wait_for("stage_ready", T);
    assert!(
        ready["staging_tones"].as_i64().unwrap_or(0) > 0,
        "fallback staging should ring the format's tones: {}",
        ready
    );
    let log = server.log_tail();
    assert!(
        log.contains("Assigned race start not used"),
        "missing passed-start warning:\n{}",
        log
    );
    assert!(
        log.contains("correction=-250 ms"),
        "warning lacks the correction value:\n{}",
        log
    );
    client.disconnect();
    server.stop();
}
