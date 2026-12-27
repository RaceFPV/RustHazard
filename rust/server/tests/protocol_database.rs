//! Database backup download/restore/delete socket handlers (server.py
//! on_backup_database / on_download_database / on_restore_database /
//! on_delete_database_file), including the plain-file-name validation.
//!
//! Mirrors test_database_backup_and_list in
//! src/tests/protocol/test_protocol_lifecycle.py and adds download, restore
//! and delete coverage.

mod common;

use base64::Engine;
use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(20);

/// Waits for the plugin-bridge event (rhapi_event) for `event`; skips other
/// plugin events emitted along the way.
fn wait_for_plugin_event(client: &SocketClient, event: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let payload = client.wait_for(
            "rhapi_event",
            deadline.saturating_duration_since(Instant::now()),
        );
        if payload["event"].as_str() == Some(event) {
            return;
        }
    }
}

fn decode_file_data(payload: &Value) -> Vec<u8> {
    let data = payload
        .get("file_data")
        .and_then(|v| v.as_str())
        .expect("database_bkp_done.file_data");
    let cleaned: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .expect("database_bkp_done.file_data must be base64")
}

fn new_pilot(client: &SocketClient) -> i64 {
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["pilot_data"]}),
        "pilot_data",
        T,
    );
    let prev_max = resp["pilots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["pilot_id"].as_i64())
        .max()
        .unwrap_or(0);
    client.wait_for_new_id(
        "add_pilot",
        &json!(null),
        "pilot_data",
        "pilot_id",
        "pilots",
        prev_max,
        T,
    )
}

fn pilot_ids(client: &SocketClient) -> Vec<i64> {
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["pilot_data"]}),
        "pilot_data",
        T,
    );
    resp["pilots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["pilot_id"].as_i64())
        .collect()
}

#[test]
fn test_database_backup_download_list_delete() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    // backup_database -> database_bkp_done (base64 payload) + backups_list.
    client.emit("backup_database", &json!(null));
    let (bkp_done, backups) = client.wait_for_both("database_bkp_done", "backups_list", T);
    let file_name = bkp_done["file_name"]
        .as_str()
        .expect("database_bkp_done.file_name")
        .to_string();
    assert!(
        file_name.ends_with(".db"),
        "unexpected backup name: {}",
        file_name
    );
    let bytes = decode_file_data(&bkp_done);
    assert!(!bytes.is_empty(), "backup payload was empty");
    let path = server.data_dir.join("db_bkp").join(&file_name);
    assert!(path.is_file(), "backup file {} was not written", path.display());
    assert_eq!(
        bytes,
        std::fs::read(&path).expect("read backup file"),
        "database_bkp_done.file_data must match the backup file bytes"
    );
    let listed = backups["backup_files"]
        .as_array()
        .expect("backups_list.backup_files is an array");
    assert!(
        listed.iter().any(|name| name == &json!(file_name)),
        "backups_list after backup did not mention {}: {}",
        file_name,
        backups
    );
    wait_for_plugin_event(&client, "databaseBackup", T);

    // list_backups and the load_data 'backups_list' load show the file too.
    let resp = client.emit_and_wait("list_backups", &json!(null), "backups_list", T);
    let names = resp["backup_files"]
        .as_array()
        .expect("backups_list.backup_files is an array");
    assert!(
        names.iter().any(|name| name == &json!(file_name)),
        "list_backups did not include {}: {}",
        file_name,
        resp
    );
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["backups_list"]}),
        "backups_list",
        T,
    );
    let names = resp["backup_files"]
        .as_array()
        .expect("backups_list.backup_files is an array");
    assert!(
        names.iter().any(|name| name == &json!(file_name)),
        "load_data backups_list did not include {}: {}",
        file_name,
        resp
    );

    // download_database -> database_bkp_done with the same bytes.
    let downloaded = client.emit_and_wait(
        "download_database",
        &json!({"event_file": file_name}),
        "database_bkp_done",
        T,
    );
    assert_eq!(downloaded["file_name"], file_name);
    assert_eq!(
        decode_file_data(&downloaded),
        bytes,
        "download_database payload must match the file bytes"
    );

    // delete_database -> database_delete_done + backups_list without the file.
    client.drain();
    client.emit("delete_database", &json!({"backup_file": file_name}));
    let (deleted, refreshed) = client.wait_for_both("database_delete_done", "backups_list", T);
    assert_eq!(deleted["file_name"], file_name);
    assert!(
        !path.exists(),
        "backup file {} was not deleted",
        path.display()
    );
    let names = refreshed["backup_files"]
        .as_array()
        .expect("backups_list.backup_files is an array");
    assert!(
        !names.iter().any(|name| name == &json!(file_name)),
        "deleted backup {} still listed: {}",
        file_name,
        refreshed
    );
    wait_for_plugin_event(&client, "databaseDeleteBackup", T);

    client.disconnect();
    server.stop();
}

#[test]
fn test_restore_database_replaces_live_data() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    // A separate reader for the broadcast plugin event: wait_for() on the
    // main client would consume events queued before database_restore_done.
    let mut observer = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();
    observer.drain();

    let pilot_before = new_pilot(&client);
    client.drain();

    // Take a backup containing pilot_before.
    client.emit("backup_database", &json!(null));
    let (bkp_done, _) = client.wait_for_both("database_bkp_done", "backups_list", T);
    let file_name = bkp_done["file_name"]
        .as_str()
        .expect("database_bkp_done.file_name")
        .to_string();

    // Add a second pilot after the backup.
    let pilot_after = new_pilot(&client);
    assert_ne!(pilot_before, pilot_after);
    let ids = pilot_ids(&client);
    assert!(ids.contains(&pilot_before));
    assert!(ids.contains(&pilot_after));

    // Restore the backup: the live database returns to the backup state.
    client.drain();
    client.emit("restore_database", &json!({"backup_file": file_name}));
    client.wait_for("database_restore_done", T);
    wait_for_plugin_event(&observer, "databaseRestore", T);

    let ids = pilot_ids(&client);
    assert!(
        ids.contains(&pilot_before),
        "pilot {} from the backup should still exist after restore: {:?}",
        pilot_before,
        ids
    );
    assert!(
        !ids.contains(&pilot_after),
        "pilot {} was added after the backup and must be gone after restore: {:?}",
        pilot_after,
        ids
    );
    assert!(
        server.data_dir.join("db_bkp").join(&file_name).is_file(),
        "restore must not remove the backup file"
    );

    // Server remains healthy after the restore.
    let resp = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["race_status"]}),
        "race_status",
        T,
    );
    assert!(
        resp.get("race_status").is_some(),
        "race_status after restore: {}",
        resp
    );

    client.disconnect();
    observer.disconnect();
    server.stop();
}

#[test]
fn test_restore_and_delete_reject_non_plain_file_names() {
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(300));
    client.drain();

    let live_db = server.data_dir.join("database.db");
    let before = std::fs::read(&live_db).expect("read live database");

    // A traversal name must never reach the live database.
    client.emit("delete_database", &json!({"backup_file": "../database.db"}));
    client.emit("restore_database", &json!({"backup_file": "../database.db"}));
    client.emit("download_database", &json!({"event_file": "../database.db"}));

    // The failed restore reports a priority message to the requester.
    let msg = client.wait_for("priority_message", T);
    assert!(
        msg["message"]
            .as_str()
            .unwrap_or("")
            .contains("Database recovery failed"),
        "unexpected restore failure message: {}",
        msg
    );

    // Give the other handlers a moment to run their (bounded) checks.
    std::thread::sleep(Duration::from_millis(300));
    assert!(live_db.is_file(), "live database must not be deleted");
    assert_eq!(
        std::fs::read(&live_db).expect("read live database again"),
        before,
        "live database must not be replaced by a traversal name"
    );
    assert!(
        !client.has_event("database_delete_done"),
        "delete_database must not emit database_delete_done for a traversal name"
    );
    assert!(
        !client.has_event("database_bkp_done"),
        "download_database must not emit database_bkp_done for a traversal name"
    );

    client.disconnect();
    server.stop();
}
