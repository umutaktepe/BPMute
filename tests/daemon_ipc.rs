mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use bpmute::config::{CliOverrides, ClockTime, LoadedConfig};
use bpmute::daemon::{DaemonHandle, DaemonOptions, VirtualClock};
use bpmute::ipc::IpcClient;
use bpmute::ipc::protocol::{MAX_FRAME_BYTES, PROTOCOL_VERSION};
use bpmute::paths::{MapEnv, ResolvedPaths};
use bpmute::storage::WearableDescriptor;
use chrono::{Local, TimeZone, Timelike, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

fn test_paths(temp: &TempDir) -> ResolvedPaths {
    ResolvedPaths {
        config_file: temp.path().join("cfg/bpmute/config.toml"),
        data_dir: temp.path().join("data/bpmute"),
        socket_path: temp.path().join("run/bpmute/daemon.sock"),
    }
}

async fn start_virtual_daemon(
    temp: &TempDir,
    start_utc: chrono::DateTime<Utc>,
) -> (DaemonHandle, ResolvedPaths) {
    let paths = test_paths(temp);
    let env = MapEnv::new();
    let cli = CliOverrides::default();
    let loaded = LoadedConfig::load(&paths.config_file, &env, &cli).unwrap();
    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));

    let handle = DaemonHandle::spawn(DaemonOptions::for_testing(
        paths.clone(),
        loaded,
        std::sync::Arc::new(env),
        clock,
    ))
    .await
    .expect("daemon should start");

    (handle, paths)
}

#[tokio::test(start_paused = true)]
async fn daemon_socket_permissions_ping_status_and_framing_guards() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, start_utc).await;

    let dir_mode = fs::metadata(paths.socket_path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = fs::metadata(&paths.socket_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);
    assert!(
        !paths.config_file.try_exists().unwrap(),
        "startup must not create config.toml"
    );

    // Stale/duplicate daemon guard: spawning on the same live socket must fail.
    let loaded =
        LoadedConfig::load(&paths.config_file, &MapEnv::new(), &CliOverrides::default()).unwrap();
    let dup = DaemonHandle::spawn(DaemonOptions::for_testing(
        paths.clone(),
        loaded,
        std::sync::Arc::new(MapEnv::new()),
        std::sync::Arc::new(VirtualClock::starting_at(start_utc)),
    ))
    .await;
    assert!(dup.is_err(), "cannot steal live daemon socket");

    // Raw NDJSON connection tests: UNSUPPORTED_VERSION, UNKNOWN_OP, INVALID_JSON, FRAME_TOO_LARGE.
    let stream = UnixStream::connect(&paths.socket_path).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Unsupported version -> UNSUPPORTED_VERSION and connection remains open.
    write_half
        .write_all(b"{\"v\":2,\"id\":7,\"op\":\"daemon.ping\",\"params\":{}}\n")
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["v"], PROTOCOL_VERSION);
    assert_eq!(resp["id"], 7);
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "UNSUPPORTED_VERSION");

    // Malformed JSON -> INVALID_JSON and connection remains open.
    line.clear();
    write_half.write_all(b"{not-json\n").await.unwrap();
    reader.read_line(&mut line).await.unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "INVALID_JSON");

    // Unknown op -> UNKNOWN_OP.
    line.clear();
    write_half
        .write_all(b"{\"v\":1,\"id\":9,\"op\":\"no.such.op\",\"params\":{}}\n")
        .await
        .unwrap();
    reader.read_line(&mut line).await.unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 9);
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "UNKNOWN_OP");

    // Valid ping still works on the same connection.
    line.clear();
    write_half
        .write_all(b"{\"v\":1,\"id\":10,\"op\":\"daemon.ping\",\"params\":{}}\n")
        .await
        .unwrap();
    reader.read_line(&mut line).await.unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 10);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["data"]["pong"], true);

    // Oversized line (> 1 MiB) -> FRAME_TOO_LARGE + connection close.
    let oversized = format!(
        "{{\"v\":1,\"id\":11,\"op\":\"daemon.ping\",\"params\":{{\"pad\":\"{}\"}}}}\n",
        "x".repeat(MAX_FRAME_BYTES + 64)
    );
    write_half.write_all(oversized.as_bytes()).await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "FRAME_TOO_LARGE");

    line.clear();
    let eof = reader.read_line(&mut line).await.unwrap();
    assert_eq!(eof, 0, "oversized frame should close connection");

    daemon.shutdown().await;
    assert!(
        !paths.socket_path.try_exists().unwrap(),
        "socket should be cleaned up"
    );
}

#[tokio::test(start_paused = true)]
async fn subscribe_snapshot_pause_until_morning_and_virtual_time_auto_resume() {
    let temp = TempDir::new().unwrap();
    let local_start = Local.with_ymd_and_hms(2026, 11, 19, 23, 30, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, local_start.with_timezone(&Utc)).await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // Subscribe and expect immediate Snapshot push event.
    let sub_resp = client.request("daemon.subscribe", json!({})).await.unwrap();
    assert_eq!(sub_resp["subscribed"], true);

    let snapshot = client.next_event().await.unwrap();
    assert_eq!(snapshot.v, 1);
    assert_eq!(snapshot.event, "Snapshot");
    assert_eq!(
        snapshot.data["server_now_ms"].as_i64(),
        Some(local_start.with_timezone(&Utc).timestamp_millis())
    );
    assert_eq!(snapshot.data["status"]["v"], 1);
    assert_eq!(snapshot.data["status"]["daemon_running"], true);
    assert_eq!(snapshot.data["status"]["armed"], true);
    assert_eq!(snapshot.data["status"]["paused"], false);

    // Pause for 15 minutes and verify virtual-time auto-resume emits StateChanged.
    let pause_resp = client
        .request(
            "monitor.pause",
            json!({ "mode": "duration", "duration_sec": 900 }),
        )
        .await
        .unwrap();
    assert_eq!(pause_resp["paused"], true);
    assert_eq!(pause_resp["armed"], false);

    let paused_ev = client.next_event().await.unwrap();
    assert_eq!(paused_ev.event, "StateChanged");
    assert_eq!(paused_ev.data["paused"], true);
    assert_eq!(paused_ev.data["armed"], false);

    // Advance virtual time 14m59s -> still paused.
    tokio::time::advance(Duration::from_secs(899)).await;
    tokio::task::yield_now().await;
    let status_mid = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(status_mid["paused"], true);

    // Advance past 15m -> auto-resumes!
    tokio::time::advance(Duration::from_secs(2)).await;
    let resumed_ev = client.next_event().await.unwrap();
    assert_eq!(resumed_ev.event, "StateChanged");
    assert_eq!(resumed_ev.data["paused"], false);
    assert_eq!(resumed_ev.data["armed"], true);

    // Pause until-morning without active-hours enabled anchors to 08:00 local.
    let morning_resp = client
        .request("monitor.pause", json!({ "mode": "until_morning" }))
        .await
        .unwrap();
    assert_eq!(morning_resp["paused"], true);
    let paused_until = morning_resp["paused_until"].as_str().unwrap();
    let parsed_until: chrono::DateTime<Local> = chrono::DateTime::parse_from_rfc3339(paused_until)
        .unwrap()
        .with_timezone(&Local);
    assert_eq!(parsed_until.hour(), 8);
    assert_eq!(parsed_until.minute(), 0);
    let _ = client.next_event().await.unwrap(); // StateChanged

    // Enable active_hours with end = "06:30" via config.update, then pause until-morning -> 06:30.
    client
        .request(
            "config.update",
            json!({
                "schedule": {
                    "active_hours_enabled": true,
                    "start": "22:00",
                    "end": "06:30"
                }
            }),
        )
        .await
        .unwrap();
    let cfg_ev = client.next_event().await.unwrap();
    assert_eq!(cfg_ev.event, "ConfigUpdated");

    let custom_morning = client
        .request("monitor.pause", json!({ "mode": "until_morning" }))
        .await
        .unwrap();
    let custom_until: chrono::DateTime<Local> =
        chrono::DateTime::parse_from_rfc3339(custom_morning["paused_until"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local);
    assert_eq!(custom_until.hour(), 6);
    assert_eq!(custom_until.minute(), 30);

    // Drain StateChanged, then manual resume & dry_run toggle.
    let _ = client.next_event().await.unwrap();
    client.request("monitor.resume", json!({})).await.unwrap();
    let res_ev = client.next_event().await.unwrap();
    assert_eq!(res_ev.event, "StateChanged");
    assert_eq!(res_ev.data["paused"], false);

    client
        .request("monitor.set_dry_run", json!({ "dry_run": true }))
        .await
        .unwrap();
    let dry_ev = client.next_event().await.unwrap();
    assert_eq!(dry_ev.event, "StateChanged");
    assert_eq!(dry_ev.data["dry_run"], true);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn pause_until_morning_uses_configured_end_when_active_hours_disabled_and_keeps_active_timer()
{
    let temp = TempDir::new().unwrap();
    let local_start = Local.with_ymd_and_hms(2026, 11, 22, 4, 0, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, local_start.with_timezone(&Utc)).await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // Configure end = "12:00" with active_hours_enabled = false.
    client
        .request(
            "config.update",
            json!({
                "schedule": {
                    "active_hours_enabled": false,
                    "start": "23:00",
                    "end": "12:00"
                }
            }),
        )
        .await
        .unwrap();

    // UntilMorning must use configured schedule.end ("12:00") even when Active Hours is disabled.
    let pause_resp = client
        .request("monitor.pause", json!({ "mode": "until_morning" }))
        .await
        .unwrap();
    let paused_until: chrono::DateTime<Local> =
        chrono::DateTime::parse_from_rfc3339(pause_resp["paused_until"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local);
    assert_eq!((paused_until.hour(), paused_until.minute()), (12, 0));

    // Updating schedule.end while already paused must leave the active timer untouched.
    client
        .request(
            "config.update",
            json!({
                "schedule": {
                    "end": "13:30"
                }
            }),
        )
        .await
        .unwrap();
    let mid_status = client.request("daemon.status", json!({})).await.unwrap();
    let mid_until: chrono::DateTime<Local> =
        chrono::DateTime::parse_from_rfc3339(mid_status["paused_until"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local);
    assert_eq!((mid_until.hour(), mid_until.minute()), (12, 0));

    // Re-pausing with UntilMorning picks up the new schedule.end ("13:30").
    let next_pause = client
        .request("monitor.pause", json!({ "mode": "until_morning" }))
        .await
        .unwrap();
    let next_until: chrono::DateTime<Local> =
        chrono::DateTime::parse_from_rfc3339(next_pause["paused_until"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local);
    assert_eq!((next_until.hour(), next_until.minute()), (13, 30));

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn config_reload_preserves_last_valid_config_and_keeps_connections_alive() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, start_utc).await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _snapshot = client.next_event().await.unwrap();

    // Patch config via config.update (lazy creation).
    client
        .request(
            "config.update",
            json!({ "detection": { "sensitivity": "conservative" } }),
        )
        .await
        .unwrap();
    let ev1 = client.next_event().await.unwrap();
    assert_eq!(ev1.event, "ConfigUpdated");
    assert_eq!(
        ev1.data["config"]["detection"]["sensitivity"],
        "conservative"
    );

    // Corrupt config.toml on disk, then trigger config.reload -> error, preserves conservative, emits AlertChanged.
    fs::write(&paths.config_file, "schema_version = 999\nbad_key = true\n").unwrap();
    let reload_err = client
        .request("config.reload", json!({}))
        .await
        .expect_err("invalid config reload must fail");
    assert_eq!(reload_err.code(), Some("INVALID_CONFIG"));

    let alert_ev = client.next_event().await.unwrap();
    assert_eq!(alert_ev.event, "AlertChanged");
    assert!(
        !alert_ev.data["alerts"].as_array().unwrap().is_empty(),
        "reload failure alert should be active"
    );

    // Last valid config must still be active on the same connection.
    let current = client.request("config.get", json!({})).await.unwrap();
    assert_eq!(
        current["config"]["detection"]["sensitivity"],
        "conservative"
    );

    // Fix config.toml on disk and reload -> clears alert, updates config, connection still intact.
    fs::write(
        &paths.config_file,
        "schema_version = 1\n[detection]\nsensitivity = \"responsive\"\n",
    )
    .unwrap();
    let ok_reload = client.request("config.reload", json!({})).await.unwrap();
    assert_eq!(
        ok_reload["config"]["detection"]["sensitivity"],
        "responsive"
    );

    let ev_alert_cleared = client.next_event().await.unwrap();
    let ev_cfg = client.next_event().await.unwrap();
    let events = [&ev_alert_cleared.event, &ev_cfg.event];
    assert!(events.contains(&&"AlertChanged".to_string()));
    assert!(events.contains(&&"ConfigUpdated".to_string()));

    let status = client.request("daemon.status", json!({})).await.unwrap();
    assert!(status["alerts"].as_array().unwrap().is_empty());

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn drop_oldest_backpressure_drops_stale_hr_samples_without_dropping_control_events() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, start_utc).await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let snapshot = client.next_event().await.unwrap();
    assert_eq!(snapshot.event, "Snapshot");

    // Flood 100 HrSample events synchronously before client drains, exceeding the 64-slot stream queue,
    // plus a control event (`StateChanged` via `monitor.set_dry_run` or direct control push).
    for i in 0..100_u64 {
        daemon.publish_hr_sample(json!({
            "tick": i,
            "bpm": 60 + (i % 5)
        }));
    }
    client
        .request("monitor.set_dry_run", json!({ "dry_run": true }))
        .await
        .unwrap();

    let mut hr_ticks = Vec::new();
    let mut saw_state_changed = false;
    for _ in 0..65 {
        let ev = client.next_event().await.unwrap();
        match ev.event.as_str() {
            "HrSample" => hr_ticks.push(ev.data["tick"].as_u64().unwrap()),
            "StateChanged" => saw_state_changed = true,
            other => panic!("unexpected event {other}"),
        }
    }

    assert!(saw_state_changed, "control event must never be dropped");
    assert_eq!(
        hr_ticks.len(),
        64,
        "bounded queue should retain newest 64 samples"
    );
    assert_eq!(hr_ticks.first().copied(), Some(36));
    assert_eq!(hr_ticks.last().copied(), Some(99));

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn runtime_dry_run_survives_unrelated_config_updates_and_reloads() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
    let (daemon, paths) = start_virtual_daemon(&temp, start_utc).await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client
        .request("monitor.set_dry_run", json!({ "dry_run": true }))
        .await
        .unwrap();

    // Unrelated config.update (sensitivity) must NOT clobber runtime dry_run.
    client
        .request(
            "config.update",
            json!({ "detection": { "sensitivity": "conservative" } }),
        )
        .await
        .unwrap();
    let st1 = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st1["dry_run"], true);

    // Unrelated config.reload must also preserve runtime dry_run.
    client.request("config.reload", json!({})).await.unwrap();
    let st2 = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st2["dry_run"], true);

    // Explicit config.update touching actions.dry_run updates runtime dry_run.
    client
        .request("config.update", json!({ "actions": { "dry_run": false } }))
        .await
        .unwrap();
    let st3 = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st3["dry_run"], false);

    daemon.shutdown().await;
}

#[test]
fn detector_state_standby_and_monitoring_state_serde_roundtrip() {
    use bpmute::ipc::protocol::{DaemonStatus, MonitoringState, SnapshotEvent};
    use bpmute::sleep_engine::DetectorState;

    // DetectorState string representation and serde
    assert_eq!(DetectorState::Standby.as_str(), "standby");
    assert_eq!(DetectorState::Standby.to_string(), "standby");
    assert_eq!(
        "standby".parse::<DetectorState>().unwrap(),
        DetectorState::Standby
    );
    let serialized_ds = serde_json::to_string(&DetectorState::Standby).unwrap();
    assert_eq!(serialized_ds, "\"standby\"");
    let deserialized_ds: DetectorState = serde_json::from_str(&serialized_ds).unwrap();
    assert_eq!(deserialized_ds, DetectorState::Standby);

    // MonitoringState mapping, display and serde
    let mon_state = MonitoringState::from(DetectorState::Standby);
    assert_eq!(mon_state, MonitoringState::Standby);
    assert_eq!(mon_state.to_string(), "Standby");
    let serialized_ms = serde_json::to_string(&MonitoringState::Standby).unwrap();
    assert_eq!(serialized_ms, "\"Standby\"");
    let deserialized_ms: MonitoringState = serde_json::from_str(&serialized_ms).unwrap();
    assert_eq!(deserialized_ms, MonitoringState::Standby);

    // DaemonStatus JSON roundtrip with Standby
    let raw_status_json = json!({
        "v": 1,
        "daemon_running": true,
        "version": "0.1.0",
        "pid": 1234,
        "uptime_sec": 42,
        "monitoring_state": "Standby",
        "armed": false,
        "paused": false,
        "paused_until": null,
        "pause_mode": null,
        "dry_run": false,
        "schedule": {
            "active_hours_enabled": true,
            "start": "22:00",
            "end": "08:00"
        },
        "config_path": "/etc/bpmute/config.toml",
        "config_loaded_from_file": true,
        "socket_path": "/run/bpmute/daemon.sock",
        "log_biometrics": false,
        "alerts": []
    });

    let status: DaemonStatus = serde_json::from_value(raw_status_json.clone()).unwrap();
    assert_eq!(status.monitoring_state, MonitoringState::Standby);
    let status_val = serde_json::to_value(&status).unwrap();
    assert_eq!(status_val["monitoring_state"], "Standby");

    // SnapshotEvent JSON roundtrip with Standby status
    let raw_snapshot = json!({
        "status": raw_status_json,
        "hr_ring_buffer": [],
        "alerts": [],
        "server_now_ms": 1_700_000_000_000_i64
    });

    let snapshot: SnapshotEvent = serde_json::from_value(raw_snapshot).unwrap();
    assert_eq!(snapshot.status.monitoring_state, MonitoringState::Standby);
    let snap_val = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(snap_val["status"]["monitoring_state"], "Standby");
}

#[tokio::test(start_paused = true)]
async fn test_wearable_streaming_outside_active_hours_enters_standby_and_suppresses_sessions() {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // 14:00 Local time is outside active hours [22:00, 08:00)
    let local_14h = Local.with_ymd_and_hms(2026, 11, 19, 14, 0, 0).unwrap();
    let start_utc = local_14h.with_timezone(&Utc);

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(8, 0).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();

    let snapshot = client.next_event().await.unwrap();
    assert_eq!(snapshot.event, "Snapshot");
    assert_eq!(snapshot.data["status"]["monitoring_state"], "Idle");
    assert_eq!(snapshot.data["status"]["armed"], false);

    // Wearable connects outside active hours
    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:FF".to_string(),
        address_type: "public".to_string(),
        alias: Some("Test Watch".to_string()),
        advertised_name: Some("GT5".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: start_utc.timestamp_millis(),
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    let state_ev = client
        .next_matching_event("StateChanged", 5)
        .await
        .unwrap()
        .expect("StateChanged event must be published");
    assert_eq!(state_ev.data["monitoring_state"], "Standby");

    let st = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st["monitoring_state"], "Standby");
    assert_eq!(st["armed"], false);

    // Stream 10 heart rate packets (simulating low resting HR)
    for i in 1..=10_i64 {
        let ts_ms = start_utc.timestamp_millis() + i * 1000;
        wearable_tx
            .send(bpmute::daemon::WearableEvent::HrPacket {
                wearable: desc.clone(),
                packet: bpmute::sleep_engine::HrPacket {
                    ts_ms,
                    bpm: 54.0,
                    rr_ms: vec![1111.0],
                    contact_status: bpmute::sleep_engine::ContactStatus::Contact,
                },
            })
            .await
            .unwrap();
    }

    // Telemetry HrSample events arrive over IPC
    let hr_ev = client
        .next_matching_event("HrSample", 10)
        .await
        .unwrap()
        .expect("should receive HrSample telemetry event in Standby");
    assert_eq!(hr_ev.data["bpm"], 54.0);
    assert_eq!(hr_ev.data["session_id"], Value::Null);

    // Check sessions via IPC: sessions count must be 0
    let sess_list = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(sess_list["total_count"], 0);

    // Disconnect wearable outside active hours -> transitions to Idle
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamDisconnected {
            wearable: desc.clone(),
            ts_ms: start_utc.timestamp_millis() + 20_000,
            reason: bpmute::sleep_engine::StreamDisconnectReason::Remote,
        })
        .await
        .unwrap();

    let disc_ev = client
        .next_matching_event("StateChanged", 25)
        .await
        .unwrap()
        .expect("StateChanged event must be published on disconnect");
    assert_eq!(disc_ev.data["monitoring_state"], "Idle");

    let st_after = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st_after["monitoring_state"], "Idle");

    // Sessions count must still be 0
    let sess_after = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_after["sessions"].as_array().unwrap().len(), 0);
    assert_eq!(sess_after["total_count"], 0);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_active_hours_window_entry_opens_session_from_streaming_standby() {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // 21:50 Local time is 10 minutes before active hours [22:00, 08:00)
    let local_2150 = Local.with_ymd_and_hms(2026, 11, 19, 21, 50, 0).unwrap();
    let start_utc = local_2150.with_timezone(&Utc);

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(8, 0).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();

    let snapshot = client.next_event().await.unwrap();
    assert_eq!(snapshot.event, "Snapshot");

    // Wearable connects at 21:50 outside active hours -> enters Standby
    let desc = WearableDescriptor {
        mac: "11:22:33:44:55:66".to_string(),
        address_type: "public".to_string(),
        alias: Some("Active Watch".to_string()),
        advertised_name: Some("Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: start_utc.timestamp_millis(),
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    let state_ev = client
        .next_matching_event("StateChanged", 5)
        .await
        .unwrap()
        .expect("StateChanged to Standby");
    assert_eq!(state_ev.data["monitoring_state"], "Standby");

    // Send sample during Standby
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: start_utc.timestamp_millis() + 1000,
                bpm: 65.0,
                rr_ms: vec![923.0],
                contact_status: bpmute::sleep_engine::ContactStatus::Contact,
            },
        })
        .await
        .unwrap();

    let hr_ev = client
        .next_matching_event("HrSample", 5)
        .await
        .unwrap()
        .expect("HrSample event during Standby");
    assert_eq!(hr_ev.data["session_id"], Value::Null);

    // Advance virtual time 10 minutes to 22:00:00 (entering Active Hours!)
    tokio::time::advance(Duration::from_secs(600)).await;
    let enter_ts_ms = start_utc.timestamp_millis() + 600_000;

    // Send packet at 22:00:00
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: enter_ts_ms,
                bpm: 62.0,
                rr_ms: vec![967.0],
                contact_status: bpmute::sleep_engine::ContactStatus::Contact,
            },
        })
        .await
        .unwrap();

    let state_warmup = client.next_event().await.unwrap();
    assert_eq!(state_warmup.event, "StateChanged");
    assert_eq!(state_warmup.data["monitoring_state"], "Warmup");

    let session_ev = client.next_event().await.unwrap();
    assert_eq!(session_ev.event, "SessionStarted");
    assert_eq!(session_ev.data["start_ts_ms"], enter_ts_ms);

    let st = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st["monitoring_state"], "Warmup");
    assert_eq!(st["armed"], true);

    let sess_list = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list["total_count"], 1);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_all_nighter_monitoring_expires_at_window_end_with_active_hours_expired() {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // 23:00 Local time is inside active hours [22:00, 08:00)
    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(8, 0).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap(); // Snapshot

    let desc = WearableDescriptor {
        mac: "22:33:44:55:66:77".to_string(),
        address_type: "public".to_string(),
        alias: Some("All-Nighter Watch".to_string()),
        advertised_name: Some("Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: start_utc.timestamp_millis(),
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    // Session starts in Warmup
    let sess_started = client
        .next_matching_event("SessionStarted", 10)
        .await
        .unwrap()
        .expect("SessionStarted");
    let session_id = sess_started.data["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Stream 500 seconds (~33 clean epochs) of calm wake HR to transition Warmup -> Monitoring
    common::daemon::complete_warmup_and_wait(
        &wearable_tx,
        &desc,
        &mut client,
        start_utc.timestamp_millis() + 1000,
    )
    .await;

    // Advance 9 hours from 23:00 to 08:00:01 (exiting Active Hours!)
    let exit_secs = 9 * 3600 + 1;
    tokio::time::advance(Duration::from_secs(exit_secs as u64)).await;
    let exit_ts_ms = start_utc.timestamp_millis() + exit_secs * 1000;

    // Send packet at 08:00:01
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: exit_ts_ms,
                bpm: 74.0,
                rr_ms: vec![810.0],
                contact_status: bpmute::sleep_engine::ContactStatus::Contact,
            },
        })
        .await
        .unwrap();

    // Session closes with active_hours_expired and transitions to Standby!
    let state_standby = client
        .next_matching_event("StateChanged", 600)
        .await
        .unwrap()
        .expect("StateChanged to Standby");
    assert_eq!(state_standby.data["monitoring_state"], "Standby");

    let sess_closed = client
        .next_matching_event("SessionClosed", 600)
        .await
        .unwrap()
        .expect("SessionClosed on window expiration");
    assert_eq!(sess_closed.data["session"]["session"]["id"], session_id);
    assert_eq!(
        sess_closed.data["session"]["session"]["end_reason"],
        "active_hours_expired"
    );
    assert_eq!(
        sess_closed.data["session"]["session"]["post_trigger_sleep_sec"],
        0
    );
    assert!(sess_closed.data["session"]["session"]["sleep_mu_hr"].is_null());
    assert_eq!(
        sess_closed.data["session"]["session"]["post_trigger_sleep_sec"],
        0
    );
    assert!(sess_closed.data["session"]["session"]["sleep_mu_hr"].is_null());

    let st = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st["monitoring_state"], "Standby");
    assert_eq!(st["armed"], false);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_overnight_sleep_crosses_window_end_and_preserves_session_until_wakefulness() {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // 23:00 Local time is inside active hours [22:00, 08:00)
    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(23, 25).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap(); // Snapshot

    let desc = WearableDescriptor {
        mac: "33:44:55:66:77:88".to_string(),
        address_type: "public".to_string(),
        alias: Some("Sleep Watch".to_string()),
        advertised_name: Some("Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: start_utc.timestamp_millis(),
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    let sess_started = client
        .next_matching_event("SessionStarted", 10)
        .await
        .unwrap()
        .expect("SessionStarted");
    let session_id = sess_started.data["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Warmup: 500s of calm wake HR (68 bpm) to transition Warmup -> Monitoring
    for sec in 1..=500_i64 {
        let ts_ms = start_utc.timestamp_millis() + sec * 1000;
        let wave = 2.6 * (sec as f64 * 0.11).sin() + 1.1 * (sec as f64 * 0.31).cos();
        let bpm = 68.0 + wave;
        let rr_ms = vec![60_000.0 / bpm + 14.0 * (sec as f64 * 1.5).sin()];
        wearable_tx
            .send(bpmute::daemon::WearableEvent::HrPacket {
                wearable: desc.clone(),
                packet: bpmute::sleep_engine::HrPacket {
                    ts_ms,
                    bpm,
                    rr_ms,
                    contact_status: bpmute::sleep_engine::ContactStatus::Contact,
                },
            })
            .await
            .unwrap();
    }
    tokio::time::advance(Duration::from_secs(500)).await;

    let state_mon = client
        .next_matching_event("StateChanged", 600)
        .await
        .unwrap()
        .expect("StateChanged to Monitoring");
    assert_eq!(state_mon.data["monitoring_state"], "Monitoring");

    // Sleep descent: ramp HR down from 68 bpm to 58 bpm
    for sec in 501..=1200_i64 {
        let ts_ms = start_utc.timestamp_millis() + sec * 1000;
        let mins = (sec - 501) as f64 / 60.0;
        let target = (68.0 - 0.8 * mins).max(58.0);
        let bpm = target + 0.35 * (sec as f64 * 0.4).sin();
        let rr_ms = vec![60_000.0 / bpm + 26.0 * (sec as f64 * 1.5).sin()];
        wearable_tx
            .send(bpmute::daemon::WearableEvent::HrPacket {
                wearable: desc.clone(),
                packet: bpmute::sleep_engine::HrPacket {
                    ts_ms,
                    bpm,
                    rr_ms,
                    contact_status: bpmute::sleep_engine::ContactStatus::Contact,
                },
            })
            .await
            .unwrap();
    }
    tokio::time::advance(Duration::from_secs(700)).await;

    // Wait for Candidate then Confirmed state
    let state_cand = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Candidate");
    assert_eq!(state_cand.data["monitoring_state"], "Candidate");

    let state_conf = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Confirmed");
    assert_eq!(state_conf.data["monitoring_state"], "Confirmed");

    let state_sleep = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Sleeping");
    assert_eq!(state_sleep.data["monitoring_state"], "Sleeping");

    // Continuous sleep packets across 23:25:00 (window end) to 23:25:30 (outside active hours!)
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: start_utc.timestamp_millis() + 1201 * 1000,
            count_sec: 330,
            base_bpm: 50.0,
            bpm_amplitude: 0.5,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(Duration::from_secs(330)).await;

    // Session MUST remain open and in Sleeping across the active-hours boundary!
    let st_boundary = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st_boundary["monitoring_state"], "Sleeping");
    assert_eq!(st_boundary["armed"], false);

    // Send 1500s (25 min) of elevated morning wakefulness (80 bpm >= 20 continuous min)
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: start_utc.timestamp_millis() + 1531 * 1000,
            count_sec: 1500,
            base_bpm: 80.0,
            bpm_amplitude: 2.6,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(Duration::from_secs(1500)).await;

    // Wakefulness confirmed outside active hours: session closes and transitions directly to Standby!
    // Wakefulness confirmed outside active hours: session closes and transitions directly to Standby!
    let state_final = client
        .next_matching_event("StateChanged", 5000)
        .await
        .unwrap()
        .expect("StateChanged to Standby");
    assert_eq!(state_final.data["monitoring_state"], "Standby");

    let sess_closed = client
        .next_matching_event("SessionClosed", 5000)
        .await
        .unwrap()
        .expect("SessionClosed on morning wakefulness");
    assert_eq!(sess_closed.data["session"]["session"]["id"], session_id);
    assert_eq!(
        sess_closed.data["session"]["session"]["end_reason"],
        "sustained_wakefulness"
    );
    assert!(
        sess_closed.data["session"]["session"]["post_trigger_sleep_sec"]
            .as_u64()
            .unwrap()
            > 0
    );

    let st_final = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st_final["monitoring_state"], "Standby");

    // Total sessions count is 1 (closed overnight session), no daytime session opened!
    let sess_list = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list["total_count"], 1);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn large_session_over_1mib_ipc_get_feedback_and_close_never_overflow_frame() {
    use bpmute::cli::{Cli, execute_cli};
    use bpmute::config::PowerAction;
    use bpmute::exit_code::ExitCode;
    use bpmute::ipc::protocol::MAX_IPC_EPOCHS_PER_FRAME;
    use bpmute::sleep_engine::{ContactStatus, SessionEndReason, StreamState, StreamStatus};
    use bpmute::storage::{
        CloseSessionRequest, LedgerStore, OpenSessionRequest, SessionEpochsPage, SessionFullDetail,
        db_path_in_data_dir, lock_path_in_data_dir,
    };
    use clap::Parser;

    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new()
        .with(
            "XDG_CONFIG_HOME",
            temp.path().join("cfg").display().to_string(),
        )
        .with(
            "XDG_DATA_HOME",
            temp.path().join("data").display().to_string(),
        )
        .with(
            "XDG_RUNTIME_DIR",
            temp.path().join("run").display().to_string(),
        );
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 24, 0, 50, 0).unwrap();
    let base_ts = start_utc.timestamp_millis();

    let epoch_count = 2500u32;
    let session_id = {
        let db_path = db_path_in_data_dir(&paths.data_dir);
        let lock_path = lock_path_in_data_dir(&paths.data_dir);
        let mut store = LedgerStore::open_read_write(&db_path, &lock_path).unwrap();
        let wid = store
            .upsert_wearable(
                &WearableDescriptor {
                    mac: "AA:BB:CC:DD:EE:99".to_string(),
                    address_type: "public".to_string(),
                    alias: Some("Watch GT5".to_string()),
                    advertised_name: Some("Watch GT5".to_string()),
                    supports_rr: false,
                    supports_contact: true,
                },
                base_ts,
            )
            .unwrap();
        let sid = store
            .open_session(&OpenSessionRequest {
                wearable_id: wid,
                start_ts_ms: base_ts,
                detection_sensitivity: bpmute::config::Sensitivity::Balanced,
            })
            .unwrap();

        for seq in 0..epoch_count {
            let ts_ms = base_ts + i64::from(seq + 1) * 15_000;
            let ep = common::tui::make_test_epoch(
                1,
                ts_ms,
                64.0 + (f64::from(seq) * 0.05).sin(),
                0.5,
                66.8,
            );
            store
                .append_epoch_and_raw(&sid, Some((seq, &ep)), &[])
                .unwrap();
        }
        let end_ts = base_ts + i64::from(epoch_count) * 15_000;
        let mut summary = common::make_session_summary(1, base_ts, end_ts, false);
        summary.end_reason = SessionEndReason::SustainedWakefulness;
        summary.epochs_count = epoch_count as usize;
        store
            .close_session_and_recompute(
                &CloseSessionRequest {
                    session_id: sid.clone(),
                    summary,
                    trigger_power_action: PowerAction::None,
                    rapid_resume_within_5m: false,
                },
                end_ts,
            )
            .unwrap();
        sid
    };

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();
    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.retention.raw_samples_days = bpmute::config::RawSamplesRetention::Disabled;
    let clock = std::sync::Arc::new(VirtualClock::starting_at(
        start_utc + chrono::Duration::hours(12),
    ));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(
            paths.clone(),
            loaded,
            std::sync::Arc::new(env.clone()),
            clock,
        )
        .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // 1. Direct `session.get` returns bounded leading slice (MAX_IPC_EPOCHS_PER_FRAME)
    let get_resp = client
        .request("session.get", json!({ "id": session_id }))
        .await
        .expect("session.get on 2500-epoch session must not overflow 1 MiB frame");
    assert_eq!(get_resp["session"]["id"], session_id);
    assert_eq!(
        get_resp["epochs"].as_array().unwrap().len(),
        MAX_IPC_EPOCHS_PER_FRAME as usize
    );

    // 2. Direct `session.epochs` pagination, clamping, and limit == 0 validation
    let page_err = client
        .request(
            "session.epochs",
            json!({ "id": session_id, "limit": 0, "offset": 0 }),
        )
        .await
        .unwrap_err();
    assert_eq!(page_err.code(), Some("VALIDATION_ERROR"));

    let clamped_val = client
        .request(
            "session.epochs",
            json!({ "id": session_id, "limit": 99_999, "offset": 500 }),
        )
        .await
        .unwrap();
    let clamped: SessionEpochsPage = serde_json::from_value(clamped_val).unwrap();
    assert_eq!(clamped.total_count, u64::from(epoch_count));
    assert_eq!(clamped.limit, MAX_IPC_EPOCHS_PER_FRAME);
    assert_eq!(clamped.offset, 500);
    assert_eq!(clamped.epochs.len(), MAX_IPC_EPOCHS_PER_FRAME as usize);

    // 3. `IpcClient::get_session_full` assembles all 2500 epochs in monotonic order
    let full = client.get_session_full(&session_id).await.unwrap();
    assert_eq!(full.epochs.len(), epoch_count as usize);
    assert!(
        full.epochs.windows(2).all(|w| w[0].ts_ms < w[1].ts_ms),
        "paginated epochs must remain strictly ordered by ts_ms"
    );

    // 4. `bpmute sessions show <id> --json` against live daemon returns all 2500 epochs
    let cli = Cli::try_parse_from(["bpmute", "sessions", "show", &session_id, "--json"]).unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit = execute_cli(cli, &env, &mut stdout, &mut stderr).await;
    assert_eq!(
        exit,
        ExitCode::Success,
        "sessions show stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
    let cli_detail: SessionFullDetail = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(cli_detail.session.id, session_id);
    assert_eq!(cli_detail.epochs.len(), epoch_count as usize);

    // 5. `session.set_feedback` on 2500-epoch session returns slim detail without frame overflow
    let fb_resp = client
        .request(
            "session.set_feedback",
            json!({
                "session_id": session_id,
                "verdict": "missed_sleep"
            }),
        )
        .await
        .expect("session.set_feedback on 2500-epoch session must not overflow 1 MiB frame");
    assert_eq!(fb_resp["session"]["id"], session_id);
    assert!(fb_resp["epochs"].as_array().unwrap().is_empty());

    // 6. Subscribed client receives slim `SessionClosed` and `session.end` on a >1900-epoch live session
    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = sub.next_event().await.unwrap(); // Snapshot

    let live_desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:88".to_string(),
        address_type: "public".to_string(),
        alias: Some("Live Watch".to_string()),
        advertised_name: Some("Live Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    let live_start_ms = (start_utc + chrono::Duration::hours(12)).timestamp_millis();
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: live_desc.clone(),
            state: StreamState {
                ts_ms: live_start_ms,
                status: StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();
    let started_ev = sub
        .next_matching_event("SessionStarted", 10)
        .await
        .unwrap()
        .expect("SessionStarted");
    let live_sid = started_ev.data["session_id"].as_str().unwrap().to_string();

    // Stream 2,000 epochs (30,000 s) in batches while keeping sleep suppressed
    let feeder_tx = wearable_tx.clone();
    let feeder_desc = live_desc.clone();
    let feeder = tokio::spawn(async move {
        common::daemon::send_synthetic_wave_stream(
            &feeder_tx,
            &feeder_desc,
            common::daemon::SyntheticStreamParams {
                start_ts_ms: live_start_ms,
                count_sec: 30_000,
                base_bpm: 78.0,
                bpm_amplitude: 2.5,
                contact: ContactStatus::Contact,
            },
        )
        .await;
    });
    feeder.await.unwrap();

    // Transition to SignalLost so `session.end` is allowed
    let dc_ts = live_start_ms + 30_000 * 1_000;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: live_desc,
            state: StreamState {
                ts_ms: dc_ts,
                status: StreamStatus::SignalLost,
            },
        })
        .await
        .unwrap();
    // Wait until MonitoringContext processes the SignalLost transition before calling `session.end`
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "WearablesUpdated"
            && ev.data["wearables"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|w| w["status"] == "signal_lost"))
        {
            break;
        }
    }

    let end_resp = client
        .request("session.end", json!({}))
        .await
        .expect("session.end on 2000-epoch live session must stay under 1 MiB");
    assert_eq!(end_resp["session"]["id"], live_sid);
    assert!(end_resp["epochs"].as_array().unwrap().is_empty());

    let closed_ev = sub
        .next_matching_event("SessionClosed", 5000)
        .await
        .unwrap()
        .expect("subscribed client must receive slim SessionClosed without FrameTooLarge");
    assert_eq!(closed_ev.data["session"]["session"]["id"], live_sid);
    assert!(
        closed_ev.data["session"]["epochs"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let live_full = client.get_session_full(&live_sid).await.unwrap();
    assert!(
        live_full.epochs.len() >= 1950,
        "expected >= 1950 persisted epochs, got {}",
        live_full.epochs.len()
    );

    daemon.shutdown().await;
}

async fn drive_daemon_to_sleeping(
    wearable_tx: &tokio::sync::mpsc::Sender<bpmute::daemon::WearableEvent>,
    desc: &WearableDescriptor,
    client: &mut IpcClient,
    start_ts_ms: i64,
) -> (String, i64) {
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: start_ts_ms,
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    let sess_started = client
        .next_matching_event("SessionStarted", 10)
        .await
        .unwrap()
        .expect("SessionStarted");
    let session_id = sess_started.data["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    common::daemon::complete_warmup_and_wait(wearable_tx, desc, client, start_ts_ms + 1000).await;
    tokio::time::advance(Duration::from_secs(500)).await;

    common::daemon::send_sleep_descent_stream(
        wearable_tx,
        desc,
        start_ts_ms + 501 * 1000,
        700,
        68.0,
        58.0,
    )
    .await;
    tokio::time::advance(Duration::from_secs(700)).await;

    let state_cand = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Candidate");
    assert_eq!(state_cand.data["monitoring_state"], "Candidate");

    let state_conf = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Confirmed");
    assert_eq!(state_conf.data["monitoring_state"], "Confirmed");

    let state_sleep = client
        .next_matching_event("StateChanged", 800)
        .await
        .unwrap()
        .expect("StateChanged to Sleeping");
    assert_eq!(state_sleep.data["monitoring_state"], "Sleeping");

    (session_id, start_ts_ms + 1200 * 1000)
}

#[tokio::test(start_paused = true)]
async fn test_post_sleep_standby_24_7_mode_suppresses_phantom_session_and_rearms_on_reconnect() {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);
    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = false;

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap(); // Snapshot

    let desc = WearableDescriptor {
        mac: "44:55:66:77:88:99".to_string(),
        address_type: "public".to_string(),
        alias: Some("24/7 Watch".to_string()),
        advertised_name: Some("Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    let (session_id, sleep_ts) = drive_daemon_to_sleeping(
        &wearable_tx,
        &desc,
        &mut client,
        start_utc.timestamp_millis(),
    )
    .await;

    // 25 min sustained wakefulness in 24/7 mode -> closes session 1 directly into Standby.
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: sleep_ts + 1000,
            count_sec: 1500,
            base_bpm: 80.0,
            bpm_amplitude: 2.6,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(Duration::from_secs(1500)).await;

    let state_standby = client
        .next_matching_event("StateChanged", 5000)
        .await
        .unwrap()
        .expect("StateChanged to Standby");
    assert_eq!(state_standby.data["monitoring_state"], "Standby");
    assert_eq!(state_standby.data["armed"], true);

    let sess_closed = client
        .next_matching_event("SessionClosed", 5000)
        .await
        .unwrap()
        .expect("SessionClosed");
    assert_eq!(sess_closed.data["session"]["session"]["id"], session_id);
    assert_eq!(
        sess_closed.data["session"]["session"]["end_reason"],
        "sustained_wakefulness"
    );

    // Stream 600s of sleep-like HR while in post-sleep Standby -> telemetry streams, zero new sessions!
    let standby_stream_ts = sleep_ts + 1501 * 1000;
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: standby_stream_ts,
            count_sec: 600,
            base_bpm: 52.0,
            bpm_amplitude: 0.6,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(Duration::from_secs(600)).await;

    let hr_ev = client
        .next_matching_event("HrSample", 1000)
        .await
        .unwrap()
        .expect("HrSample must keep streaming in post-sleep Standby");
    assert_eq!(hr_ev.data["session_id"], Value::Null);

    let st = client.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(st["monitoring_state"], "Standby");
    assert_eq!(st["armed"], true);
    let sess_list = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list["total_count"], 1);

    // Disconnect -> Idle, then Reconnect -> Warmup + session #2.
    let dc_ts = standby_stream_ts + 601 * 1000;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamDisconnected {
            wearable: desc.clone(),
            ts_ms: dc_ts,
            reason: bpmute::sleep_engine::StreamDisconnectReason::Remote,
        })
        .await
        .unwrap();
    let state_idle = client
        .next_matching_event("StateChanged", 1000)
        .await
        .unwrap()
        .expect("StateChanged to Idle");
    assert_eq!(state_idle.data["monitoring_state"], "Idle");

    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc.clone(),
            state: bpmute::sleep_engine::StreamState {
                ts_ms: dc_ts + 5000,
                status: bpmute::sleep_engine::StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();
    let state_warmup = client
        .next_matching_event("StateChanged", 600)
        .await
        .unwrap()
        .expect("StateChanged to Warmup on reconnect");
    assert_eq!(state_warmup.data["monitoring_state"], "Warmup");
    let sess2 = client
        .next_matching_event("SessionStarted", 600)
        .await
        .unwrap()
        .expect("SessionStarted #2 on reconnect");
    assert_ne!(sess2.data["session_id"], session_id);

    let sess_list2 = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list2["total_count"], 2);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_post_sleep_standby_inside_active_hours_syncs_armed_on_window_exit_and_rearms_on_next_window()
 {
    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // Active Hours [22:00, 08:00), starting at 23:00
    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);
    let (source, wearable_tx) = common::daemon::TestWearableSource::new();

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(8, 0).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap(); // Snapshot

    let desc = WearableDescriptor {
        mac: "55:66:77:88:99:AA".to_string(),
        address_type: "public".to_string(),
        alias: Some("Active Standby Watch".to_string()),
        advertised_name: Some("Watch".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    let (session_id, sleep_ts) = drive_daemon_to_sleeping(
        &wearable_tx,
        &desc,
        &mut client,
        start_utc.timestamp_millis(),
    )
    .await;

    // Wake up inside Active Hours (~23:45) -> enters Standby with armed: true.
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: sleep_ts + 1000,
            count_sec: 1500,
            base_bpm: 80.0,
            bpm_amplitude: 2.6,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(Duration::from_secs(1500)).await;

    let state_standby = client
        .next_matching_event("StateChanged", 5000)
        .await
        .unwrap()
        .expect("StateChanged to Standby");
    assert_eq!(state_standby.data["monitoring_state"], "Standby");
    assert_eq!(state_standby.data["armed"], true);

    let sess_closed = client
        .next_matching_event("SessionClosed", 5000)
        .await
        .unwrap()
        .expect("SessionClosed");
    assert_eq!(sess_closed.data["session"]["session"]["id"], session_id);

    // Drain remaining 1500s wake stream packets before jumping virtual clock to 08:05.
    let wake_stream_end_ts = sleep_ts + 1500 * 1000;
    loop {
        let ev = client
            .next_matching_event("HrSample", 500)
            .await
            .unwrap()
            .expect("HrSample at end of wake stream");
        if ev.data["ts_ms"].as_i64() == Some(wake_stream_end_ts) {
            break;
        }
    }

    // Advance clock past 08:00 (08:05 next morning, 9h5m after 23:00 = 32700s total from start)
    let elapsed_so_far_sec = (sleep_ts - start_utc.timestamp_millis()) / 1000 + 1500;
    let to_0805_sec = (9 * 3600 + 5 * 60) - elapsed_so_far_sec;
    tokio::time::advance(Duration::from_secs(to_0805_sec as u64)).await;
    let ts_0805 = start_utc.timestamp_millis() + (9 * 3600 + 5 * 60) * 1000;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: ts_0805,
                bpm: 72.0,
                rr_ms: vec![833.0],
                contact_status: bpmute::sleep_engine::ContactStatus::Contact,
            },
        })
        .await
        .unwrap();

    // Must publish StateChanged with monitoring_state = Standby and armed = false
    let state_disarmed = client
        .next_matching_event("StateChanged", 5000)
        .await
        .unwrap()
        .expect("StateChanged when Standby crosses outside Active Hours");
    assert_eq!(state_disarmed.data["monitoring_state"], "Standby");
    assert_eq!(state_disarmed.data["armed"], false);
    loop {
        let ev = client
            .next_matching_event("HrSample", 50)
            .await
            .unwrap()
            .expect("HrSample at 08:05");
        if ev.data["ts_ms"].as_i64() == Some(ts_0805) {
            break;
        }
    }

    // Advance clock to next Active Hours window start (22:05, +14h from 08:05) -> opens session #2
    tokio::time::advance(Duration::from_secs(14 * 3600)).await;
    let ts_2205 = ts_0805 + 14 * 3600 * 1000;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc,
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: ts_2205,
                bpm: 70.0,
                rr_ms: vec![857.0],
                contact_status: bpmute::sleep_engine::ContactStatus::Contact,
            },
        })
        .await
        .unwrap();

    let state_warmup = client
        .next_matching_event("StateChanged", 5000)
        .await
        .unwrap()
        .expect("StateChanged to Warmup at next Active Hours start");
    assert_eq!(state_warmup.data["monitoring_state"], "Warmup");
    assert_eq!(state_warmup.data["armed"], true);

    let sess2 = client
        .next_matching_event("SessionStarted", 5000)
        .await
        .unwrap()
        .expect("SessionStarted #2 at next Active Hours start");
    assert_ne!(sess2.data["session_id"], session_id);
    assert_eq!(sess2.data["start_ts_ms"], ts_2205);

    let sess_list = client.request("session.list", json!({})).await.unwrap();
    assert_eq!(sess_list["total_count"], 2);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn incomplete_warmup_sessions_are_visible_live_and_discarded_on_all_closure_reasons() {
    use bpmute::calibration::CalibrationState;
    use bpmute::config::PowerAction;
    use bpmute::sleep_engine::{ContactStatus, StreamDisconnectReason, StreamState, StreamStatus};
    use bpmute::storage::{
        CloseSessionRequest, LedgerStore, OpenSessionRequest, db_path_in_data_dir,
        lock_path_in_data_dir,
    };

    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();

    // Start at 23:00 local inside Active Hours [22:00, 08:00).
    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);
    let base_ts = start_utc.timestamp_millis();

    let desc_a = WearableDescriptor {
        mac: "AA:11:22:33:44:55".to_string(),
        address_type: "public".to_string(),
        alias: Some("Warmup Watch A".to_string()),
        advertised_name: Some("Watch A".to_string()),
        supports_rr: false,
        supports_contact: true,
    };
    let desc_b = WearableDescriptor {
        mac: "AA:11:22:33:44:66".to_string(),
        address_type: "public".to_string(),
        alias: Some("Warmup Watch B".to_string()),
        advertised_name: Some("Watch B".to_string()),
        supports_rr: false,
        supports_contact: true,
    };

    // Seed two prior closed sessions so CalibrationMaturity is Learning with personal priors.
    let db_path = db_path_in_data_dir(&paths.data_dir);
    let lock_path = lock_path_in_data_dir(&paths.data_dir);
    {
        let mut store = LedgerStore::open_read_write(&db_path, &lock_path).unwrap();
        let wid = store
            .upsert_wearable(&desc_a, base_ts - 200_000_000)
            .unwrap();
        for day in [2_i64, 1_i64] {
            let s_start = base_ts - day * 86_400_000;
            let sid = store
                .open_session(&OpenSessionRequest {
                    wearable_id: wid.clone(),
                    start_ts_ms: s_start,
                    detection_sensitivity: bpmute::config::Sensitivity::Balanced,
                })
                .unwrap();
            let summary = common::sample_session_summary(s_start, s_start + 3_600_000, 55.0);
            store
                .close_session_and_recompute(
                    &CloseSessionRequest {
                        session_id: sid,
                        summary,
                        trigger_power_action: PowerAction::None,
                        rapid_resume_within_5m: false,
                    },
                    s_start + 3_600_000,
                )
                .unwrap();
        }
    }

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();
    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = ClockTime::new(8, 0).unwrap();

    let clock = std::sync::Arc::new(VirtualClock::starting_at(start_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .expect("daemon should start");

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _snap = client.next_event().await.unwrap();

    let baseline_cal: CalibrationState = serde_json::from_value(
        client
            .request("calibration.status", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(baseline_cal.valid_sessions, 2);

    // Helper: start Warmup streaming (90s -> ~5 epochs, still Warmup) and verify live visibility.
    async fn start_live_warmup(
        wearable_tx: &tokio::sync::mpsc::Sender<bpmute::daemon::WearableEvent>,
        desc: &WearableDescriptor,
        client: &mut IpcClient,
        t0: i64,
        expected_total: u64,
    ) -> String {
        wearable_tx
            .send(bpmute::daemon::WearableEvent::StreamState {
                wearable: desc.clone(),
                state: StreamState {
                    ts_ms: t0,
                    status: StreamStatus::Streaming,
                },
            })
            .await
            .unwrap();
        let started = client
            .next_matching_event("SessionStarted", 20)
            .await
            .unwrap()
            .expect("SessionStarted");
        let sid = started.data["session_id"].as_str().unwrap().to_string();

        common::daemon::send_synthetic_wave_stream(
            wearable_tx,
            desc,
            common::daemon::SyntheticStreamParams {
                start_ts_ms: t0 + 1_000,
                count_sec: 90,
                base_bpm: 71.0,
                bpm_amplitude: 2.2,
                contact: ContactStatus::Contact,
            },
        )
        .await;
        let _ep = client
            .next_matching_event("EpochUpdate", 200)
            .await
            .unwrap()
            .expect("live EpochUpdate during Warmup");

        let st = client.request("daemon.status", json!({})).await.unwrap();
        assert_eq!(st["monitoring_state"], "Warmup");
        let list = client.request("session.list", json!({})).await.unwrap();
        assert_eq!(list["total_count"], expected_total);
        assert_eq!(list["sessions"][0]["id"], sid);
        assert_eq!(list["sessions"][0]["status"], "active");
        let detail = client
            .request("session.get", json!({ "id": sid }))
            .await
            .unwrap();
        assert_eq!(detail["status"], "active");
        assert!(!detail["epochs"].as_array().unwrap().is_empty());
        sid
    }

    // 1. GapExceeded during Warmup -> discarded.
    let sid_gap = start_live_warmup(&wearable_tx, &desc_a, &mut client, base_ts, 3).await;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamDisconnected {
            wearable: desc_a.clone(),
            ts_ms: base_ts + 95_000,
            reason: StreamDisconnectReason::Remote,
        })
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(130)).await;
    let disc_gap = client
        .next_matching_event("SessionDiscarded", 200)
        .await
        .unwrap()
        .expect("SessionDiscarded on GapExceeded");
    assert_eq!(disc_gap.data["session_id"], sid_gap);
    assert_eq!(disc_gap.data["end_reason"], "gap_exceeded");
    assert_eq!(
        client.request("session.list", json!({})).await.unwrap()["total_count"],
        2
    );
    assert_eq!(
        client
            .request("session.get", json!({ "id": sid_gap }))
            .await
            .unwrap_err()
            .code(),
        Some("NOT_FOUND")
    );
    let cal_after_gap: CalibrationState = serde_json::from_value(
        client
            .request("calibration.status", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cal_after_gap, baseline_cal);

    // 2. ManualClose (session.end) during Warmup -> discarded.
    tokio::time::advance(Duration::from_secs(170)).await;
    let t_manual = base_ts + 300_000;
    let sid_manual = start_live_warmup(&wearable_tx, &desc_a, &mut client, t_manual, 3).await;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc_a.clone(),
            state: StreamState {
                ts_ms: t_manual + 95_000,
                status: StreamStatus::SignalLost,
            },
        })
        .await
        .unwrap();
    loop {
        let ev = client.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data.get("session_close_deadline_ms").is_some() {
            break;
        }
    }
    let end_resp = client.request("session.end", json!({})).await.unwrap();
    assert_eq!(end_resp["discarded"], true);
    assert_eq!(end_resp["session_id"], sid_manual);
    assert_eq!(end_resp["end_reason"], "manual_close");
    let disc_manual = client
        .next_matching_event("SessionDiscarded", 200)
        .await
        .unwrap()
        .expect("SessionDiscarded on ManualClose");
    assert_eq!(disc_manual.data["session_id"], sid_manual);
    assert_eq!(
        client.request("session.list", json!({})).await.unwrap()["total_count"],
        2
    );

    // 3. StreamEnded (switching wearables forces StreamEnded on previous session) during Warmup -> discarded.
    tokio::time::advance(Duration::from_secs(200)).await;
    let t_switch = t_manual + 200_000;
    let sid_switch = start_live_warmup(&wearable_tx, &desc_a, &mut client, t_switch, 3).await;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamState {
            wearable: desc_b.clone(),
            state: StreamState {
                ts_ms: t_switch + 95_000,
                status: StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();
    let disc_switch = client
        .next_matching_event("SessionDiscarded", 200)
        .await
        .unwrap()
        .expect("SessionDiscarded on StreamEnded");
    assert_eq!(disc_switch.data["session_id"], sid_switch);
    assert_eq!(disc_switch.data["end_reason"], "stream_ended");

    let started_b = client
        .next_matching_event("SessionStarted", 50)
        .await
        .unwrap()
        .expect("SessionStarted for Wearable B");
    let sid_ah = started_b.data["session_id"].as_str().unwrap().to_string();

    // 4. ActiveHoursExpired during Warmup -> discarded & transitions to Standby.
    // Virtual clock is currently at base_ts + 500s (23:08:20 local). Advance to 08:01:00 local (+31960s).
    let to_0801_sec = 9 * 3600 + 60 - 500;
    tokio::time::advance(Duration::from_secs(to_0801_sec as u64)).await;
    let ts_0801 = base_ts + (9 * 3600 + 60) * 1000;
    wearable_tx
        .send(bpmute::daemon::WearableEvent::HrPacket {
            wearable: desc_b.clone(),
            packet: bpmute::sleep_engine::HrPacket {
                ts_ms: ts_0801,
                bpm: 71.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
        })
        .await
        .unwrap();
    let disc_ah = client
        .next_matching_event("SessionDiscarded", 200)
        .await
        .unwrap()
        .expect("SessionDiscarded on ActiveHoursExpired");
    assert_eq!(disc_ah.data["session_id"], sid_ah);
    assert_eq!(disc_ah.data["end_reason"], "active_hours_expired");
    assert_eq!(
        client.request("daemon.status", json!({})).await.unwrap()["monitoring_state"],
        "Standby"
    );
    assert_eq!(
        client.request("session.list", json!({})).await.unwrap()["total_count"],
        2
    );

    // 5. Re-enter Active Hours (22:01 local), start Warmup on Wearable B, then trigger daemon.shutdown() -> discarded!
    wearable_tx
        .send(bpmute::daemon::WearableEvent::StreamDisconnected {
            wearable: desc_b.clone(),
            ts_ms: ts_0801 + 5_000,
            reason: StreamDisconnectReason::Remote,
        })
        .await
        .unwrap();
    let _ = client
        .next_matching_event("StateChanged", 50)
        .await
        .unwrap()
        .expect("StateChanged to Idle");

    tokio::time::advance(Duration::from_secs(14 * 3600)).await;
    let ts_2201 = ts_0801 + 14 * 3600 * 1000;
    let sid_shutdown = start_live_warmup(&wearable_tx, &desc_b, &mut client, ts_2201, 3).await;
    drop(client);
    daemon.shutdown().await;

    let store = LedgerStore::open_read_only(&db_path).unwrap().unwrap();
    assert!(
        store.get_session(&sid_shutdown).is_err(),
        "daemon shutdown during Warmup must discard incomplete session from SQLite"
    );
    assert_eq!(store.list_sessions(10, 0).unwrap().total_count, 2);
    assert_eq!(store.get_calibration_state().unwrap(), baseline_cal);
}

#[tokio::test(start_paused = true)]
async fn session_set_feedback_field_level_clear_preserves_other_fields_and_recomputes_calibration()
{
    use bpmute::calibration::{CalibrationState, FeedbackVerdict};
    use bpmute::storage::{
        LedgerStore, SessionFullDetail, db_path_in_data_dir, lock_path_in_data_dir,
    };
    use chrono::TimeZone;

    let temp = tempfile::TempDir::new().unwrap();
    let (paths, env) = common::tui::make_test_paths(&temp);
    let start_local = chrono::Local
        .with_ymd_and_hms(2026, 11, 24, 23, 0, 0)
        .single()
        .unwrap();
    let start_ts = start_local.timestamp_millis();

    let sid = {
        let db_file = db_path_in_data_dir(&paths.data_dir);
        let db_lock = lock_path_in_data_dir(&paths.data_dir);
        let mut store = LedgerStore::open_read_write(&db_file, &db_lock).unwrap();
        let wid = store
            .upsert_wearable(
                &WearableDescriptor {
                    mac: "AA:BB:CC:DD:EE:99".into(),
                    address_type: "public".into(),
                    alias: Some("Band".into()),
                    advertised_name: None,
                    supports_rr: true,
                    supports_contact: true,
                },
                start_ts - 10_000,
            )
            .unwrap();
        common::storage::seed_closed_session_with_epochs(&mut store, &wid, 1, start_ts, 40, 56.0)
    };

    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let clock = std::sync::Arc::new(VirtualClock::starting_at(Utc::now()));
    let daemon = DaemonHandle::spawn(DaemonOptions::for_testing(
        paths.clone(),
        loaded,
        std::sync::Arc::new(env),
        clock,
    ))
    .await
    .unwrap();

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // 1. Set verdict + onset + avg_sleep_hr
    let set_resp: SessionFullDetail = serde_json::from_value(
        client
            .request(
                "session.set_feedback",
                json!({
                    "session_id": sid,
                    "verdict": "missed_sleep",
                    "onset_hhmm": "23:05",
                    "avg_sleep_hr": 53.0
                }),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let fb1 = set_resp.feedback.as_ref().unwrap();
    assert_eq!(fb1.verdict, Some(FeedbackVerdict::MissedSleep));
    assert!(fb1.manual_onset_ts_ms.is_some());
    assert_eq!(fb1.manual_avg_sleep_hr, Some(53.0));

    let cal1: CalibrationState = serde_json::from_value(
        client
            .request("calibration.status", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cal1.dwell_adjust_sec, -15);
    assert_eq!(cal1.valid_sessions, 1);

    // 2. Clear only `verdict` via JSON null while omitting onset_hhmm and avg_sleep_hr
    let clear_verdict_resp: SessionFullDetail = serde_json::from_value(
        client
            .request(
                "session.set_feedback",
                json!({
                    "session_id": sid,
                    "verdict": null
                }),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let fb2 = clear_verdict_resp
        .feedback
        .as_ref()
        .expect("feedback row must remain for onset and avg_sleep_hr");
    assert_eq!(fb2.verdict, None);
    assert_eq!(fb2.manual_onset_ts_ms, fb1.manual_onset_ts_ms);
    assert_eq!(fb2.manual_avg_sleep_hr, Some(53.0));

    let cal2: CalibrationState = serde_json::from_value(
        client
            .request("calibration.status", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        cal2.dwell_adjust_sec, 0,
        "clearing MissedSleep must remove its -15s dwell adjustment"
    );
    assert!(
        cal2.tau_p_sleep_offset > cal1.tau_p_sleep_offset,
        "clearing MissedSleep must remove ETA_MISSED_TAU (-0.010): cal1={}, cal2={}",
        cal1.tau_p_sleep_offset,
        cal2.tau_p_sleep_offset
    );
    assert_eq!(cal2.valid_sessions, 1);
    assert!(cal2.mu_sleep.is_some());

    // 3. Clear remaining fields individually -> removes feedback row and resets calibration
    let clear_rest_resp: SessionFullDetail = serde_json::from_value(
        client
            .request(
                "session.set_feedback",
                json!({
                    "session_id": sid,
                    "onset_hhmm": null,
                    "avg_sleep_hr": null
                }),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(clear_rest_resp.feedback.is_none());

    let cal3: CalibrationState = serde_json::from_value(
        client
            .request("calibration.status", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cal3.valid_sessions, 0);
    assert_eq!(cal3.tau_p_sleep_offset, 0.0);
    assert_eq!(cal3.mu_sleep, None);

    drop(client);
    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_settling_window_status_snapshot_and_live_config_reload() {
    use bpmute::daemon::WearableEvent;
    use bpmute::ipc::protocol::{DaemonStatus, SnapshotEvent};
    use bpmute::sleep_engine::{StreamState, StreamStatus};

    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();
    let t0_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let t0 = t0_utc.timestamp_millis();

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();
    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.detection.settling_window_min = 12;

    let clock = std::sync::Arc::new(VirtualClock::starting_at(t0_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .unwrap();

    // Backward-compatible deserialization when settling_until_ms is omitted.
    let legacy_status: DaemonStatus = serde_json::from_value(json!({
        "v": 1,
        "daemon_running": true,
        "version": "0.1.0",
        "pid": 1,
        "uptime_sec": 0,
        "monitoring_state": "Idle",
        "armed": true,
        "paused": false,
        "paused_until": null,
        "pause_mode": null,
        "dry_run": false,
        "schedule": { "active_hours_enabled": false, "start": "22:00", "end": "08:00" },
        "config_path": "/tmp/config.toml",
        "config_loaded_from_file": false,
        "socket_path": "/tmp/daemon.sock",
        "log_biometrics": false,
        "alerts": []
    }))
    .unwrap();
    assert_eq!(legacy_status.settling_until_ms, None);

    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let idle_snap = sub.next_event().await.unwrap();
    assert_eq!(idle_snap.event, "Snapshot");
    assert!(idle_snap.data["status"].get("settling_until_ms").is_none());

    let wearable = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:42".to_string(),
        address_type: "public".to_string(),
        alias: Some("Bed Band".to_string()),
        advertised_name: Some("Polar".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    // Start streaming at t0 -> settling_until_ms = t0 + 12 min
    let expected_until = t0 + 12 * 60_000;
    wearable_tx
        .send(WearableEvent::StreamState {
            wearable: wearable.clone(),
            state: StreamState {
                ts_ms: t0,
                status: StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();

    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Warmup" {
            assert_eq!(ev.data["settling_until_ms"].as_i64(), Some(expected_until));
            break;
        }
    }

    // Fresh subscriber receives Snapshot with status.settling_until_ms populated.
    let mut late_sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    late_sub
        .request("daemon.subscribe", json!({}))
        .await
        .unwrap();
    let late_snap_ev = late_sub.next_event().await.unwrap();
    let late_snap: SnapshotEvent = serde_json::from_value(late_snap_ev.data).unwrap();
    assert_eq!(late_snap.status.settling_until_ms, Some(expected_until));
    drop(late_sub);

    // Complete Warmup (~500s) -> Monitoring still retains settling_until_ms.
    let next_ts =
        common::daemon::complete_warmup_and_wait(&wearable_tx, &wearable, &mut sub, t0).await;
    let status_mid: DaemonStatus =
        serde_json::from_value(sub.request("daemon.status", json!({})).await.unwrap()).unwrap();
    assert_eq!(
        status_mid.monitoring_state,
        bpmute::ipc::protocol::MonitoringState::Monitoring
    );
    assert_eq!(status_mid.settling_until_ms, Some(expected_until));

    // Live config.update changes settling_window_min to 2 (applies to next session only).
    let cfg_resp = sub
        .request(
            "config.update",
            json!({ "detection": { "settling_window_min": 2 } }),
        )
        .await
        .unwrap();
    assert_eq!(cfg_resp["config"]["detection"]["settling_window_min"], 2);
    let status_after_cfg: DaemonStatus =
        serde_json::from_value(sub.request("daemon.status", json!({})).await.unwrap()).unwrap();
    assert_eq!(status_after_cfg.settling_until_ms, Some(expected_until));

    // Stream past t0 + 12 min (next_ts = t0 + 500s; stream 240s to t0 + 740s > 720s).
    common::daemon::send_synthetic_wave_stream(
        &wearable_tx,
        &wearable,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: next_ts,
            count_sec: 240,
            base_bpm: 64.0,
            bpm_amplitude: 2.0,
            contact: bpmute::sleep_engine::ContactStatus::Contact,
        },
    )
    .await;

    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data.get("settling_until_ms").is_none() {
            break;
        }
    }
    let status_expired: DaemonStatus =
        serde_json::from_value(sub.request("daemon.status", json!({})).await.unwrap()).unwrap();
    assert_eq!(status_expired.settling_until_ms, None);

    // Hard wipe resets and next session picks up updated settling_window_min = 2.
    sub.request("data.hard_wipe", json!({ "all": false }))
        .await
        .unwrap();
    let t_next = t0 + 1_000_000;
    wearable_tx
        .send(WearableEvent::StreamState {
            wearable: wearable.clone(),
            state: StreamState {
                ts_ms: t_next,
                status: StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Warmup" {
            assert_eq!(
                ev.data["settling_until_ms"].as_i64(),
                Some(t_next + 2 * 60_000)
            );
            break;
        }
    }

    drop(sub);
    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_monitor_settle_ipc_start_extend_skip_candidate_cancel_and_preconditions() {
    use bpmute::daemon::WearableEvent;
    use bpmute::ipc::protocol::{
        DaemonStatus, MonitoringState, SettleAction, SettleResponse, error_codes,
    };
    use bpmute::sleep_engine::{StreamState, StreamStatus};

    let temp = TempDir::new().unwrap();
    let paths = test_paths(&temp);
    let env = MapEnv::new();
    let t0_utc = Utc.with_ymd_and_hms(2026, 11, 21, 23, 0, 0).unwrap();
    let t0 = t0_utc.timestamp_millis();

    let (source, wearable_tx) = common::daemon::TestWearableSource::new();
    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    assert_eq!(loaded.config.detection.settling_window_min, 0);

    let clock = std::sync::Arc::new(VirtualClock::starting_at(t0_utc));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .unwrap();

    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let _snap = sub.next_event().await.unwrap();

    // 1. Idle rejects start/extend/skip with PRECONDITION_FAILED.
    for action in ["start", "extend", "skip"] {
        let err = sub
            .request("monitor.settle", json!({ "action": action }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(error_codes::PRECONDITION_FAILED),
            "expected PRECONDITION_FAILED for {action} in Idle, got: {err}"
        );
    }

    // 2. Invalid params rejected with INVALID_PARAMS.
    for bad_params in [
        json!({ "action": "skip", "duration_sec": 600 }),
        json!({ "action": "start", "duration_sec": 30 }),
        json!({ "action": "extend", "duration_sec": 3601 }),
    ] {
        let err = sub
            .request("monitor.settle", bad_params.clone())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(error_codes::INVALID_PARAMS),
            "expected INVALID_PARAMS for {bad_params}, got: {err}"
        );
    }

    let wearable = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:65".to_string(),
        address_type: "public".to_string(),
        alias: Some("Settle Band".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    // 3. Start streaming into Warmup -> extend/skip fail (no active settling); start defaults to 15m.
    wearable_tx
        .send(WearableEvent::StreamState {
            wearable: wearable.clone(),
            state: StreamState {
                ts_ms: t0,
                status: StreamStatus::Streaming,
            },
        })
        .await
        .unwrap();
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Warmup" {
            break;
        }
    }

    let err_extend = sub
        .request("monitor.settle", json!({ "action": "extend" }))
        .await
        .unwrap_err();
    assert!(
        err_extend
            .to_string()
            .contains(error_codes::PRECONDITION_FAILED)
    );
    let err_skip = sub
        .request("monitor.settle", json!({ "action": "skip" }))
        .await
        .unwrap_err();
    assert!(
        err_skip
            .to_string()
            .contains(error_codes::PRECONDITION_FAILED)
    );

    let resp_start: SettleResponse = serde_json::from_value(
        sub.request("monitor.settle", json!({ "action": "start" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(resp_start.action, SettleAction::Start);
    assert_eq!(resp_start.monitoring_state, MonitoringState::Warmup);
    assert_eq!(resp_start.settling_until_ms, Some(t0 + 15 * 60_000));

    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged"
            && ev.data["settling_until_ms"].as_i64() == Some(t0 + 15 * 60_000)
        {
            break;
        }
    }

    // Extend by 50m -> clamped to 60m remaining from current daemon clock.
    tokio::time::advance(Duration::from_secs(10)).await;
    let t_extend = t0 + 10_000;
    let resp_extend: SettleResponse = serde_json::from_value(
        sub.request(
            "monitor.settle",
            json!({ "action": "extend", "duration_sec": 3000 }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resp_extend.action, SettleAction::Extend);
    assert_eq!(resp_extend.settling_until_ms, Some(t_extend + 60 * 60_000));

    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged"
            && ev.data["settling_until_ms"].as_i64() == Some(t_extend + 60 * 60_000)
        {
            break;
        }
    }

    // Skip clears settling_until_ms immediately and publishes StateChanged.
    let resp_skip: SettleResponse = serde_json::from_value(
        sub.request("monitor.settle", json!({ "action": "skip" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(resp_skip.action, SettleAction::Skip);
    assert_eq!(resp_skip.settling_until_ms, None);
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data.get("settling_until_ms").is_none() {
            break;
        }
    }

    // 4. Complete Warmup into Monitoring, descend into Candidate, and cancel Candidate via start.
    tokio::time::advance(Duration::from_secs(500)).await;
    let next_ts = common::daemon::complete_warmup_and_wait(
        &wearable_tx,
        &wearable,
        &mut sub,
        t_extend + 1_000,
    )
    .await;

    common::daemon::send_sleep_descent_stream(&wearable_tx, &wearable, next_ts, 420, 72.0, 56.0)
        .await;
    tokio::time::advance(Duration::from_secs(420)).await;
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Candidate" {
            break;
        }
    }

    let now_cand_ms = t0 + 930_000;
    let resp_cand: SettleResponse = serde_json::from_value(
        sub.request(
            "monitor.settle",
            json!({ "action": "start", "duration_sec": 600 }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(resp_cand.monitoring_state, MonitoringState::Monitoring);
    assert_eq!(resp_cand.settling_until_ms, Some(now_cand_ms + 600_000));

    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged"
            && ev.data["monitoring_state"] == "Monitoring"
            && ev.data["settling_until_ms"].as_i64() == Some(now_cand_ms + 600_000)
        {
            break;
        }
    }
    let status_after: DaemonStatus =
        serde_json::from_value(sub.request("daemon.status", json!({})).await.unwrap()).unwrap();
    assert_eq!(status_after.monitoring_state, MonitoringState::Monitoring);
    assert_eq!(status_after.settling_until_ms, Some(now_cand_ms + 600_000));

    // Skip and drive to Confirmed -> monitor.settle returns PRECONDITION_FAILED.
    sub.request("monitor.settle", json!({ "action": "skip" }))
        .await
        .unwrap();
    common::daemon::send_sleep_descent_stream(
        &wearable_tx,
        &wearable,
        now_cand_ms + 1_000,
        900,
        62.0,
        51.0,
    )
    .await;
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Confirmed" {
            break;
        }
    }
    let err_conf = sub
        .request("monitor.settle", json!({ "action": "start" }))
        .await
        .unwrap_err();
    assert!(
        err_conf
            .to_string()
            .contains(error_codes::PRECONDITION_FAILED)
    );

    // Cleanly close via grace cancel + shutdown.
    let _ = sub.request("monitor.cancel_grace", json!({})).await;
    drop(sub);
    daemon.shutdown().await;
}
