//! IMDTabler parity with upstream's src/tests/test_server.py::test_imdtabler
//! after the Python conversion of IMDTabler (cc2ad702): the table is computed
//! in-process (no Java jar), the `imdtabler_page` load emits the table for the
//! current profile, the heartbeat emits the rating after a frequency change,
//! and `imdtabler_update_freqs` builds a table from the typed list.

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(15);

fn set_freq(client: &SocketClient, node: usize, freq: i64) {
    client.emit("set_frequency", &json!({ "node": node, "frequency": freq }));
}

/// Waits for an `imdtabler_rating` broadcast matching `ok`, skipping earlier
/// ones (the heartbeat emits at its own boundary, so a partial profile's
/// rating can arrive first).
fn wait_for_rating(
    client: &SocketClient,
    mut ok: impl FnMut(&Value) -> bool,
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("no matching imdtabler_rating before the timeout");
        }
        let rating = client.wait_for("imdtabler_rating", remaining);
        if ok(&rating) {
            return rating;
        }
    }
}

#[test]
fn imdtabler_page_load_uses_the_profile_frequencies() {
    with_server(|_server, client, _observer| {
        // profile frequencies: 5658, 5695, 5760, 5800, 5880, 5917, 0, 5917
        // (the 0 is dropped and 5917 deduplicated by get_profile_freqs)
        for (node, freq) in [5658, 5695, 5760, 5800, 5880, 5917, 0, 5917]
            .iter()
            .enumerate()
        {
            set_freq(client, node, *freq);
        }
        std::thread::sleep(Duration::from_millis(200));
        client.drain();
        client.emit("load_data", &json!({ "load_types": ["imdtabler_page"] }));
        let resp = client.wait_for("imdtabler_data", T);
        assert_eq!(resp["freq_list"], "5658 5695 5760 5800 5880 5917");
        assert_eq!(resp["version_str"], "IMDTabler Version 1.4");
        let table = resp["table_data"].as_str().expect("table_data present");
        assert!(
            table.contains("IMD rating (100=best): 29<"),
            "unexpected table: {}",
            table
        );
    });
}

#[test]
fn imdtabler_rating_broadcast_after_frequency_change() {
    with_server(|_server, client, _observer| {
        for (node, freq) in [5658, 5695, 5760, 5800, 5880, 5917].iter().enumerate() {
            set_freq(client, node, *freq);
        }
        let rating = wait_for_rating(client, |r| r["imd_rating"] == "29", Duration::from_secs(25));
        assert_eq!(rating["imd_rating"], "29");

        // leave only two frequencies set -> the rating is null
        for node in 2..8 {
            set_freq(client, node, 0);
        }
        let rating = wait_for_rating(client, |r| r["imd_rating"].is_null(), Duration::from_secs(25));
        assert!(rating["imd_rating"].is_null());
    });
}

#[test]
fn imdtabler_update_freqs_builds_the_table_from_the_typed_list() {
    with_server(|_server, client, _observer| {
        client.emit("imdtabler_update_freqs", &json!({ "freq_list": "5800,5810 x 5830" }));
        let resp = client.wait_for("imdtabler_data", T);
        assert_eq!(resp["freq_list"], "5800 5810 5830");
        let table = resp["table_data"].as_str().expect("table_data present");
        assert!(
            table.contains("IMD rating (100=best): -43<"),
            "unexpected table: {}",
            table
        );
        assert!(resp["version_str"].is_null());
    });
}

#[test]
fn imdtabler_update_freqs_with_too_few_frequencies_emits_no_table() {
    with_server(|_server, client, _observer| {
        client.emit("imdtabler_update_freqs", &json!({ "freq_list": "5800,5810" }));
        let resp = client.wait_for("imdtabler_data", T);
        assert_eq!(resp["freq_list"], "5800 5810");
        assert!(resp["table_data"].is_null());
    });
}
