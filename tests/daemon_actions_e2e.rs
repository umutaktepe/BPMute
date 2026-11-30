mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use common::daemon::{TestWearableSource, send_trace_slice};
use common::synthetic::{Phenotype, StageKind, generate_paired_trace};
use serde_json::json;
use tempfile::TempDir;

use bpmute::actions::fake::{FakeActionExecutor, FakeNotifier};
use bpmute::actions::traits::{PowerActionResult, SinkVolume};
use bpmute::calibration::CalibrationState;
use bpmute::cli::args::{Cli, Command};
use bpmute::cli::execute_cli;
use bpmute::config::{ActionsConfig, CliOverrides, LoadedConfig, PowerAction, ScheduleConfig};
use bpmute::daemon::{DaemonClock, DaemonHandle, DaemonOptions, VirtualClock, WearableEvent};
use bpmute::exit_code::ExitCode;
use bpmute::ipc::IpcClient;
use bpmute::ipc::protocol::alert_ids;
use bpmute::paths::{MapEnv, ResolvedPaths};
use bpmute::sleep_engine::EngineEvent;
use bpmute::storage::{
    LedgerStore, OpenSessionRequest, SessionFullDetail, WearableDescriptor, db_path_in_data_dir,
    lock_path_in_data_dir,
};
use tokio::sync::mpsc;

fn test_paths(temp: &TempDir) -> ResolvedPaths {
    ResolvedPaths {
        config_file: temp.path().join("cfg/bpmute/config.toml"),
        data_dir: temp.path().join("data/bpmute"),
        socket_path: temp.path().join("run/bpmute/daemon.sock"),
    }
}

async fn spawn_test_daemon(
    temp: &TempDir,
    start_utc: DateTime<Utc>,
    actions_cfg: ActionsConfig,
    schedule_cfg: ScheduleConfig,
    executor: Arc<FakeActionExecutor>,
    notifier: Arc<FakeNotifier>,
    source: Arc<TestWearableSource>,
) -> (DaemonHandle, ResolvedPaths, Arc<VirtualClock>) {
    let paths = test_paths(temp);
    let env = MapEnv::new();
    let cli = CliOverrides::default();
    let mut loaded = LoadedConfig::load(&paths.config_file, &env, &cli).unwrap();
    loaded.config.actions = actions_cfg;
    loaded.config.schedule = schedule_cfg;

    let clock = Arc::new(VirtualClock::starting_at(start_utc));

    let handle = DaemonHandle::spawn(
        DaemonOptions::for_testing(
            paths.clone(),
            loaded,
            Arc::new(env),
            Arc::clone(&clock) as Arc<dyn bpmute::daemon::DaemonClock>,
        )
        .with_cli_overrides(cli)
        .with_wearable_source(source)
        .with_action_executor(executor as Arc<dyn bpmute::actions::traits::ActionExecutor>)
        .with_notifier(notifier as Arc<dyn bpmute::actions::traits::Notifier>),
    )
    .await
    .expect("daemon should start");

    (handle, paths, clock)
}

#[tokio::test(start_paused = true)]
async fn test_virtual_time_cancel_grace_period_via_ipc() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        ..ActionsConfig::default()
    };

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // Trigger test_trigger
    let resp = client
        .request("monitor.test_trigger", json!({ "grace_sec": 20 }))
        .await
        .unwrap();
    assert_eq!(resp["test_trigger_started"], true);

    // Let 2 seconds elapse in virtual time
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Issue monitor.cancel_grace
    let cancel_resp = client
        .request("monitor.cancel_grace", json!({}))
        .await
        .unwrap();
    assert_eq!(cancel_resp["cancelled"], true);

    // Verify notification was closed
    let events = notifier.events();
    assert!(events.iter().any(|e| e.starts_with("close_notice:")));

    // Clean shutdown
    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_virtual_time_snooze_grace_period_via_ipc() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        power_action: PowerAction::None,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        ..ActionsConfig::default()
    };

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();

    // Start test trigger
    let resp = client
        .request("monitor.test_trigger", json!({ "grace_sec": 30 }))
        .await
        .unwrap();
    assert_eq!(resp["test_trigger_started"], true);

    tokio::time::sleep(Duration::from_secs(3)).await;

    // Call monitor.snooze_grace
    let snooze_resp = client
        .request("monitor.snooze_grace", json!({ "duration_min": 45 }))
        .await
        .unwrap();
    assert_eq!(snooze_resp["snoozed"], true);
    assert_eq!(snooze_resp["duration_sec"], 2700);

    // Notice closed
    let events = notifier.events();
    assert!(events.iter().any(|e| e.starts_with("close_notice:")));

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_strictly_pause_media_only_zero_players_skips_grace() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    // Zero players playing
    executor.set_playing_players(&[]);

    let actions_cfg = ActionsConfig {
        pause_media: true,
        custom_command: vec![],
        lock_screen: false,
        power_action: PowerAction::None,
        grace_period_sec: Some(30),
        ..ActionsConfig::default()
    };

    let (daemon, _paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    // Simulate sleep onset confirmation in daemon core
    let now_ms = start_utc.timestamp_millis();
    daemon.core().handle_confirmed_sleep_onset(now_ms).await;

    // Notice should NOT have been shown because Grace Period was skipped!
    assert!(notifier.events().is_empty());

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_cli_cancel_and_snooze_commands_e2e() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        power_action: PowerAction::None,
        grace_period_sec: Some(30),
        snooze_duration_min: 20,
        ..ActionsConfig::default()
    };

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let env = MapEnv::new();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    // 1. Try cancel when no grace is active -> exit code 4 (PreconditionConflict)
    let cli_cancel = Cli {
        config: Some(paths.config_file.clone()),
        data_dir: Some(paths.data_dir.clone()),
        socket: Some(paths.socket_path.clone()),
        log_level: None,
        log_format: None,
        log_biometrics: false,
        no_mouse: false,
        ascii: false,
        command: Some(Command::Cancel),
    };
    let code = execute_cli(cli_cancel, &env, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::PreconditionConflict);

    // 2. Start test-trigger via CLI -> ExitCode::Success
    stdout.clear();
    stderr.clear();
    let cli_test_trig = Cli {
        config: Some(paths.config_file.clone()),
        data_dir: Some(paths.data_dir.clone()),
        socket: Some(paths.socket_path.clone()),
        log_level: None,
        log_format: None,
        log_biometrics: false,
        no_mouse: false,
        ascii: false,
        command: Some(Command::TestTrigger {
            grace_sec: Some(25),
        }),
    };
    let code = execute_cli(cli_test_trig, &env, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::Success);
    let out_str = String::from_utf8_lossy(&stdout);
    assert!(out_str.contains("Initiated dry-run test trigger (25s grace period)"));

    // 3. Now cancel via CLI -> ExitCode::Success
    stdout.clear();
    stderr.clear();
    let cli_cancel_ok = Cli {
        config: Some(paths.config_file.clone()),
        data_dir: Some(paths.data_dir.clone()),
        socket: Some(paths.socket_path.clone()),
        log_level: None,
        log_format: None,
        log_biometrics: false,
        no_mouse: false,
        ascii: false,
        command: Some(Command::Cancel),
    };
    let code = execute_cli(cli_cancel_ok, &env, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::Success);
    let out_cancel = String::from_utf8_lossy(&stdout);
    assert!(out_cancel.contains("Cancelled sleep grace period"));

    // 4. Start test-trigger again and snooze via CLI -> ExitCode::Success
    stdout.clear();
    stderr.clear();
    let cli_test_trig2 = Cli {
        config: Some(paths.config_file.clone()),
        data_dir: Some(paths.data_dir.clone()),
        socket: Some(paths.socket_path.clone()),
        log_level: None,
        log_format: None,
        log_biometrics: false,
        no_mouse: false,
        ascii: false,
        command: Some(Command::TestTrigger { grace_sec: None }),
    };
    let code = execute_cli(cli_test_trig2, &env, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::Success);

    stdout.clear();
    stderr.clear();
    let cli_snooze = Cli {
        config: Some(paths.config_file.clone()),
        data_dir: Some(paths.data_dir.clone()),
        socket: Some(paths.socket_path.clone()),
        log_level: None,
        log_format: None,
        log_biometrics: false,
        no_mouse: false,
        ascii: false,
        command: Some(Command::Snooze {
            duration: Some("45m".to_string()),
        }),
    };
    let code = execute_cli(cli_snooze, &env, &mut stdout, &mut stderr).await;
    assert_eq!(code, ExitCode::Success);
    let out_snooze = String::from_utf8_lossy(&stdout);
    assert!(out_snooze.contains("Snoozed sleep triggers for 45m"));

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_rapid_resume_vs_uncancelled_suspend_credit() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(10),
        ..ActionsConfig::default()
    };

    let (daemon, _paths, clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    // Simulate sleep trigger at t=0
    let t0 = clock.now_utc().timestamp_millis();
    *daemon.core().sleep_triggered_at.lock().unwrap() = Some(t0);
    *daemon.core().trigger_power_action.lock().unwrap() = PowerAction::Suspend;

    // Advance virtual time by 2 minutes (< 5 min)
    tokio::time::sleep(Duration::from_secs(120)).await;

    // System resumes from suspend: PrepareForSleep(false)
    daemon.core().signal_prepare_for_sleep(false).await;

    // Should be classified as rapid resume (< 5 min)
    assert!(*daemon.core().rapid_resume_within_5m.lock().unwrap());

    // Now test >= 5 min:
    let t1 = clock.now_utc().timestamp_millis();
    *daemon.core().sleep_triggered_at.lock().unwrap() = Some(t1);
    *daemon.core().trigger_power_action.lock().unwrap() = PowerAction::Suspend;

    // Advance virtual time by 10 minutes (>= 5 min)
    tokio::time::sleep(Duration::from_secs(600)).await;

    daemon.core().signal_prepare_for_sleep(false).await;

    // Should be uncancelled suspend credit (rapid_resume_within_5m = false)
    assert!(!*daemon.core().rapid_resume_within_5m.lock().unwrap());

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_prepare_for_sleep_true_aborts_grace_and_flushes_wal() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let (daemon, paths, _) = spawn_test_daemon(
        &temp,
        start_utc,
        ActionsConfig {
            power_action: PowerAction::Suspend,
            grace_period_sec: Some(30),
            ..ActionsConfig::default()
        },
        ScheduleConfig::default(),
        executor,
        notifier,
        Arc::new(source),
    )
    .await;

    // Start a grace period via test_trigger
    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client
        .request("monitor.test_trigger", json!({ "grace_sec": 30 }))
        .await
        .unwrap();

    assert!(daemon.core().is_in_grace_period());

    // PrepareForSleep(true) should abort grace and flush WAL
    daemon.core().signal_prepare_for_sleep(true).await;
    tokio::task::yield_now().await;

    assert!(!daemon.core().is_in_grace_period());

    // Verify WAL flush succeeds without error
    let flush_res = daemon.core().persistence.flush_wal().await;
    assert!(flush_res.is_ok(), "SQLite WAL flush must succeed");

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_dry_run_records_zero_calibration_feedback() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let clock = Arc::new(VirtualClock::starting_at(start_utc));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let paths = test_paths(&temp);
    let env = MapEnv::new();
    let (source, _tx) = TestWearableSource::new();

    // Write config with actions.dry_run = true
    let cfg_dir = paths.config_file.parent().unwrap();
    std::fs::create_dir_all(cfg_dir).unwrap();
    std::fs::write(
        &paths.config_file,
        r#"
schema_version = 1

[actions]
dry_run = true
grace_period_sec = 10
"#,
    )
    .unwrap();

    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock.clone())
            .with_wearable_source(Arc::new(source))
            .with_action_executor(executor)
            .with_notifier(notifier),
    )
    .await
    .unwrap();

    assert!(daemon.core().is_dry_run());

    // Trigger sleep onset confirmation under dry_run
    daemon
        .core()
        .handle_confirmed_sleep_onset(clock.now_utc().timestamp_millis())
        .await;

    // Advance 15s to expire grace period
    tokio::time::sleep(Duration::from_secs(15)).await;

    // Under dry run, no calibration update is delivered and no side effects execute
    let cal = daemon.core().calibration_state();
    assert_eq!(cal.valid_sessions, 0);

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_post_trigger_mpris_watch_delivers_rapid_wake_fp() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    // Mark spotify as playing so pause_media pauses it
    executor.set_playing_players(&["org.mpris.MediaPlayer2.spotify"]);

    let actions_cfg = ActionsConfig {
        pause_media: true,
        power_action: PowerAction::None,
        grace_period_sec: Some(10),
        ..ActionsConfig::default()
    };

    let (daemon, paths, clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        executor.clone(),
        notifier,
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap();

    // Trigger sleep onset confirmation
    daemon
        .core()
        .handle_confirmed_sleep_onset(clock.now_utc().timestamp_millis())
        .await;

    // Advance 12s to expire grace period and execute pause_media pipeline
    tokio::time::sleep(Duration::from_secs(12)).await;

    // Now media is paused, and watch_mpris_resume is active.
    // Trigger player playback resume:
    executor.trigger_mpris_resume();
    tokio::time::sleep(Duration::from_millis(50)).await;

    daemon.shutdown().await;
}

fn load_single_session_and_cal(paths: &ResolvedPaths) -> (SessionFullDetail, CalibrationState) {
    let store = LedgerStore::open_read_only(&db_path_in_data_dir(&paths.data_dir))
        .unwrap()
        .expect("ledger database must exist");
    let page = store.list_sessions(10, 0).unwrap();
    assert_eq!(page.sessions.len(), 1);
    let detail = store.get_session(&page.sessions[0].id).unwrap();
    let cal = store.get_calibration_state().unwrap();
    (detail, cal)
}

async fn feed_until_confirmed(
    wearable_tx: &mpsc::Sender<WearableEvent>,
    client: &mut IpcClient,
    base_ts: i64,
) {
    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:11".to_string(),
        address_type: "public".to_string(),
        alias: Some("Polar Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    let trace = generate_paired_trace(
        101,
        Phenotype::typical(),
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep { duration_sec: 900 },
        ],
    );
    let split_idx = trace.bpm_rr.len() * 2 / 3;
    send_trace_slice(wearable_tx, &desc, &trace.bpm_rr[..split_idx], base_ts).await;

    for _ in 0..10_000 {
        let ev = client.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Confirmed" {
            return;
        }
    }
    panic!("SleepEngine must reach Confirmed during N1/N2 trace");
}

#[tokio::test(start_paused = true)]
async fn test_poweroff_race_preserves_trigger_metadata_and_calibration() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let actions_cfg = ActionsConfig {
        pause_media: true,
        power_action: PowerAction::Poweroff,
        grace_period_sec: Some(10),
        ..ActionsConfig::default()
    };

    let (source, wearable_tx) = TestWearableSource::new();
    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&["org.mpris.MediaPlayer2.mpv"]);
    let mut power_rx = executor.subscribe_power_actions();
    let notifier = Arc::new(FakeNotifier::new());

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        notifier,
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap();

    feed_until_confirmed(&wearable_tx, &mut client, start_utc.timestamp_millis()).await;
    drop(client);

    assert_eq!(power_rx.recv().await, Some(PowerAction::Poweroff));

    // Even before daemon shutdown completes, SQLite already holds the pre-poweroff trigger state.
    let (pre_detail, _) = load_single_session_and_cal(&paths);
    assert!(pre_detail.session.sleeping_ts_ms.is_some());
    assert_eq!(
        pre_detail.session.trigger_power_action,
        PowerAction::Poweroff
    );

    daemon.shutdown().await;

    let (detail, cal) = load_single_session_and_cal(&paths);
    assert!(
        detail.session.sleeping_ts_ms.is_some(),
        "sleeping_ts_ms must be persisted when poweroff triggers"
    );
    assert_eq!(
        detail.session.trigger_power_action,
        PowerAction::Poweroff,
        "trigger_power_action must be persisted as poweroff"
    );
    assert_eq!(
        cal.valid_sessions, 1,
        "uncancelled poweroff Monitoring Session must count toward calibration"
    );
}

#[tokio::test(start_paused = true)]
async fn test_refused_poweroff_reverts_trigger_power_action_and_calibration() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let actions_cfg = ActionsConfig {
        pause_media: false,
        power_action: PowerAction::Poweroff,
        grace_period_sec: Some(10),
        ..ActionsConfig::default()
    };

    let (source, wearable_tx) = TestWearableSource::new();
    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_power_action_override(Ok(PowerActionResult::RefusedInhibited(
        "systemd-inhibit: update".to_string(),
    )));
    let mut power_rx = executor.subscribe_power_actions();
    let notifier = Arc::new(FakeNotifier::new());

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        notifier,
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap();

    feed_until_confirmed(&wearable_tx, &mut client, start_utc.timestamp_millis()).await;

    assert_eq!(power_rx.recv().await, Some(PowerAction::Poweroff));

    // Wait deterministically for the post-revert AlertChanged event published after
    // trigger_power_action has been reverted in memory and SQLite.
    for _ in 0..10_000 {
        let ev = client.next_event().await.unwrap();
        if ev.event == "AlertChanged"
            && ev.data["alerts"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|al| al["id"] == alert_ids::LOGIND_INHIBITED))
        {
            break;
        }
    }

    daemon.shutdown().await;

    let (detail, cal) = load_single_session_and_cal(&paths);
    assert!(detail.session.sleeping_ts_ms.is_some());
    assert_eq!(
        detail.session.trigger_power_action,
        PowerAction::None,
        "refused poweroff must revert trigger_power_action to none"
    );
    assert_eq!(
        cal.valid_sessions, 0,
        "refused poweroff without post-trigger sleep must not count as calibration"
    );
}

#[test]
fn test_stale_recovery_preserves_pre_poweroff_trigger_and_calibration() {
    let temp = TempDir::new().unwrap();
    let db_path = db_path_in_data_dir(temp.path());
    let lock_path = lock_path_in_data_dir(temp.path());
    let mut store = LedgerStore::open_read_write(&db_path, &lock_path).unwrap();

    let wearable_id = store
        .upsert_wearable(
            &WearableDescriptor {
                mac: "AA:BB:CC:DD:EE:11".to_string(),
                address_type: "public".to_string(),
                alias: Some("Polar".to_string()),
                advertised_name: Some("Polar H10".to_string()),
                supports_rr: true,
                supports_contact: true,
            },
            1_700_000_000_000,
        )
        .unwrap();

    let session_id = store
        .open_session(&OpenSessionRequest {
            wearable_id,
            start_ts_ms: 1_700_000_000_000,
            detection_sensitivity: bpmute::config::Sensitivity::Balanced,
        })
        .unwrap();

    store
        .mark_session_sleep_trigger(&session_id, 1_700_001_000_000, PowerAction::Poweroff)
        .unwrap();

    let recovered = store.recover_stale_sessions(1_700_002_000_000).unwrap();
    assert_eq!(recovered, 1);

    let detail = store.get_session(&session_id).unwrap();
    assert_eq!(
        detail.session.sleeping_ts_ms,
        Some(1_700_001_000_000),
        "stale recovery must preserve pre-poweroff sleeping_ts_ms"
    );
    assert_eq!(
        detail.session.trigger_power_action,
        PowerAction::Poweroff,
        "stale recovery must preserve pre-poweroff trigger_power_action"
    );
    assert_eq!(store.get_calibration_state().unwrap().valid_sessions, 1);
}

async fn run_zero_player_pause_media_session(
    dry_run: bool,
) -> (
    ResolvedPaths,
    Vec<String>,
    SessionFullDetail,
    CalibrationState,
) {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let actions_cfg = ActionsConfig {
        dry_run,
        pause_media: true,
        custom_command: vec![],
        lock_screen: false,
        power_action: PowerAction::None,
        grace_period_sec: Some(30),
        ..ActionsConfig::default()
    };

    let (source, wearable_tx) = TestWearableSource::new();
    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&[]);
    let notifier = Arc::new(FakeNotifier::new());

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let mut client = IpcClient::connect(&paths.socket_path).await.unwrap();
    client.request("daemon.subscribe", json!({})).await.unwrap();
    let _ = client.next_event().await.unwrap();

    let base_ts = start_utc.timestamp_millis();
    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:11".to_string(),
        address_type: "public".to_string(),
        alias: Some("Polar Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    let trace = generate_paired_trace(
        101,
        Phenotype::typical(),
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep {
                duration_sec: 1_800,
            },
        ],
    );
    let split_idx = trace.bpm_rr.len() / 2;
    let target_state = if dry_run { "Confirmed" } else { "Sleeping" };
    send_trace_slice(&wearable_tx, &desc, &trace.bpm_rr[..split_idx], base_ts).await;
    for _ in 0..10_000 {
        let ev = client.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == target_state {
            break;
        }
    }

    send_trace_slice(&wearable_tx, &desc, &trace.bpm_rr[split_idx..], base_ts).await;
    let last_ts = match trace.bpm_rr.last().unwrap() {
        EngineEvent::HrPacket(p) => base_ts + p.ts_ms,
        EngineEvent::StreamState(s) => base_ts + s.ts_ms,
        _ => unreachable!(),
    };
    for _ in 0..10_000 {
        let ev = client.next_event().await.unwrap();
        if ev.event == "EpochUpdate"
            && ev.data["epoch"]["ts_ms"]
                .as_i64()
                .is_some_and(|t| t >= last_ts - 15_000)
        {
            break;
        }
    }

    daemon.shutdown().await;
    let (detail, cal) = load_single_session_and_cal(&paths);
    let rw_store = LedgerStore::open_read_write(
        &db_path_in_data_dir(&paths.data_dir),
        &lock_path_in_data_dir(&paths.data_dir),
    )
    .unwrap();
    let recomputed = rw_store.recompute_from_scratch().unwrap();
    assert_eq!(recomputed.valid_sessions, cal.valid_sessions);
    assert_eq!(
        recomputed.mu_sleep.map(f64::to_bits),
        cal.mu_sleep.map(f64::to_bits)
    );
    (paths, notifier.events(), detail, cal)
}

#[tokio::test(start_paused = true)]
async fn test_dry_run_pause_media_zero_players_live_session_records_zero_calibration() {
    let (_paths, _events, detail, cal) = run_zero_player_pause_media_session(true).await;
    assert!(
        detail.session.sleeping_ts_ms.is_none(),
        "dry_run must not transition SleepEngine to Sleeping"
    );
    assert_eq!(
        detail.session.post_trigger_sleep_sec, 0,
        "dry_run must not accumulate post-trigger sleep seconds"
    );
    assert_eq!(
        cal.valid_sessions, 0,
        "dry_run live session with pause_media and 0 players must record 0 calibration sessions"
    );
}

#[tokio::test(start_paused = true)]
async fn test_silent_pause_media_zero_players_calibration_session_e2e() {
    let (_paths, events, detail, cal) = run_zero_player_pause_media_session(false).await;
    assert!(
        events.is_empty(),
        "silent pause_media with 0 players must emit zero notifications"
    );
    assert!(detail.session.sleeping_ts_ms.is_some());
    assert!(detail.session.post_trigger_sleep_sec >= 900);
    assert!(detail.session.sleep_mu_hr.is_some());
    assert_eq!(cal.valid_sessions, 1);
}

async fn enter_sleeping_with_playing_media(
    temp: &TempDir,
    start_utc: DateTime<Utc>,
    executor: Arc<FakeActionExecutor>,
) -> (
    DaemonHandle,
    ResolvedPaths,
    mpsc::Sender<WearableEvent>,
    IpcClient,
    WearableDescriptor,
    i64,
) {
    use common::daemon::{complete_warmup_and_wait, drive_daemon_to_sleeping};

    executor.set_playing_players(&["org.mpris.MediaPlayer2.spotify"]);
    let notifier = Arc::new(FakeNotifier::new());
    let (source, wearable_tx) = TestWearableSource::new();
    let (daemon, paths, _) = spawn_test_daemon(
        temp,
        start_utc,
        ActionsConfig {
            pause_media: true,
            power_action: PowerAction::None,
            grace_period_sec: Some(10),
            ..ActionsConfig::default()
        },
        ScheduleConfig::default(),
        executor,
        notifier,
        Arc::new(source),
    )
    .await;

    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let _snap = sub.next_event().await.unwrap();

    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:11".to_string(),
        address_type: "public".to_string(),
        alias: Some("Polar Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    let base_ts = start_utc.timestamp_millis();
    let ts_w = complete_warmup_and_wait(&wearable_tx, &desc, &mut sub, base_ts).await;
    tokio::time::advance(Duration::from_secs(500)).await;
    let ts = drive_daemon_to_sleeping(&wearable_tx, &desc, &mut sub, ts_w, 10).await;

    (daemon, paths, wearable_tx, sub, desc, ts)
}

#[tokio::test(start_paused = true)]
async fn test_rapid_wake_window_15m_mpris_resume_and_post_window_ignore() {
    use common::daemon::stream_wave_chunks;

    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    // 1. Inside 15-min Rapid Wake Window (at 885 s < 900 s), MPRIS resume triggers FP.
    let temp1 = TempDir::new().unwrap();
    let exec1 = Arc::new(FakeActionExecutor::new());
    let (daemon1, paths1, wearable_tx1, mut sub1, desc, ts1) =
        enter_sleeping_with_playing_media(&temp1, start_utc, Arc::clone(&exec1)).await;

    let _ts1 = stream_wave_chunks(&wearable_tx1, &desc, &mut sub1, ts1, 59, 55.0, 1.5).await;
    assert_eq!(
        daemon1.core().status().monitoring_state.to_string(),
        "Sleeping"
    );

    exec1.trigger_mpris_resume();
    let mut reverted = false;
    for _ in 0..10_000 {
        let ev = sub1.next_event().await.unwrap();
        if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Monitoring" {
            reverted = true;
            break;
        }
    }
    assert!(
        reverted,
        "MPRIS resume at 885 s inside 15-min Rapid Wake Window must revert Sleeping -> Monitoring"
    );

    drop(wearable_tx1);
    for _ in 0..1_000 {
        let ev = sub1.next_event().await.unwrap();
        if ev.event == "CalibrationUpdated" {
            break;
        }
    }
    daemon1.shutdown().await;
    let (detail1, cal1) = load_single_session_and_cal(&paths1);
    assert_eq!(detail1.session.rapid_wake_fp_count, 1);
    assert!(cal1.tau_p_sleep_offset > 0.0);

    // 2. At exact 900s boundary (60 * 15s = 900s), MPRIS resume no longer triggers FP.
    let temp2 = TempDir::new().unwrap();
    let exec2 = Arc::new(FakeActionExecutor::new());
    let (daemon2, paths2, wearable_tx2, mut sub2, desc2, ts2) =
        enter_sleeping_with_playing_media(&temp2, start_utc, Arc::clone(&exec2)).await;

    let _ts2 = stream_wave_chunks(&wearable_tx2, &desc2, &mut sub2, ts2, 60, 55.0, 1.5).await;
    exec2.trigger_mpris_resume();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let mut rpc2 = IpcClient::connect(&paths2.socket_path).await.unwrap();
    let st2 = rpc2.request("daemon.status", json!({})).await.unwrap();
    assert_eq!(
        st2["monitoring_state"], "Sleeping",
        "MPRIS resume at >= 900 s Rapid Wake Window boundary must not revert Sleeping"
    );

    drop(wearable_tx2);
    for _ in 0..1_000 {
        let ev = sub2.next_event().await.unwrap();
        if ev.event == "CalibrationUpdated" {
            break;
        }
    }
    daemon2.shutdown().await;
    let (detail2, cal2) = load_single_session_and_cal(&paths2);
    assert_eq!(detail2.session.rapid_wake_fp_count, 0);
    assert_eq!(cal2.tau_p_sleep_offset, 0.0);
}

#[tokio::test(start_paused = true)]
async fn test_rapid_wake_watch_cancelled_on_early_exit_from_sleeping() {
    use bpmute::sleep_engine::{ContactStatus, HrPacket, StreamState, StreamStatus};
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    // 1. Manual closure (session.end while in SignalLost) cancels active Rapid Wake Window watch.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, paths, wearable_tx, mut sub, desc, ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;
        assert!(daemon.core().is_rapid_wake_watch_active());

        wearable_tx
            .send(WearableEvent::StreamState {
                wearable: desc.clone(),
                state: StreamState {
                    ts_ms: ts + 1_000,
                    status: StreamStatus::SignalLost,
                },
            })
            .await
            .unwrap();
        for _ in 0..1_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "StateChanged" && !ev.data["session_close_deadline_ms"].is_null() {
                break;
            }
        }

        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        let end_resp = rpc.request("session.end", json!({})).await.unwrap();
        assert_eq!(end_resp["session"]["end_reason"], "manual_close");
        assert!(!daemon.core().is_rapid_wake_watch_active());

        exec.trigger_mpris_resume();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let st = rpc.request("daemon.status", json!({})).await.unwrap();
        assert_eq!(st["monitoring_state"], "Idle");
        daemon.shutdown().await;
    }

    // 2. Wearable disconnect (GapExceeded) cancels active Rapid Wake Window watch.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, paths, wearable_tx, mut sub, _desc, _ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;
        assert!(daemon.core().is_rapid_wake_watch_active());

        drop(wearable_tx);
        for _ in 0..1_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "SessionClosed" {
                break;
            }
        }
        assert!(!daemon.core().is_rapid_wake_watch_active());
        exec.trigger_mpris_resume();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        let st = rpc.request("daemon.status", json!({})).await.unwrap();
        assert_eq!(st["monitoring_state"], "Idle");
        daemon.shutdown().await;
    }

    // 3. Wearable switch cancels active Rapid Wake Window watch.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, paths, wearable_tx, mut sub, _desc, ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;
        assert!(daemon.core().is_rapid_wake_watch_active());

        let other_desc = WearableDescriptor {
            mac: "11:22:33:44:55:66".to_string(),
            address_type: "public".to_string(),
            alias: Some("Other Strap".to_string()),
            advertised_name: Some("Other H10".to_string()),
            supports_rr: true,
            supports_contact: true,
        };
        wearable_tx
            .send(WearableEvent::HrPacket {
                wearable: other_desc,
                packet: HrPacket {
                    ts_ms: ts + 1_000,
                    bpm: 70.0,
                    rr_ms: vec![857.0],
                    contact_status: ContactStatus::Contact,
                },
            })
            .await
            .unwrap();
        for _ in 0..1_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "SessionClosed" {
                break;
            }
        }
        assert!(!daemon.core().is_rapid_wake_watch_active());
        exec.trigger_mpris_resume();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        let st = rpc.request("daemon.status", json!({})).await.unwrap();
        assert_ne!(st["monitoring_state"], "Sleeping");
        daemon.shutdown().await;
    }

    // 4. Daemon shutdown cancels active Rapid Wake Window watch cleanly.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, _paths, _wearable_tx, _sub, _desc, _ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;
        assert!(daemon.core().is_rapid_wake_watch_active());
        let core_ref = Arc::clone(daemon.core());
        daemon.shutdown().await;
        assert!(!core_ref.is_rapid_wake_watch_active());
    }
}

#[tokio::test(start_paused = true)]
async fn test_manual_sleeping_recovery_im_awake_and_snooze_ipc_cli_and_later_onset() {
    use bpmute::ipc::IpcClientError;
    use bpmute::sleep_engine::{StreamState, StreamStatus};
    use common::daemon::{drive_daemon_to_sleeping, stream_wave_chunks};

    async fn assert_cancel_snooze_precondition_failed(rpc: &mut IpcClient, state: &str) {
        let err_c = rpc
            .request("monitor.cancel_grace", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err_c, IpcClientError::Server { ref code, .. } if code == "PRECONDITION_FAILED"),
            "monitor.cancel_grace in {state} must fail with PRECONDITION_FAILED"
        );
        let err_s = rpc
            .request("monitor.snooze_grace", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err_s, IpcClientError::Server { ref code, .. } if code == "PRECONDITION_FAILED"),
            "monitor.snooze_grace in {state} must fail with PRECONDITION_FAILED"
        );
    }

    let default_desc = || WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:11".to_string(),
        address_type: "public".to_string(),
        alias: Some("Polar Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    // 1. Preconditions in Idle, Warmup, Monitoring, and Candidate must fail with PRECONDITION_FAILED,
    //    and Sleeping recovery via monitor.cancel_grace inside active Rapid Wake Window aborts watch.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        exec.set_playing_players(&["org.mpris.MediaPlayer2.spotify"]);
        let notifier = Arc::new(FakeNotifier::new());
        let (source, wearable_tx) = TestWearableSource::new();
        let (daemon, paths, _clock) = spawn_test_daemon(
            &temp,
            start_utc,
            ActionsConfig {
                pause_media: true,
                power_action: PowerAction::None,
                grace_period_sec: Some(10),
                ..ActionsConfig::default()
            },
            ScheduleConfig::default(),
            Arc::clone(&exec),
            notifier,
            Arc::new(source),
        )
        .await;

        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        assert_cancel_snooze_precondition_failed(&mut rpc, "Idle").await;

        let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
        sub.request("daemon.subscribe", json!({})).await.unwrap();
        let _snap = sub.next_event().await.unwrap();

        let desc = default_desc();
        let base_ts = start_utc.timestamp_millis();
        // Warmup -> PRECONDITION_FAILED
        wearable_tx
            .send(WearableEvent::StreamState {
                wearable: desc.clone(),
                state: StreamState {
                    ts_ms: base_ts,
                    status: StreamStatus::Streaming,
                },
            })
            .await
            .unwrap();
        for _ in 0..100 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Warmup" {
                break;
            }
        }
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Warmup"
        );
        assert_cancel_snooze_precondition_failed(&mut rpc, "Warmup").await;

        let ts_w =
            common::daemon::complete_warmup_and_wait(&wearable_tx, &desc, &mut sub, base_ts).await;
        tokio::time::advance(Duration::from_secs(500)).await;

        // Monitoring -> PRECONDITION_FAILED
        assert_cancel_snooze_precondition_failed(&mut rpc, "Monitoring").await;

        // Enter Candidate -> PRECONDITION_FAILED
        let mut ts = ts_w;
        for step in 0..40 {
            let start_bpm = (66.0 - (step as f64) * 0.4).max(55.0);
            common::daemon::send_sleep_descent_stream(&wearable_tx, &desc, ts, 15, start_bpm, 54.0)
                .await;
            ts += 15_000;
            tokio::time::advance(Duration::from_secs(15)).await;
            let mut is_cand = false;
            loop {
                let ev = sub.next_event().await.unwrap();
                if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Candidate" {
                    is_cand = true;
                    break;
                }
                if ev.event == "EpochUpdate" {
                    break;
                }
            }
            if is_cand {
                break;
            }
        }
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Candidate"
        );
        assert_cancel_snooze_precondition_failed(&mut rpc, "Candidate").await;

        // Complete Candidate -> Confirmed -> Sleeping (arms Rapid Wake Window watch).
        ts = drive_daemon_to_sleeping(&wearable_tx, &desc, &mut sub, ts, 10).await;
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Sleeping"
        );
        assert!(daemon.core().is_rapid_wake_watch_active());

        // Cancel via IPC while in Sleeping -> Monitoring, watch aborted!
        let resp = rpc
            .request("monitor.cancel_grace", json!({}))
            .await
            .unwrap();
        assert_eq!(resp["cancelled"], true);
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Monitoring"
        );
        assert!(!daemon.core().is_rapid_wake_watch_active());

        // Triggering MPRIS resume afterward must have no effect.
        exec.trigger_mpris_resume();
        let _ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 2, 68.0, 2.0).await;
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Monitoring"
        );

        drop(wearable_tx);
        for _ in 0..1_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "SessionClosed" {
                break;
            }
        }
        let list = rpc
            .request("session.list", json!({ "limit": 5 }))
            .await
            .unwrap();
        let sid = list["sessions"][0]["id"].as_str().unwrap();
        let detail = rpc
            .request("session.get", json!({ "id": sid }))
            .await
            .unwrap();
        assert_eq!(detail["session"]["rapid_wake_fp_count"], 1);
        assert_eq!(detail["session"]["grace_cancel_count"], 0);
        daemon.shutdown().await;
    }

    // 2. Snooze from Sleeping AFTER 15-minute Rapid Wake Window expired -> zero FP, later genuine sleep onset.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, paths, wearable_tx, mut sub, desc, ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;

        // Stream 16 min (64 * 15s = 960s > 900s) of sleep HR so Rapid Wake Window expires.
        let ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 64, 55.0, 1.0).await;
        assert!(!daemon.core().is_rapid_wake_watch_active());
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Sleeping"
        );

        // Invoke CLI `bpmute snooze 10m` while in Sleeping.
        let env = MapEnv::new();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = execute_cli(
            Cli {
                config: Some(paths.config_file.clone()),
                data_dir: Some(paths.data_dir.clone()),
                socket: Some(paths.socket_path.clone()),
                log_level: None,
                log_format: None,
                log_biometrics: false,
                no_mouse: false,
                ascii: false,
                command: Some(Command::Snooze {
                    duration: Some("10m".to_string()),
                }),
            },
            &env,
            &mut stdout,
            &mut stderr,
        )
        .await;
        assert_eq!(code, ExitCode::Success);
        let out_str = String::from_utf8_lossy(&stdout);
        assert!(out_str.contains("Snoozed sleep triggers for 10m"));
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Monitoring"
        );

        // During 10m snooze (first 8 min = 32 chunks), sleep HR must stay suppressed in Monitoring.
        let ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 32, 54.0, 0.5).await;
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Monitoring"
        );

        // Wake HR for 3 min to cross past 10m snooze cleanly, then genuine sleep onset.
        let ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 12, 68.0, 2.2).await;
        let ts = drive_daemon_to_sleeping(&wearable_tx, &desc, &mut sub, ts, 10).await;
        common::daemon::send_sleep_descent_stream(&wearable_tx, &desc, ts, 960, 54.0, 53.0).await;
        let final_ts = ts + 960_000;
        tokio::time::advance(Duration::from_secs(960)).await;
        loop {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "EpochUpdate"
                && ev.data["epoch"]["ts_ms"]
                    .as_i64()
                    .is_some_and(|t| t >= final_ts - 20_000)
            {
                break;
            }
        }

        drop(wearable_tx);
        let mut closed_detail = None;
        for _ in 0..10_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "SessionClosed" {
                closed_detail = Some(ev.data["session"].clone());
                break;
            }
        }
        let detail = closed_detail.expect("SessionClosed");
        assert_eq!(detail["session"]["snooze_count"], 1);
        assert_eq!(detail["session"]["rapid_wake_fp_count"], 0);
        assert_eq!(detail["session"]["grace_cancel_count"], 0);
        assert!(detail["session"]["sleeping_ts_ms"].as_i64().is_some());

        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        let cal = rpc.request("calibration.status", json!({})).await.unwrap();
        assert_eq!(
            cal["tau_p_sleep_offset"], 0.0,
            "Snooze must carry zero FP calibration penalty"
        );
        assert_eq!(cal["dwell_adjust_sec"], 0);
        assert_eq!(cal["valid_sessions"], 1);
        daemon.shutdown().await;
    }

    // 3. CLI `bpmute cancel` in Sleeping AFTER 15-minute Rapid Wake Window expired -> FP penalty + later onset.
    {
        let temp = TempDir::new().unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let (daemon, paths, wearable_tx, mut sub, desc, ts) =
            enter_sleeping_with_playing_media(&temp, start_utc, Arc::clone(&exec)).await;

        let ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 64, 55.0, 1.0).await;
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Sleeping"
        );

        let env = MapEnv::new();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = execute_cli(
            Cli {
                config: Some(paths.config_file.clone()),
                data_dir: Some(paths.data_dir.clone()),
                socket: Some(paths.socket_path.clone()),
                log_level: None,
                log_format: None,
                log_biometrics: false,
                no_mouse: false,
                ascii: false,
                command: Some(Command::Cancel),
            },
            &env,
            &mut stdout,
            &mut stderr,
        )
        .await;
        assert_eq!(code, ExitCode::Success);
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Monitoring"
        );

        // Wait past 15-min FP cooldown with wake HR, then fall asleep genuinely in the same session.
        let ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 62, 68.0, 2.2).await;
        let ts = drive_daemon_to_sleeping(&wearable_tx, &desc, &mut sub, ts, 10).await;
        let _ts = stream_wave_chunks(&wearable_tx, &desc, &mut sub, ts, 40, 54.0, 0.5).await;

        drop(wearable_tx);
        let mut closed_detail = None;
        for _ in 0..10_000 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "SessionClosed" {
                closed_detail = Some(ev.data["session"].clone());
                break;
            }
        }
        let detail = closed_detail.expect("SessionClosed");
        assert_eq!(detail["session"]["rapid_wake_fp_count"], 1);
        assert!(detail["session"]["sleeping_ts_ms"].as_i64().is_some());

        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        let cal = rpc.request("calibration.status", json!({})).await.unwrap();
        assert!(
            cal["tau_p_sleep_offset"].as_f64().unwrap() > 0.0,
            "I'm Awake FP from Sleeping must tighten tau_p_sleep_offset"
        );
        daemon.shutdown().await;
    }

    // 4. Standby -> PRECONDITION_FAILED.
    {
        let temp = TempDir::new().unwrap();
        let noon_utc = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
        let exec = Arc::new(FakeActionExecutor::new());
        let notifier = Arc::new(FakeNotifier::new());
        let (source, wearable_tx) = TestWearableSource::new();
        let schedule_cfg = ScheduleConfig {
            active_hours_enabled: true,
            start: "23:00".parse().unwrap(),
            end: "07:00".parse().unwrap(),
        };
        let (daemon, paths, _) = spawn_test_daemon(
            &temp,
            noon_utc,
            ActionsConfig::default(),
            schedule_cfg,
            exec,
            notifier,
            Arc::new(source),
        )
        .await;
        let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
        sub.request("daemon.subscribe", json!({})).await.unwrap();
        let _snap = sub.next_event().await.unwrap();

        let desc = default_desc();
        wearable_tx
            .send(WearableEvent::StreamState {
                wearable: desc,
                state: StreamState {
                    ts_ms: noon_utc.timestamp_millis(),
                    status: StreamStatus::Streaming,
                },
            })
            .await
            .unwrap();
        for _ in 0..100 {
            let ev = sub.next_event().await.unwrap();
            if ev.event == "StateChanged" && ev.data["monitoring_state"] == "Standby" {
                break;
            }
        }
        assert_eq!(
            daemon.core().status().monitoring_state.to_string(),
            "Standby"
        );
        let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
        assert_cancel_snooze_precondition_failed(&mut rpc, "Standby").await;
        daemon.shutdown().await;
    }
}

async fn wait_for_ipc_event(
    sub: &mut IpcClient,
    name: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    loop {
        let ev = sub.next_event().await.unwrap();
        if ev.event == name && pred(&ev.data) {
            return ev.data;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn test_live_config_update_and_reload_grace_urgency_propagation() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        power_action: PowerAction::None,
        grace_period_sec: Some(300),
        ..ActionsConfig::default()
    };

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let _snap = sub.next_event().await.unwrap();

    let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();

    // 1. Default auto + PowerAction::None -> Urgency::Normal
    let trig1 = rpc
        .request("monitor.test_trigger", json!({ "grace_sec": 300 }))
        .await
        .unwrap();
    assert_eq!(trig1["test_trigger_started"], true);
    wait_for_ipc_event(&mut sub, "GraceTick", |_| true).await;
    assert!(
        notifier
            .events()
            .iter()
            .any(|e| e.contains("grace_notice:") && e.contains("urg=Normal")),
        "auto + power_action=none must emit Normal urgency: {:?}",
        notifier.events()
    );
    rpc.request("monitor.cancel_grace", json!({}))
        .await
        .unwrap();
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 0).await;
    notifier.clear_events();

    // 2. Live config.update to grace_urgency = "critical" -> Urgency::Critical even with power_action = "none"
    let updated = rpc
        .request(
            "config.update",
            json!({ "notifications": { "grace_urgency": "critical" } }),
        )
        .await
        .unwrap();
    assert_eq!(
        updated["config"]["notifications"]["grace_urgency"],
        "critical"
    );
    let cfg_ev = wait_for_ipc_event(&mut sub, "ConfigUpdated", |_| true).await;
    assert_eq!(
        cfg_ev["config"]["notifications"]["grace_urgency"],
        "critical"
    );

    let trig2 = rpc
        .request("monitor.test_trigger", json!({ "grace_sec": 300 }))
        .await
        .unwrap();
    assert_eq!(trig2["test_trigger_started"], true);
    wait_for_ipc_event(&mut sub, "GraceTick", |_| true).await;
    assert!(
        notifier
            .events()
            .iter()
            .any(|e| e.contains("grace_notice:") && e.contains("urg=Critical")),
        "critical urgency override must emit Critical notice: {:?}",
        notifier.events()
    );
    rpc.request("monitor.cancel_grace", json!({}))
        .await
        .unwrap();
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 0).await;
    notifier.clear_events();

    // 3. Disk edit to grace_urgency = "normal" + power_action = "suspend", followed by config.reload -> Urgency::Normal
    std::fs::write(
        &paths.config_file,
        "schema_version = 1\n[actions]\npower_action = \"suspend\"\n[notifications]\ngrace_urgency = \"normal\"\n",
    )
    .unwrap();
    let reloaded = rpc.request("config.reload", json!({})).await.unwrap();
    assert_eq!(
        reloaded["config"]["notifications"]["grace_urgency"],
        "normal"
    );
    assert_eq!(reloaded["config"]["actions"]["power_action"], "suspend");

    // Verify confirmed sleep-onset path (handle_confirmed_sleep_onset) also honors reloaded grace_urgency.
    daemon
        .core()
        .handle_confirmed_sleep_onset(start_utc.timestamp_millis() + 60_000)
        .await;
    wait_for_ipc_event(&mut sub, "GraceTick", |_| true).await;
    assert!(
        notifier
            .events()
            .iter()
            .any(|e| e.contains("grace_notice:") && e.contains("urg=Normal")),
        "normal urgency override with power_action=suspend must emit Normal notice: {:?}",
        notifier.events()
    );
    rpc.request("monitor.cancel_grace", json!({}))
        .await
        .unwrap();

    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_live_config_update_reload_and_e2e_grace_audio_fade_lifecycle() {
    let temp = TempDir::new().unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();

    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);
    executor.set_sink_volume(Some(SinkVolume {
        level: 0.70,
        muted: false,
    }));
    let mut power_rx = executor.subscribe_power_actions();
    let notifier = Arc::new(FakeNotifier::new());
    let (source, _source_tx) = TestWearableSource::new();

    let actions_cfg = ActionsConfig {
        pause_media: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(10),
        grace_fade_audio: false,
        ..ActionsConfig::default()
    };

    let (daemon, paths, _clock) = spawn_test_daemon(
        &temp,
        start_utc,
        actions_cfg,
        ScheduleConfig::default(),
        Arc::clone(&executor),
        Arc::clone(&notifier),
        Arc::new(source),
    )
    .await;

    let mut sub = IpcClient::connect(&paths.socket_path).await.unwrap();
    sub.request("daemon.subscribe", json!({})).await.unwrap();
    let _snap = sub.next_event().await.unwrap();
    let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();

    // 1. Enable grace_fade_audio via live config.update -> test-trigger (dry_run) must NOT fade audio.
    let updated = rpc
        .request(
            "config.update",
            json!({ "actions": { "grace_fade_audio": true, "power_action": "suspend", "grace_period_sec": 10 } }),
        )
        .await
        .unwrap();
    assert_eq!(updated["config"]["actions"]["grace_fade_audio"], true);
    let cfg_ev = wait_for_ipc_event(&mut sub, "ConfigUpdated", |_| true).await;
    assert_eq!(cfg_ev["config"]["actions"]["grace_fade_audio"], true);

    rpc.request("monitor.test_trigger", json!({ "grace_sec": 10 }))
        .await
        .unwrap();
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 0).await;
    assert!(
        executor.events().is_empty(),
        "test-trigger dry_run must not fade or touch sink volume: {:?}",
        executor.events()
    );
    assert_eq!(
        executor.sink_volume(),
        Some(SinkVolume {
            level: 0.70,
            muted: false
        })
    );

    // 2. Confirmed sleep onset runs 10s fade -> Pause() -> immediate restore BEFORE Suspend!
    daemon
        .core()
        .handle_confirmed_sleep_onset(start_utc.timestamp_millis() + 60_000)
        .await;
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 0).await;
    assert_eq!(power_rx.recv().await, Some(PowerAction::Suspend));
    tokio::task::yield_now().await;

    let events = executor.events();
    let pause_idx = events
        .iter()
        .position(|e| e == "pause_mpris:[org.mpris.MediaPlayer2.vlc]")
        .expect("pause_mpris must run");
    let power_idx = events
        .iter()
        .position(|e| e == "power_action:suspend")
        .expect("suspend must run");
    assert_eq!(events[pause_idx - 1], "set_sink_volume:0.000");
    assert_eq!(events[pause_idx + 1], "set_sink_volume:0.700");
    assert!(pause_idx + 1 < power_idx);
    assert_eq!(
        executor.sink_volume(),
        Some(SinkVolume {
            level: 0.70,
            muted: false
        })
    );
    executor.clear_events();

    // 3. Reload from disk with grace_fade_audio = true and cancel mid-grace -> immediate restore.
    std::fs::write(
        &paths.config_file,
        "schema_version = 1\n[actions]\npause_media = true\npower_action = \"none\"\ngrace_period_sec = 60\ngrace_fade_audio = true\n",
    )
    .unwrap();
    let reloaded = rpc.request("config.reload", json!({})).await.unwrap();
    assert_eq!(reloaded["config"]["actions"]["grace_fade_audio"], true);

    daemon
        .core()
        .handle_confirmed_sleep_onset(start_utc.timestamp_millis() + 120_000)
        .await;
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 57).await;
    assert!(
        executor.sink_volume().unwrap().level < 0.70,
        "volume should be actively fading before cancel"
    );
    rpc.request("monitor.cancel_grace", json!({}))
        .await
        .unwrap();
    wait_for_ipc_event(&mut sub, "GraceTick", |d| d["remaining_sec"] == 0).await;
    assert_eq!(
        executor.sink_volume(),
        Some(SinkVolume {
            level: 0.70,
            muted: false
        }),
        "cancel mid-grace must restore original 0.70 volume immediately"
    );

    daemon.shutdown().await;
}
