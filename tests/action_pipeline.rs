use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use tempfile::TempDir;

use bpmute::actions::SystemActionExecutor;
use bpmute::actions::fake::{FakeActionExecutor, FakeNotifier};
use bpmute::actions::pipeline::{PipelineContext, PipelineResult, SleepActionPipeline};
use bpmute::actions::traits::{
    ActionExecutor, CommandOutput, PowerActionResult, SinkVolume, is_player_ignored,
};
use bpmute::config::{ActionsConfig, PowerAction};
use bpmute::daemon::{DaemonClock, VirtualClock};
use bpmute::paths::MapEnv;

#[tokio::test(start_paused = true)]
async fn test_pipeline_executes_in_exact_order_with_settle_delay() {
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    executor.set_available_players(&[
        "org.mpris.MediaPlayer2.vlc",
        "org.mpris.MediaPlayer2.spotify",
    ]);
    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);

    let config = ActionsConfig {
        pause_media: true,
        ignore_players: vec!["spotify".to_string()],
        custom_command: vec!["/bin/true".to_string()],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: true,
        lock_screen: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: false,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "018e3a24-1111-7000-8000-000000000001".to_string(),
        wearable_id: "018e3a24-2222-7000-8000-000000000002".to_string(),
        event: "sleep_trigger".to_string(),
        dry_run: false,
        restore_sink_volume: None,
    };

    let res = pipeline
        .execute(&ctx, &config)
        .await
        .expect("pipeline success");

    assert_eq!(res.paused_players, vec!["org.mpris.MediaPlayer2.vlc"]);
    assert!(res.command_executed);
    assert!(res.screen_locked);
    assert_eq!(res.power_action_result, Some(PowerActionResult::Executed));

    let events = executor.events();
    assert_eq!(
        events,
        vec![
            "pause_mpris:[org.mpris.MediaPlayer2.vlc]".to_string(),
            "custom_command:/bin/true".to_string(),
            "lock_screen".to_string(),
            "power_action:suspend".to_string(),
        ]
    );

    // Verify 1.5s settle delay occurred in virtual clock
    assert_eq!(clock.now_utc().timestamp_millis(), 1_700_000_001_500);
}

#[test]
fn test_ignore_players_matches_prefix_and_exact_case_insensitively() {
    let ignore_list = vec![
        "spotify".to_string(),
        "org.mpris.MediaPlayer2.chrome".to_string(),
    ];

    assert!(is_player_ignored(
        "org.mpris.MediaPlayer2.spotify",
        &ignore_list
    ));
    assert!(is_player_ignored(
        "org.mpris.MediaPlayer2.Spotify.instance123",
        &ignore_list
    ));
    assert!(is_player_ignored(
        "org.mpris.MediaPlayer2.chrome",
        &ignore_list
    ));
    assert!(is_player_ignored(
        "org.mpris.MediaPlayer2.chrome.instance42",
        &ignore_list
    ));
    assert!(!is_player_ignored(
        "org.mpris.MediaPlayer2.vlc",
        &ignore_list
    ));
    assert!(!is_player_ignored(
        "org.mpris.MediaPlayer2.firefox",
        &ignore_list
    ));
}

#[tokio::test(start_paused = true)]
async fn test_settle_delay_skipped_if_zero_players_paused_or_no_subsequent_steps() {
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    // 0 players playing
    executor.set_playing_players(&[]);

    let config = ActionsConfig {
        pause_media: true,
        ignore_players: vec![],
        custom_command: vec!["/bin/true".to_string()],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: false,
        lock_screen: false,
        power_action: PowerAction::None,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: false,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "s1".to_string(),
        wearable_id: "w1".to_string(),
        event: "sleep_trigger".to_string(),
        dry_run: false,
        restore_sink_volume: None,
    };

    let _ = pipeline.execute(&ctx, &config).await.unwrap();

    // No delay because 0 players were paused
    assert_eq!(clock.now_utc().timestamp_millis(), 1_700_000_000_000);
}

#[tokio::test(start_paused = true)]
async fn test_abort_on_hook_failure_vetoes_remaining_steps() {
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    executor.set_command_override(Ok(CommandOutput {
        exit_code: Some(1),
        success: false,
        stdout_truncated: String::new(),
        stderr_truncated: "command failed".to_string(),
    }));

    let config = ActionsConfig {
        pause_media: false,
        ignore_players: vec![],
        custom_command: vec!["/bin/false".to_string()],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: true,
        lock_screen: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: false,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "s1".to_string(),
        wearable_id: "w1".to_string(),
        event: "sleep_trigger".to_string(),
        dry_run: false,
        restore_sink_volume: None,
    };

    let res = pipeline.execute(&ctx, &config).await.unwrap();

    assert!(res.command_executed);
    // Vetoed: lock_screen and power_action should NOT have executed!
    assert!(!res.screen_locked);
    assert_eq!(res.power_action_result, None);

    let events = executor.events();
    assert_eq!(events, vec!["custom_command:/bin/false".to_string()]);
}

#[tokio::test(start_paused = true)]
async fn test_inhibitor_refusal_preserves_media_pause_and_emits_warning() {
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);
    executor.set_power_action_override(Ok(PowerActionResult::RefusedInhibited(
        "system upgrade in progress".to_string(),
    )));

    let config = ActionsConfig {
        pause_media: true,
        ignore_players: vec![],
        custom_command: vec![],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: false,
        lock_screen: false,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: false,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "s1".to_string(),
        wearable_id: "w1".to_string(),
        event: "sleep_trigger".to_string(),
        dry_run: false,
        restore_sink_volume: None,
    };

    let res = pipeline.execute(&ctx, &config).await.unwrap();

    // Preserved paused media
    assert_eq!(res.paused_players, vec!["org.mpris.MediaPlayer2.vlc"]);
    assert_eq!(
        res.power_action_result,
        Some(PowerActionResult::RefusedInhibited(
            "system upgrade in progress".to_string()
        ))
    );

    // Warning notification emitted with transient = false
    let notifier_events = notifier.events();
    assert!(
        notifier_events
            .iter()
            .any(|e| e.contains("transient=false") && e.contains("Sleep action inhibited"))
    );
}

#[tokio::test(start_paused = true)]
async fn test_dry_run_skips_all_executor_actions() {
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);

    let config = ActionsConfig {
        pause_media: true,
        ignore_players: vec![],
        custom_command: vec!["/bin/true".to_string()],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: true,
        lock_screen: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: false,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "s1".to_string(),
        wearable_id: "w1".to_string(),
        event: "dry_run".to_string(),
        dry_run: true,
        restore_sink_volume: Some(0.80),
    };

    let res = pipeline.execute(&ctx, &config).await.unwrap();

    assert_eq!(res, PipelineResult::default());
    assert!(executor.events().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_has_playing_players_without_side_effects() {
    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&[
        "org.mpris.MediaPlayer2.spotify",
        "org.mpris.MediaPlayer2.vlc",
    ]);

    // With ignore matching spotify
    let ignore = vec!["spotify".to_string()];
    let has_playing = executor.has_playing_players(&ignore).await.unwrap();
    assert!(has_playing, "vlc is still playing and not ignored");

    // Probing playing status must NOT generate pause_mpris events
    assert!(executor.events().is_empty());

    // When both are ignored
    let ignore_all = vec!["spotify".to_string(), "vlc".to_string()];
    let has_playing_ignored = executor.has_playing_players(&ignore_all).await.unwrap();
    assert!(!has_playing_ignored, "all playing players are ignored");
    assert!(executor.events().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_watch_mpris_resume_timeout_and_trigger() {
    let executor = Arc::new(FakeActionExecutor::new());

    // 1) Test 900s (15 min) Rapid Wake Window timeout completes with false
    let ex_clone = Arc::clone(&executor);
    let watch_handle = tokio::spawn(async move {
        ex_clone
            .watch_mpris_resume(&["org.mpris.MediaPlayer2.vlc".to_string()])
            .await
    });

    tokio::time::sleep(std::time::Duration::from_secs(901)).await;
    let resumed = watch_handle.await.unwrap();
    assert!(!resumed, "expected 900s timeout to return false");

    // 2) Test trigger_mpris_resume causes watch to return true
    let executor2 = Arc::new(FakeActionExecutor::new());
    let ex_clone2 = Arc::clone(&executor2);
    let watch_handle2 = tokio::spawn(async move {
        ex_clone2
            .watch_mpris_resume(&["org.mpris.MediaPlayer2.vlc".to_string()])
            .await
    });

    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    executor2.trigger_mpris_resume();
    let resumed2 = watch_handle2.await.unwrap();
    assert!(resumed2, "expected triggered resume to return true");
}

fn write_fake_bin(dir: &std::path::Path, name: &str, body: &str) {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn test_system_sink_volume_wpctl_read_write_and_muted() {
    let temp = TempDir::new().unwrap();
    let state_file = temp.path().join("vol_state");
    let log_file = temp.path().join("calls.log");
    fs::write(&state_file, "0.65 [MUTED]\n").unwrap();

    write_fake_bin(
        temp.path(),
        "wpctl",
        &format!(
            "#!/bin/sh\necho \"wpctl $*\" >> \"{}\"\ncase \"$1\" in\n  get-volume)\n    [ \"$2\" = \"@DEFAULT_AUDIO_SINK@\" ] || exit 2\n    IFS= read -r cur < \"{}\"\n    printf 'Volume: %s\\n' \"$cur\"\n    ;;\n  set-volume)\n    [ \"$2\" = \"@DEFAULT_AUDIO_SINK@\" ] || exit 2\n    printf '%s\\n' \"$3\" > \"{}\"\n    ;;\n  *) exit 1 ;;\nesac\n",
            log_file.display(),
            state_file.display(),
            state_file.display()
        ),
    );

    let env = Arc::new(MapEnv::new().with("PATH", temp.path().to_string_lossy().into_owned()));
    let exec = SystemActionExecutor::new().with_env(env);

    let v1 = exec
        .get_default_sink_volume()
        .await
        .expect("wpctl should read muted volume");
    assert_eq!(
        v1,
        SinkVolume {
            level: 0.65,
            muted: true
        }
    );

    fs::write(&state_file, "0.75\n").unwrap();
    let v2 = exec
        .get_default_sink_volume()
        .await
        .expect("wpctl should read unmuted volume");
    assert_eq!(
        v2,
        SinkVolume {
            level: 0.75,
            muted: false
        }
    );

    assert!(exec.set_default_sink_volume(0.42).await);
    let written = fs::read_to_string(&state_file).unwrap();
    assert_eq!(written.trim(), "0.42");
    let log = fs::read_to_string(&log_file).unwrap();
    assert!(log.contains("wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.42"));
}

#[tokio::test]
async fn test_system_sink_volume_falls_back_from_failing_or_missing_wpctl_to_pactl() {
    // 1. Missing wpctl -> uses pactl
    let temp_missing = TempDir::new().unwrap();
    let state_pct = temp_missing.path().join("pct");
    let log_file = temp_missing.path().join("pactl.log");
    fs::write(&state_pct, "68\n").unwrap();

    write_fake_bin(
        temp_missing.path(),
        "pactl",
        &format!(
            "#!/bin/sh\necho \"pactl $*\" >> \"{}\"\ncase \"$1\" in\n  get-sink-volume)\n    [ \"$2\" = \"@DEFAULT_SINK@\" ] || exit 2\n    IFS= read -r pct < \"{}\"\n    printf 'Volume: front-left: 44564 /  %s%% / -10.00 dB,   front-right: 44564 /  %s%% / -10.00 dB\\n' \"$pct\" \"$pct\"\n    ;;\n  get-sink-mute)\n    [ \"$2\" = \"@DEFAULT_SINK@\" ] || exit 2\n    printf 'Mute: no\\n'\n    ;;\n  set-sink-volume)\n    [ \"$2\" = \"@DEFAULT_SINK@\" ] || exit 2\n    printf '%s\\n' \"${{3%%%}}\" > \"{}\"\n    ;;\n  *) exit 1 ;;\nesac\n",
            log_file.display(),
            state_pct.display(),
            state_pct.display()
        ),
    );

    let env_missing =
        Arc::new(MapEnv::new().with("PATH", temp_missing.path().to_string_lossy().into_owned()));
    let exec_missing = SystemActionExecutor::new().with_env(env_missing);

    let vol = exec_missing
        .get_default_sink_volume()
        .await
        .expect("pactl fallback should read volume");
    assert!((vol.level - 0.68).abs() < 1e-6);
    assert!(!vol.muted);
    assert!(exec_missing.set_default_sink_volume(0.35).await);
    assert_eq!(fs::read_to_string(&state_pct).unwrap().trim(), "35");

    // 2. Failing wpctl (e.g. PipeWire unreachable) -> falls back to pactl
    let temp_fail = TempDir::new().unwrap();
    let state_fail = temp_fail.path().join("pct");
    fs::write(&state_fail, "50\n").unwrap();
    write_fake_bin(
        temp_fail.path(),
        "wpctl",
        "#!/bin/sh\necho 'Could not connect to PipeWire' >&2\nexit 1\n",
    );
    write_fake_bin(
        temp_fail.path(),
        "pactl",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  get-sink-volume)\n    IFS= read -r pct < \"{}\"\n    printf 'Volume: mono: 32768 /  %s%% / -18.00 dB\\n' \"$pct\"\n    ;;\n  get-sink-mute)\n    printf 'Mute: yes\\n'\n    ;;\n  set-sink-volume)\n    printf '%s\\n' \"${{3%%%}}\" > \"{}\"\n    ;;\nesac\n",
            state_fail.display(),
            state_fail.display()
        ),
    );
    let env_fail =
        Arc::new(MapEnv::new().with("PATH", temp_fail.path().to_string_lossy().into_owned()));
    let exec_fail = SystemActionExecutor::new().with_env(env_fail);
    let vol_fail = exec_fail
        .get_default_sink_volume()
        .await
        .expect("pactl fallback on wpctl failure");
    assert!((vol_fail.level - 0.50).abs() < 1e-6);
    assert!(vol_fail.muted);
}

#[tokio::test]
async fn test_system_sink_volume_degrades_silently_when_missing_or_timed_out() {
    // 1. Neither wpctl nor pactl in stripped MapEnv PATH -> silent no-op
    let empty_dir = TempDir::new().unwrap();
    let env_empty =
        Arc::new(MapEnv::new().with("PATH", empty_dir.path().to_string_lossy().into_owned()));
    let exec_empty = SystemActionExecutor::new().with_env(env_empty);
    assert_eq!(exec_empty.get_default_sink_volume().await, None);
    assert!(!exec_empty.set_default_sink_volume(0.5).await);

    // 2. Hanging wpctl exceeds bounded timeout and falls back to pactl (or returns None if pactl also missing)
    let hang_dir = TempDir::new().unwrap();
    write_fake_bin(hang_dir.path(), "wpctl", "#!/bin/sh\nexec /bin/sleep 5\n");
    write_fake_bin(
        hang_dir.path(),
        "pactl",
        "#!/bin/sh\ncase \"$1\" in\n  get-sink-volume) printf 'Volume: mono: 65536 / 100%% / 0 dB\\n' ;;\n  get-sink-mute) printf 'Mute: no\\n' ;;\n  set-sink-volume) exit 0 ;;\nesac\n",
    );
    let env_hang =
        Arc::new(MapEnv::new().with("PATH", hang_dir.path().to_string_lossy().into_owned()));
    let exec_hang = SystemActionExecutor::new()
        .with_env(env_hang)
        .with_audio_timeout(Duration::from_millis(100));
    let vol = exec_hang
        .get_default_sink_volume()
        .await
        .expect("timed-out wpctl should fall back to pactl");
    assert_eq!(vol.level, 1.0);
    assert!(!vol.muted);
}

#[tokio::test(start_paused = true)]
async fn test_pipeline_restores_sink_volume_immediately_after_pause_before_settle_and_power_action()
{
    let clock = Arc::new(VirtualClock::starting_at(
        DateTime::from_timestamp_millis(1_700_000_000_000).unwrap(),
    ));
    let executor = Arc::new(FakeActionExecutor::new());
    let notifier = Arc::new(FakeNotifier::new());

    executor.set_playing_players(&["org.mpris.MediaPlayer2.vlc"]);
    executor.set_sink_volume(Some(SinkVolume {
        level: 0.0,
        muted: false,
    }));

    let config = ActionsConfig {
        pause_media: true,
        ignore_players: vec![],
        custom_command: vec!["/bin/true".to_string()],
        custom_command_timeout_sec: 10,
        abort_on_hook_failure: true,
        lock_screen: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(30),
        snooze_duration_min: 30,
        dry_run: false,
        strict_idle_backend: false,
        grace_fade_audio: true,
    };

    let pipeline = SleepActionPipeline::new(
        Arc::clone(&executor) as Arc<dyn bpmute::actions::traits::ActionExecutor>,
        Arc::clone(&notifier) as Arc<dyn bpmute::actions::traits::Notifier>,
        Arc::clone(&clock) as Arc<dyn DaemonClock>,
    );

    let ctx = PipelineContext {
        session_id: "s1".to_string(),
        wearable_id: "w1".to_string(),
        event: "sleep_trigger".to_string(),
        dry_run: false,
        restore_sink_volume: Some(0.75),
    };

    pipeline.execute(&ctx, &config).await.unwrap();

    assert_eq!(
        executor.events(),
        vec![
            "pause_mpris:[org.mpris.MediaPlayer2.vlc]".to_string(),
            "set_sink_volume:0.750".to_string(),
            "custom_command:/bin/true".to_string(),
            "lock_screen".to_string(),
            "power_action:suspend".to_string(),
        ]
    );
    assert_eq!(
        executor.sink_volume(),
        Some(SinkVolume {
            level: 0.75,
            muted: false
        })
    );
}
