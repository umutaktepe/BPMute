mod common;
use common::tui::*;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use clap::Parser;
use crossterm::event::KeyCode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;

use bpmute::actions::fake::FakeActionExecutor;
use bpmute::actions::traits::{ActionExecutor, GracePhase, PowerActionResult};
use bpmute::calibration::{BoundaryReason, CalibrationBoundaryRecord, FeedbackVerdict};
use bpmute::cli::args::Cli;
use bpmute::cli::execute_cli;
use bpmute::config::{ActionsConfig, CliOverrides, LoadedConfig, PowerAction, ScheduleConfig};
use bpmute::daemon::{DaemonHandle, DaemonOptions, VirtualClock};
use bpmute::exit_code::ExitCode;
use bpmute::ipc::IpcClient;
use bpmute::ipc::protocol::{
    AlertSeverity, DaemonAlert, DiscoveredWearable, HrSampleEvent, MonitoringState, PauseMode,
    PauseParams, alert_ids,
};
use bpmute::paths::MapEnv;
use bpmute::sleep_engine::{
    CalibrationMaturity, ContactStatus, DetectorState, Epoch, EpochFeatures, SessionEndReason,
    StreamStatus,
};
use bpmute::storage::SessionStatus;
use bpmute::tui::{
    GraceState, IpcEvent, ModalState, PairingPromptModalState, Tab, Theme, TuiApp, TuiCommand,
    TuiEvent, UnenrollButton,
};

#[tokio::test(start_paused = true)]
async fn test_cli_tui_flags_are_scoped_and_80x24_baseline_renders_cleanly() {
    // Bare `bpmute --no-mouse --ascii` parses cleanly with no subcommand
    let cli = Cli::try_parse_from(["bpmute", "--no-mouse", "--ascii"]).unwrap();
    assert!(cli.no_mouse);
    assert!(cli.ascii);
    assert!(cli.command.is_none());

    // Subcommand trailing TUI flags must be rejected by clap
    assert!(Cli::try_parse_from(["bpmute", "status", "--ascii"]).is_err());
    assert!(Cli::try_parse_from(["bpmute", "daemon", "--no-mouse"]).is_err());

    // Leading TUI flags paired with a subcommand must return UsageOrConfigError
    let temp = TempDir::new().unwrap();
    let (_, env) = make_test_paths(&temp);
    let bad_cli = Cli::try_parse_from(["bpmute", "--ascii", "status"]).unwrap();
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let code = execute_cli(bad_cli, &env, &mut out_buf, &mut err_buf).await;
    assert_eq!(code, ExitCode::UsageOrConfigError);

    // 80x24 Dashboard baseline with active wearable, schedule, calibration maturity, and dry-run
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.monitoring_state = MonitoringState::Monitoring;
    app.calibration_maturity = CalibrationMaturity::Calibrated;
    app.armed = true;
    app.dry_run = true;
    app.latest_bpm = Some(64.0);
    app.latest_p_sleep = Some(0.24);
    let mut status = make_daemon_status(ScheduleConfig {
        active_hours_enabled: true,
        ..ScheduleConfig::default()
    });
    status.pid = 1;
    status.dry_run = true;
    status.idle_backend = Some("ext-idle-notify".into());
    status.playing_players_count = Some(1);
    app.daemon_status = Some(status);
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(88),
        Some("Chest"),
    )];

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out = buffer_to_string(terminal.backend().buffer());

    assert!(out.contains("1:Dashboard"));
    assert!(out.contains("2:History"));
    assert!(out.contains("3:Wearables"));
    assert!(out.contains("4:Settings"));
    assert!(out.contains("64"));
    assert!(out.contains("Sleep State"));
    assert!(out.contains("Wearable: Polar H10 (88%)"));
    assert!(!out.contains("Device:"), "Must not use avoided term Device");
    assert!(out.contains("Streaming | Calibrated"));
    assert!(out.contains("Armed [DRY] | 22:00-08:00"));
    assert!(out.contains("[1-4] Tabs"));
    assert!(out.contains("[?] Help"));
    assert!(out.contains("[q] Quit"));

    // Navigation shortcuts: 1-4, Tab, BackTab, h/l, Left/Right, ?, Esc, q
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('2'))));
    assert_eq!(app.active_tab, Tab::History);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(buffer_to_string(terminal.backend().buffer()).contains("Monitoring Sessions"));

    app.handle_event(TuiEvent::Key(key(KeyCode::Char('3'))));
    assert_eq!(app.active_tab, Tab::Wearables);
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('4'))));
    assert_eq!(app.active_tab, Tab::Settings);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(buffer_to_string(terminal.backend().buffer()).contains("System Settings & Storage"));

    app.handle_event(TuiEvent::Key(key(KeyCode::Char('1'))));
    assert_eq!(app.active_tab, Tab::Dashboard);
    app.handle_event(TuiEvent::Key(key(KeyCode::Tab)));
    assert_eq!(app.active_tab, Tab::History);
    app.handle_event(TuiEvent::Key(key(KeyCode::BackTab)));
    assert_eq!(app.active_tab, Tab::Dashboard);
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('l'))));
    assert_eq!(app.active_tab, Tab::History);
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('h'))));
    assert_eq!(app.active_tab, Tab::Dashboard);
    app.handle_event(TuiEvent::Key(key(KeyCode::Right)));
    assert_eq!(app.active_tab, Tab::History);
    app.handle_event(TuiEvent::Key(key(KeyCode::Left)));
    assert_eq!(app.active_tab, Tab::Dashboard);

    app.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    assert_eq!(app.modal, ModalState::Help);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(
        buffer_to_string(terminal.backend().buffer()).contains("BPMute Keyboard & Mouse Shortcuts")
    );
    app.handle_event(TuiEvent::Key(key(KeyCode::Esc)));
    assert_eq!(app.modal, ModalState::None);

    app.handle_event(TuiEvent::Key(key(KeyCode::Char('q'))));
    assert!(app.should_quit);
}

#[test]
fn test_mouse_tab_clicks_grace_banner_buttons_and_no_mouse() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.grace_state = Some(GraceState {
        session_id: "s-1".into(),
        remaining_sec: 45,
        total_sec: 60,
        planned_actions: vec!["Pause Media".into(), "Suspend".into()],
        dry_run: false,
        phase: GracePhase::Countdown,
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // Click each tab using visually rendered coordinates from TestBackend's buffer
    for (expected_tab, label) in [
        (Tab::Dashboard, "[1:Dashboard]"),
        (Tab::History, "[2:History]"),
        (Tab::Wearables, "[3:Wearables]"),
        (Tab::Settings, "[4:Settings]"),
    ] {
        let (col, row) = find_text_coords(terminal.backend().buffer(), label)
            .unwrap_or_else(|| panic!("rendered buffer missing tab {label}"));
        app.handle_event(mouse_left_click(col + 1, row));
        assert_eq!(app.active_tab, expected_tab);
    }

    // Rendering below 60x18 clears the interactive HitMap so stale tab clicks cannot fire
    let (settings_col, settings_row) =
        find_text_coords(terminal.backend().buffer(), "[4:Settings]").unwrap();
    let (dash_col, dash_row) =
        find_text_coords(terminal.backend().buffer(), "[1:Dashboard]").unwrap();
    let mut terminal_small = Terminal::new(TestBackend::new(55, 15)).unwrap();
    terminal_small
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    app.handle_event(mouse_left_click(dash_col + 1, dash_row));
    assert_eq!(
        app.active_tab,
        Tab::Settings,
        "Clicks while below 60x18 resize notice must not hit stale background tabs"
    );

    // Resizing back to >= 60x18 and re-rendering restores accurate tab hit targets
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    app.handle_event(mouse_left_click(dash_col + 1, dash_row));
    assert_eq!(app.active_tab, Tab::Dashboard);
    app.handle_event(mouse_left_click(settings_col + 1, settings_row));
    assert_eq!(app.active_tab, Tab::Settings);

    // Click [c] Cancel and [s] Snooze on the Grace banner (row 1) at 80 cols (< 96)
    let buf_80 = terminal.backend().buffer();
    let (cancel_col, cancel_row) = find_text_coords(buf_80, "[c] Cancel").unwrap();
    let (snooze_col, snooze_row) = find_text_coords(buf_80, "[s] Snooze").unwrap();
    let cancel_cmd = app.handle_event(mouse_left_click(cancel_col + 1, cancel_row));
    assert_eq!(cancel_cmd, Some(TuiCommand::CancelGrace));

    let snooze_cmd = app.handle_event(mouse_left_click(snooze_col + 1, snooze_row));
    assert_eq!(
        snooze_cmd,
        Some(TuiCommand::SnoozeGrace(None)),
        "Clicking [s] Snooze on the 80-col banner must dispatch SnoozeGrace"
    );

    // Click [c] Cancel (I'm Awake) and [s] Snooze on the Grace banner at 104 cols (>= 96)
    let mut terminal_wide = Terminal::new(TestBackend::new(104, 24)).unwrap();
    terminal_wide
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_wide = terminal_wide.backend().buffer();
    let (wide_cancel_col, wide_cancel_row) =
        find_text_coords(buf_wide, "[c] Cancel (I'm Awake)").unwrap();
    let (wide_snooze_col, wide_snooze_row) = find_text_coords(buf_wide, "[s] Snooze").unwrap();
    // Click near the end of "(I'm Awake)" to verify the full rendered label is hit-tested
    assert_eq!(
        app.handle_event(mouse_left_click(wide_cancel_col + 18, wide_cancel_row)),
        Some(TuiCommand::CancelGrace)
    );
    assert_eq!(
        app.handle_event(mouse_left_click(wide_snooze_col + 2, wide_snooze_row)),
        Some(TuiCommand::SnoozeGrace(None))
    );

    // Disconnected offline banner must not expose Grace Period controls
    app.daemon_connected = false;
    terminal_wide
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(wide_cancel_col + 1, wide_cancel_row)),
        None
    );
    assert_eq!(
        app.handle_event(mouse_left_click(wide_snooze_col + 1, wide_snooze_row)),
        None
    );
    app.daemon_connected = true;

    let sample_wearables = vec![
        make_wearable(
            "w-1",
            "AA:BB:CC:11:22:01",
            Some("Strap 1"),
            StreamStatus::Streaming,
            Some(90),
            None,
        ),
        make_wearable(
            "w-2",
            "AA:BB:CC:11:22:02",
            Some("Strap 2"),
            StreamStatus::Disconnected,
            Some(70),
            None,
        ),
    ];

    // --no-mouse suppresses all mouse events (clicks and wheel)
    let mut app_no_mouse = TuiApp::new(true, false, false);
    app_no_mouse.daemon_connected = true;
    app_no_mouse.grace_state = app.grace_state.clone();
    app_no_mouse.enrolled_wearables = sample_wearables.clone();
    let mut terminal_no_mouse = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal_no_mouse
        .draw(|f| app_no_mouse.render(f.area(), f.buffer_mut()))
        .unwrap();
    let nm_buf = terminal_no_mouse.backend().buffer();
    let (wear_col, wear_row) = find_text_coords(nm_buf, "[3:Wearables]").unwrap();
    let (nm_cancel_col, nm_cancel_row) = find_text_coords(nm_buf, "[c] Cancel").unwrap();
    app_no_mouse.handle_event(mouse_left_click(wear_col + 1, wear_row));
    assert_eq!(app_no_mouse.active_tab, Tab::Dashboard);
    assert_eq!(
        app_no_mouse.handle_event(mouse_left_click(nm_cancel_col + 1, nm_cancel_row)),
        None
    );
    app_no_mouse.active_tab = Tab::Wearables;
    terminal_no_mouse
        .draw(|f| app_no_mouse.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (table_col, table_row) =
        find_text_coords(terminal_no_mouse.backend().buffer(), "Strap 1").unwrap();
    app_no_mouse.handle_event(mouse_scroll_down(table_col, table_row));
    assert_eq!(app_no_mouse.selected_wearable_idx, 0);

    // Wearables scroll containment + modal shadowing across clicks and wheel events
    app.enrolled_wearables = sample_wearables;
    let (wear_tab_col, wear_tab_row) =
        find_text_coords(terminal.backend().buffer(), "[3:Wearables]").unwrap();
    app.handle_event(mouse_left_click(wear_tab_col + 1, wear_tab_row));
    assert_eq!(app.active_tab, Tab::Wearables);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (w_table_col, w_table_row) =
        find_text_coords(terminal.backend().buffer(), "Strap 1").unwrap();
    // Scrolling outside the table (on the header row) must not scroll Wearables
    app.handle_event(mouse_scroll_down(wear_tab_col, wear_tab_row));
    assert_eq!(
        app.selected_wearable_idx, 0,
        "Wheel events outside the Wearables table must not move selection"
    );

    // Scrolling inside the rendered table moves selection
    app.handle_event(mouse_scroll_down(w_table_col, w_table_row));
    assert_eq!(app.selected_wearable_idx, 1);
    app.handle_event(mouse_scroll_up(w_table_col, w_table_row));
    assert_eq!(app.selected_wearable_idx, 0);

    // Active modal (Help) shadows all background header, banner, and scroll targets
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    assert_eq!(app.modal, ModalState::Help);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(dash_col + 1, dash_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Wearables);
    assert_eq!(
        app.handle_event(mouse_left_click(cancel_col + 1, cancel_row)),
        None
    );
    assert_eq!(
        app.handle_event(mouse_left_click(snooze_col + 1, snooze_row)),
        None
    );
    app.handle_event(mouse_scroll_down(w_table_col, w_table_row));
    assert_eq!(
        app.selected_wearable_idx, 0,
        "Active Help modal must shadow background Wearables wheel scroll"
    );

    // Close Help modal, redraw, and verify background targets recover
    app.handle_event(TuiEvent::Key(key(KeyCode::Esc)));
    assert_eq!(app.modal, ModalState::None);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // Active in-tab modal (EnrollmentModal) also shadows background tabs, banner, and scroll
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('e'))));
    assert!(matches!(app.modal, ModalState::EnrollmentModal { .. }));
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(dash_col + 1, dash_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Wearables);
    assert_eq!(
        app.handle_event(mouse_left_click(cancel_col + 1, cancel_row)),
        None
    );
    app.handle_event(mouse_scroll_down(w_table_col, w_table_row));
    assert_eq!(
        app.selected_wearable_idx, 0,
        "Active EnrollmentModal must shadow background Wearables wheel scroll"
    );
    app.handle_event(TuiEvent::Key(key(KeyCode::Esc)));
    assert_eq!(app.modal, ModalState::None);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(cancel_col + 1, cancel_row)),
        Some(TuiCommand::CancelGrace)
    );

    // Resize below 60x18 clears Wearables scroll hit region as well
    terminal_small
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    app.handle_event(mouse_scroll_down(w_table_col, w_table_row));
    assert_eq!(
        app.selected_wearable_idx, 0,
        "Wheel events below 60x18 resize notice must not scroll stale Wearables table"
    );
}

#[test]
fn test_responsive_resizing_limits_and_secondary_card_collapse() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        None,
    )];

    // Below 60x18: Resize notice
    let mut terminal_small = Terminal::new(TestBackend::new(55, 15)).unwrap();
    terminal_small
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_small = buffer_to_string(terminal_small.backend().buffer());
    assert!(out_small.contains("Terminal too small"));
    assert!(out_small.contains("55×15"));
    assert!(out_small.contains("60×18"));

    // Below 80 cols (e.g. 70x20): Secondary "Wearable & System" card collapses cleanly
    let mut terminal_compact = Terminal::new(TestBackend::new(70, 20)).unwrap();
    terminal_compact
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_compact = buffer_to_string(terminal_compact.backend().buffer());
    assert!(out_compact.contains("Live Heart Rate"));
    assert!(out_compact.contains("Sleep State"));
    assert!(!out_compact.contains("Wearable & System"));
}

#[test]
fn test_no_color_and_ascii_modes_with_live_sparkline() {
    // 1. Theme::from_env reads NO_COLOR from injected EnvSource
    let env_no_color = MapEnv::new().with("NO_COLOR", "1");
    let theme = Theme::from_env(&env_no_color, true);
    assert!(theme.no_color);
    assert!(theme.ascii);

    // 2. Test --ascii mode WITH an enrolled wearable + live HR + baselines so Sparkline renders!
    let mut app_ascii = TuiApp::new(false, true, true);
    app_ascii.daemon_connected = true;
    app_ascii.latest_bpm = Some(62.0);
    app_ascii.latest_p_sleep = Some(0.88);
    app_ascii.sparkline_data.quiet_wake_baseline = Some(72.0);
    app_ascii.sparkline_data.sleeping_hr = Some(58.0);
    app_ascii.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        Some("Chest"),
    )];
    for bpm in [74.0, 72.0, 69.0, 66.0, 63.0, 60.0, 58.0] {
        app_ascii.sparkline_data.push_sample(HrSampleEvent {
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
            wearable_id: "w-1".into(),
            session_id: None,
            ts_ms: 1_700_000_000_000,
        });
    }

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app_ascii.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out = buffer_to_string(terminal.backend().buffer());

    assert!(out.contains("* HR (live)"));
    assert!(out.contains("- QW (72)"));
    assert!(out.contains("- Sleep (58)"));
    assert!(
        out.is_ascii(),
        "--ascii mode output must be strictly 7-bit ASCII across the entire screen, got:\n{out}"
    );

    // Verify NO_COLOR keeps every cell at Color::Reset across Dashboard + Grace Banner + Offline
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let cell = &buf[(x, y)];
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
        }
    }
}

#[test]
fn test_hotkey_suspension_in_text_inputs() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.active_tab = Tab::Wearables;

    // 1. Rename modal
    app.modal = ModalState::RenameModal {
        wearable_id: "w-01".into(),
        current_alias: "Old".into(),
        input: "My ".into(),
    };
    assert!(app.is_input_focused());

    for c in ['1', '2', 'q', '?', 'h', 'l', 'd', 'p'] {
        app.handle_event(TuiEvent::Key(key(KeyCode::Char(c))));
    }
    assert_eq!(app.active_tab, Tab::Wearables);
    assert!(!app.should_quit);
    assert!(!app.is_diagnostics_open);

    app.handle_event(TuiEvent::Key(key(KeyCode::Backspace)));
    let cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Enter)));
    assert_eq!(
        cmd,
        Some(TuiCommand::WearableRename {
            id: "w-01".into(),
            alias: Some("My 12q?hld".into()),
        })
    );
    assert_eq!(app.modal, ModalState::None);

    // 2. Agent1 PinCode modal
    app.modal = ModalState::EnrollmentModal {
        scanning_remaining_ms: 20_000,
        selected_discovered_idx: 0,
        alias_input: String::new(),
        alias_focused: false,
        enrolling: true,
        error_message: None,
        pairing_prompt: Some(PairingPromptModalState::PinCode {
            wearable: "Polar H10".into(),
            input: String::new(),
        }),
    };
    assert!(app.is_input_focused());
    for c in ['0', '4', '1', 'q'] {
        app.handle_event(TuiEvent::Key(key(KeyCode::Char(c))));
    }
    assert!(!app.should_quit);
    assert_eq!(app.active_tab, Tab::Wearables);
    let cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Enter)));
    if let Some(TuiCommand::EnrollAuthReply(params)) = cmd {
        assert_eq!(params.confirmed, Some(true));
        assert_eq!(params.pincode.as_deref(), Some("041q"));
    } else {
        panic!("Expected EnrollAuthReply");
    }
    // EnrollmentModal remains open (enrolling: true) until OpCompleted arrives!
    assert!(matches!(
        app.modal,
        ModalState::EnrollmentModal {
            enrolling: true,
            pairing_prompt: None,
            ..
        }
    ));
}

#[test]
fn test_dashboard_diagnostics_units_and_pause_popover() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.idle_backend = Some("mutter-idle-monitor".into());
    app.playing_players_count = Some(2);
    app.latest_epoch = Some(Epoch {
        session_index: 1,
        ts_ms: 1_700_000_000_000,
        features: EpochFeatures {
            hr_bpm_60s: 58.0,
            z_hr: -1.4,
            hr_slope_4m: -0.45,
            r_var_120s: 0.38,
            ln_rmssd_60s: Some(3.21),
            delta_ln_rmssd_60s: Some(-0.2),
            rmssd_sdnn_120s: Some(0.78),
        },
        hrv_valid: true,
        rr_artifact_frac: 0.04,
        coverage: 1.0,
        flatline_stale: false,
        accumulators_frozen: false,
        baseline_mu_hr: 66.0,
        baseline_sigma_hr: 3.0,
        baseline_frozen: true,
        p_active_wake: 0.05,
        p_quiet_wake: 0.15,
        p_sleep: 0.80,
        state: DetectorState::Candidate,
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // Toggling diagnostics when connected issues RefreshStatus so player count updates
    let diag_cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Char('d'))));
    assert_eq!(diag_cmd, Some(TuiCommand::RefreshStatus));
    assert!(app.is_diagnostics_open);

    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out = buffer_to_string(terminal.backend().buffer());
    assert!(out.contains("Engine Diagnostics [d]"));
    assert!(
        out.contains("Slope:-0.45 bpm/m"),
        "hr_slope_4m must NOT be multiplied by 60"
    );
    assert!(out.contains("Var:0.38"));
    assert!(!out.contains("bpm²"), "R_var is dimensionless ratio");
    assert!(out.contains("ln(RMSSD):3.21"));
    assert!(out.contains("RMSSD/SDNN:0.78"));
    assert!(out.contains("SQI:0.96"));
    assert!(out.contains("mutter-idle-monitor"));
    assert!(out.contains("Playing MPRIS2 Players: 2"));

    // Pause popover
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('p'))));
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('j'))));
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('j'))));
    let cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Enter)));
    assert_eq!(
        cmd,
        Some(TuiCommand::Pause(PauseParams {
            mode: Some(PauseMode::Duration),
            duration_sec: Some(3600),
        }))
    );
}

#[test]
fn test_alert_strip_canonical_id_truncation_and_non_dismissible_guard() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;

    // Canonical persistent shift ID with realistic long message from daemon
    app.alerts.push(DaemonAlert {
        id: alert_ids::PERSISTENT_SHIFT.into(),
        kind: alert_ids::PERSISTENT_SHIFT.into(),
        severity: AlertSeverity::Warn,
        message: "Persistent downward baseline shift detected across 5 consecutive sessions; accept or dismiss via calibration controls".into(),
        dismissible: true,
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out = buffer_to_string(terminal.backend().buffer());
    assert!(out.contains("[a] Accept"));
    assert!(out.contains("[i] Ignore"));
    assert!(out.contains("[x] Dismiss"));

    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('a')))),
        Some(TuiCommand::AcceptShift)
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('i')))),
        Some(TuiCommand::DismissShift)
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('x')))),
        Some(TuiCommand::DismissAlert {
            id: alert_ids::PERSISTENT_SHIFT.into(),
        })
    );
    assert!(app.alerts.is_empty());

    // Non-dismissible alert must NOT be removed by pressing 'x'
    app.alerts.push(DaemonAlert {
        id: alert_ids::DEGRADED_IDLE.into(),
        kind: alert_ids::DEGRADED_IDLE.into(),
        severity: AlertSeverity::Warn,
        message: "No desktop idle backend available.".into(),
        dismissible: false,
    });
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('x')))),
        None
    );
    assert_eq!(app.alerts.len(), 1);
}

#[test]
fn test_global_grace_period_banner_across_tabs() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.grace_state = Some(GraceState {
        session_id: "sess-test".into(),
        remaining_sec: 23,
        total_sec: 30,
        planned_actions: vec!["Pause Media".into(), "Lock Screen".into(), "Suspend".into()],
        dry_run: false,
        phase: GracePhase::Countdown,
    });

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    for tab in [Tab::Dashboard, Tab::History, Tab::Wearables, Tab::Settings] {
        app.active_tab = tab;
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let out = buffer_to_string(terminal.backend().buffer());
        assert!(out.contains("GRACE: 23s"));
        assert!(out.contains("[c] Cancel"));
        assert!(out.contains("[s] Snooze"));
    }

    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('s')))),
        Some(TuiCommand::SnoozeGrace(None))
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('c')))),
        Some(TuiCommand::CancelGrace)
    );
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_grace_cancel_snooze_calibration_mpris_and_inhibited_alert_e2e() {
    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);

    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&[
        "org.mpris.MediaPlayer2.mpv",
        "org.mpris.MediaPlayer2.spotify",
    ]);
    executor.set_power_action_override(Ok(PowerActionResult::RefusedInhibited(
        "systemd-inhibit: download".to_string(),
    )));

    let cli_overrides = CliOverrides::default();
    let mut loaded = LoadedConfig::load(&paths.config_file, &env, &cli_overrides).unwrap();
    loaded.config.actions = ActionsConfig {
        pause_media: true,
        lock_screen: true,
        power_action: PowerAction::Suspend,
        grace_period_sec: Some(15),
        ..ActionsConfig::default()
    };

    let clock = Arc::new(VirtualClock::starting_at(Utc::now()));
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_action_executor(Arc::clone(&executor) as Arc<dyn ActionExecutor>),
    )
    .await
    .unwrap();

    // Seed calibration so initial calibration.status fetch sets sleeping_hr
    let mut setup_client = IpcClient::connect(&paths.socket_path).await.unwrap();
    setup_client
        .request("calibration.set_seed", json!({ "sleep_hr": 56.0 }))
        .await
        .unwrap();

    let (mut app, mut event_rx, cmd_tx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);
    wait_for_app_state(&mut app, &mut event_rx, |a| {
        a.daemon_connected && a.sparkline_data.sleeping_hr.is_some()
    })
    .await;
    assert_eq!(app.playing_players_count, Some(2));

    // 1. Test Snooze over real Unix socket
    setup_client
        .request("monitor.test_trigger", json!({ "grace_sec": 300 }))
        .await
        .unwrap();
    wait_for_app_state(&mut app, &mut event_rx, |a| a.grace_state.is_some()).await;
    assert_eq!(
        app.grace_state.as_ref().unwrap().planned_actions,
        vec![
            "Pause Media".to_string(),
            "Lock Screen".to_string(),
            "Suspend".to_string()
        ]
    );

    let snooze_cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Char('s'))));
    assert_eq!(snooze_cmd, Some(TuiCommand::SnoozeGrace(None)));
    cmd_tx.send(snooze_cmd.unwrap()).await.unwrap();
    wait_for_app_state(&mut app, &mut event_rx, |a| a.grace_state.is_none()).await;
    while daemon.core().is_in_grace_period() {
        tokio::task::yield_now().await;
    }

    // 2. Test Cancel over real Unix socket
    setup_client
        .request("monitor.test_trigger", json!({ "grace_sec": 300 }))
        .await
        .unwrap();
    wait_for_app_state(&mut app, &mut event_rx, |a| a.grace_state.is_some()).await;
    let cancel_cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Char('c'))));
    assert_eq!(cancel_cmd, Some(TuiCommand::CancelGrace));
    cmd_tx.send(cancel_cmd.unwrap()).await.unwrap();
    wait_for_app_state(&mut app, &mut event_rx, |a| a.grace_state.is_none()).await;
    while daemon.core().is_in_grace_period() {
        tokio::task::yield_now().await;
    }

    // 3. Test RefusedInhibited pipeline execution surfaces LOGIND_INHIBITED alert over IPC
    daemon
        .core()
        .handle_confirmed_sleep_onset(1_700_000_000_000)
        .await;
    for _ in 0..25 {
        if daemon
            .core()
            .status()
            .alerts
            .iter()
            .any(|al| al.id == alert_ids::LOGIND_INHIBITED)
        {
            break;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }

    wait_for_app_state(&mut app, &mut event_rx, |a| {
        a.alerts
            .iter()
            .any(|al| al.id == alert_ids::LOGIND_INHIBITED)
    })
    .await;

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_daemon_offline_grace_reset_and_restart_reconnect_e2e() {
    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);

    let (mut app, mut event_rx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session(&paths.socket_path);
    assert!(!app.daemon_connected);

    // 1. Spawn daemon #1 while TUI is already running offline
    let loaded1 = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let clock1 = Arc::new(VirtualClock::starting_at(Utc::now()));
    let daemon1 = DaemonHandle::spawn(DaemonOptions::for_testing(
        paths.clone(),
        loaded1,
        Arc::new(env.clone()),
        clock1,
    ))
    .await
    .unwrap();

    tokio::time::advance(Duration::from_millis(1100)).await;
    tokio::task::yield_now().await;
    wait_for_app_state(&mut app, &mut event_rx, |a| a.daemon_connected).await;

    // 2. Trigger Grace Period, then shut down daemon #1 mid-grace -> banner switches to Offline
    let mut client1 = IpcClient::connect(&paths.socket_path).await.unwrap();
    client1
        .request("monitor.test_trigger", json!({ "grace_sec": 20 }))
        .await
        .unwrap();
    wait_for_app_state(&mut app, &mut event_rx, |a| a.grace_state.is_some()).await;
    drop(client1);

    daemon1.shutdown().await;
    wait_for_app_state(&mut app, &mut event_rx, |a| !a.daemon_connected).await;
    assert!(
        app.grace_state.is_none(),
        "Disconnect must clear stale grace_state so offline banner is not masked"
    );

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(buffer_to_string(terminal.backend().buffer()).contains("Daemon offline — retrying…"));

    // 3. Restart daemon #2 on the SAME socket path -> bridge must auto-reconnect seamlessly!
    let loaded2 = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let clock2 = Arc::new(VirtualClock::starting_at(Utc::now()));
    let daemon2 = DaemonHandle::spawn(DaemonOptions::for_testing(
        paths.clone(),
        loaded2,
        Arc::new(env),
        clock2,
    ))
    .await
    .unwrap();

    tokio::time::advance(Duration::from_millis(1500)).await;
    tokio::task::yield_now().await;
    wait_for_app_state(&mut app, &mut event_rx, |a| a.daemon_connected).await;

    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(!buffer_to_string(terminal.backend().buffer()).contains("Daemon offline"));

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon2.shutdown().await;
}

#[test]
fn test_offline_read_only_browsing_and_reconnect() {
    let temp = tempfile::tempdir().unwrap();
    let runtime_dir = temp.path().join("run");
    let state_dir = temp.path().join("state");
    let config_dir = temp.path().join("config");
    let cache_dir = temp.path().join("cache");
    let data_dir = temp.path().join("data");

    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let paths = bpmute::paths::ResolvedPaths {
        config_file: config_dir.join("config.toml"),
        data_dir: data_dir.clone(),
        socket_path: temp.path().join("run/bpmute.sock"),
    };

    // 1. Write config.toml with responsive sensitivity and custom command
    let toml_content = r#"
schema_version = 1

[detection]
sensitivity = "responsive"

[actions]
pause_media = false
lock_screen = true
power_action = "none"
grace_period_sec = 60
custom_command = ["notify-send", "sleepy"]
"#;
    std::fs::write(&paths.config_file, toml_content).unwrap();

    // 2. Populate SQLite ledger with 2 sessions, epochs, boundary, and storage stats
    let (s1_id, _s2_id) = {
        let db_file = bpmute::storage::db_path_in_data_dir(&paths.data_dir);
        let db_lock = bpmute::storage::lock_path_in_data_dir(&paths.data_dir);
        let mut store = bpmute::storage::LedgerStore::open_read_write(&db_file, &db_lock).unwrap();

        let desc = bpmute::storage::WearableDescriptor {
            mac: "AA:BB:CC:DD:EE:01".into(),
            address_type: "public".into(),
            alias: Some("OfflineBand".into()),
            advertised_name: Some("OfflineBand".into()),
            supports_rr: true,
            supports_contact: true,
        };
        let wid = store.upsert_wearable(&desc, 1_700_000_000_000).unwrap();

        // Insert a calibration boundary
        store
            .set_calibration_boundary(
                Some(1_700_000_000_000),
                Some(52.0),
                false,
                1_700_000_000_000,
            )
            .unwrap();

        // Insert session 1 (closed)
        let s1_id = store
            .open_session(&bpmute::storage::OpenSessionRequest {
                wearable_id: wid.clone(),
                start_ts_ms: 1_700_000_100_000,
                detection_sensitivity: bpmute::config::Sensitivity::Balanced,
            })
            .unwrap();
        let mut s1_summary = make_session_summary(1, 1_700_000_100_000, 1_700_000_500_000, false);
        s1_summary.epochs_count = 20;
        store
            .close_session_and_recompute(
                &bpmute::storage::CloseSessionRequest {
                    session_id: s1_id.clone(),
                    summary: s1_summary,
                    trigger_power_action: bpmute::config::PowerAction::None,
                    rapid_resume_within_5m: false,
                },
                1_700_000_500_000,
            )
            .unwrap();

        // Insert session 2 (closed)
        let s2_id = store
            .open_session(&bpmute::storage::OpenSessionRequest {
                wearable_id: wid,
                start_ts_ms: 1_700_010_100_000,
                detection_sensitivity: bpmute::config::Sensitivity::Balanced,
            })
            .unwrap();
        let mut s2_summary = make_session_summary(2, 1_700_010_100_000, 1_700_010_600_000, false);
        s2_summary.warmup_mu_hr = Some(65.0);
        s2_summary.onset_hr_bpm = Some(55.0);
        s2_summary.sleep_mu_hr = Some(55.0);
        s2_summary.epochs_count = 25;
        store
            .close_session_and_recompute(
                &bpmute::storage::CloseSessionRequest {
                    session_id: s2_id.clone(),
                    summary: s2_summary,
                    trigger_power_action: bpmute::config::PowerAction::None,
                    rapid_resume_within_5m: false,
                },
                1_700_010_600_000,
            )
            .unwrap();
        (s1_id, s2_id)
    };

    // 3. Initialize TUI app offline
    let mut app = TuiApp::new(false, false, false);
    assert!(!app.daemon_connected);
    app.set_offline_paths(paths.clone());

    let env = bpmute::paths::ProcessEnv;
    app.load_offline_data(&env);

    // Verify offline loaded state
    assert_eq!(app.history_sessions.len(), 2);
    assert_eq!(app.history_boundaries.len(), 1);
    assert!(app.active_config.is_some());
    assert!(app.storage_stats.is_some());

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // 4. Test History tab offline browsing
    app.active_tab = Tab::History;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_hist = buffer_to_string(terminal.backend().buffer());
    assert!(out_hist.contains("OfflineBand") || out_hist.contains("session-off-2"));
    assert!(out_hist.contains("Boundary"));

    // Navigate to session 1
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('j'))));
    assert_eq!(app.selected_session_idx, 1);
    assert_eq!(
        app.selected_session_detail
            .as_ref()
            .map(|d| d.session.id.as_str()),
        Some(s1_id.as_str())
    );

    // Mutating keys on History tab are completely disabled while offline
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('f')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('x')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('D')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    // 5. Test Settings tab offline browsing
    app.active_tab = Tab::Settings;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_settings = buffer_to_string(terminal.backend().buffer());
    assert!(out_settings.contains("Responsive"));
    assert!(out_settings.contains("mutations disabled: daemon offline"));
    assert!(out_settings.contains("2 sessions"));

    // Mutating keys on Settings tab are completely disabled while offline
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char(' ')))),
        None
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('B')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('P')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('W')))),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('U')))),
        None
    );

    // 6. Test Live Reconnect
    let mut reconnect_status = make_daemon_status(ScheduleConfig::default());
    reconnect_status.pid = 1;
    reconnect_status.monitoring_state = MonitoringState::Idle;
    app.handle_event(TuiEvent::Ipc(Box::new(IpcEvent::Connected(
        reconnect_status,
    ))));
    assert!(app.daemon_connected);

    // After reconnect, mutating keys work immediately
    let toggle_cmd = app.handle_event(TuiEvent::Key(key(KeyCode::Char(' '))));
    assert!(matches!(toggle_cmd, Some(TuiCommand::ConfigUpdate(_))));

    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('B')))),
        None
    );
    assert!(matches!(app.modal, ModalState::SoftRebaselineModal { .. }));
}

#[test]
fn test_mouse_footer_tab_actions_and_navigation_hint_ignores() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.active_config = Some(bpmute::config::Config::default());
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:01",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        None,
    )];
    app.grace_state = Some(GraceState {
        session_id: "s-1".into(),
        remaining_sec: 40,
        total_sec: 60,
        planned_actions: vec!["Pause Media".into()],
        dry_run: false,
        phase: GracePhase::Countdown,
    });
    app.alerts = vec![DaemonAlert {
        id: alert_ids::PERSISTENT_SHIFT.into(),
        kind: "calibration".into(),
        severity: AlertSeverity::Info,
        message: "Persistent baseline shift detected".into(),
        dismissible: true,
    }];
    let mut hist_session = make_history_session(
        "hist-1",
        "Polar H10",
        1_700_000_000_000,
        1_700_003_600_000,
        SessionStatus::Closed,
        10,
    );
    hist_session.wearable_mac_masked = "..:22:01".into();
    hist_session.warmup_mu_hr = Some(72.0);
    hist_session.sleep_mu_hr = Some(58.0);
    hist_session.onset_confirmed_ts_ms = Some(1_700_001_200_000);
    app.history_sessions = vec![hist_session];
    app.storage_stats = Some(bpmute::storage::StorageStats {
        db_size_bytes: 1024,
        wal_size_bytes: 0,
        db_size_formatted: "1.0 KB".into(),
        sessions_count: 1,
        session_epochs_count: 10,
        raw_samples_count: 100,
        session_feedback_count: 0,
        calibration_boundaries_count: 1,
        wearables_count: 1,
        session_epochs_retention: "90d".into(),
        raw_samples_retention: "7d".into(),
        calibration_maturity: CalibrationMaturity::Calibrated,
        active_calibration_boundary: Some(CalibrationBoundaryRecord {
            id: "bnd-1".into(),
            effective_ts_ms: 1_700_000_000_000,
            created_at_ms: 1_700_000_000_000,
            reason: BoundaryReason::ManualRebaseline,
            seed_sleep_hr: Some(55.0),
            reset_floors: false,
            reverted_at_ms: None,
        }),
    });

    // Use 140x24 so full footer lines fit without right-edge clipping
    let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();

    // 1. Dashboard footer
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    // Pure navigation hint [1-4] Tabs must ignore clicks
    let (tabs_col, tabs_row) = find_footer_coords(buf, "[1-4] Tabs").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(tabs_col + 1, tabs_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Dashboard);
    assert_eq!(app.modal, ModalState::None);

    // [d] Diagnostics toggles diagnostics pane and requests refresh when opening
    let (diag_col, diag_row) = find_footer_coords(buf, "[d] Diagnostics").unwrap();
    assert!(!app.is_diagnostics_open);
    assert_eq!(
        app.handle_event(mouse_left_click(diag_col + 1, diag_row)),
        Some(TuiCommand::RefreshStatus)
    );
    assert!(app.is_diagnostics_open);
    assert_eq!(
        app.handle_event(mouse_left_click(diag_col + 1, diag_row)),
        None
    );
    assert!(!app.is_diagnostics_open);

    // [c] Cancel, [s] Snooze, [a] Accept Shift, [i] Ignore Shift
    let (cancel_col, cancel_row) = find_footer_coords(buf, "[c] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(cancel_col + 1, cancel_row)),
        Some(TuiCommand::CancelGrace)
    );
    let (snooze_col, snooze_row) = find_footer_coords(buf, "[s] Snooze").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(snooze_col + 1, snooze_row)),
        Some(TuiCommand::SnoozeGrace(None))
    );
    let (accept_col, accept_row) = find_footer_coords(buf, "[a] Accept Shift").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(accept_col + 1, accept_row)),
        Some(TuiCommand::AcceptShift)
    );
    let (ignore_col, ignore_row) = find_footer_coords(buf, "[i] Ignore Shift").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(ignore_col + 1, ignore_row)),
        Some(TuiCommand::DismissShift)
    );

    // [p] Pause opens PausePopover; clicking gap between [d] Diagnostics and [p] Pause does nothing
    let (pause_col, pause_row) = find_footer_coords(buf, "[p] Pause").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(pause_col - 1, pause_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    assert_eq!(
        app.handle_event(mouse_left_click(pause_col + 1, pause_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::PausePopover { .. }));
    app.modal = ModalState::None;

    // 2. Wearables footer
    app.active_tab = Tab::Wearables;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    let (conn_col, conn_row) = find_footer_coords(buf, "[c] Reconnect").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(conn_col + 1, conn_row)),
        Some(TuiCommand::WearableConnect { id: "w-1".into() })
    );
    let (rename_col, rename_row) = find_footer_coords(buf, "[n] Rename").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(rename_col + 1, rename_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::RenameModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (unenroll_col, unenroll_row) =
        find_footer_coords(terminal.backend().buffer(), "[u] Unenroll").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(unenroll_col + 1, unenroll_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::UnenrollModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (enroll_col, enroll_row) =
        find_footer_coords(terminal.backend().buffer(), "[e] Enroll").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(enroll_col + 1, enroll_row)),
        Some(TuiCommand::EnrollStart(Some(30)))
    );
    assert!(matches!(app.modal, ModalState::EnrollmentModal { .. }));
    app.modal = ModalState::None;

    // 3. History footer
    app.active_tab = Tab::History;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    let (jk_col, jk_row) = find_footer_coords(buf, "[j/k] Navigate").unwrap();
    assert_eq!(app.handle_event(mouse_left_click(jk_col + 1, jk_row)), None);
    assert_eq!(app.modal, ModalState::None);

    let (fb_col, fb_row) = find_footer_coords(buf, "[f] Feedback").unwrap();
    assert_eq!(app.handle_event(mouse_left_click(fb_col + 1, fb_row)), None);
    assert!(matches!(app.modal, ModalState::FeedbackModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (exp_col, exp_row) = find_footer_coords(terminal.backend().buffer(), "[x] Export").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(exp_col + 1, exp_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::ExportTraceModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (del_col, del_row) = find_footer_coords(terminal.backend().buffer(), "[D] Delete").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(del_col + 1, del_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::DeleteSessionModal { .. }));
    app.modal = ModalState::None;

    // 4. Settings footer
    app.active_tab = Tab::Settings;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    let (s_jk_col, s_jk_row) = find_footer_coords(buf, "[j/k] Navigate").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(s_jk_col + 1, s_jk_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    // [Space] Toggle cycles currently selected preference (index 0 = Sensitivity: Balanced -> Responsive)
    let (space_col, space_row) = find_footer_coords(buf, "[Space] Toggle").unwrap();
    let toggle_cmd = app.handle_event(mouse_left_click(space_col + 1, space_row));
    assert!(matches!(
        toggle_cmd,
        Some(TuiCommand::ConfigUpdate(bpmute::config::ConfigPatch {
            detection: Some(bpmute::config::DetectionPatch {
                sensitivity: Some(bpmute::config::Sensitivity::Responsive),
                ..
            }),
            ..
        }))
    ));

    let (ed_col, ed_row) = find_footer_coords(buf, "[E] Editor").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(ed_col + 1, ed_row)),
        Some(TuiCommand::EditorHandoff)
    );

    let (undo_col, undo_row) = find_footer_coords(buf, "[U] Undo Boundary").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(undo_col + 1, undo_row)),
        Some(TuiCommand::CalibrationUndoBoundary)
    );

    let (rebase_col, rebase_row) = find_footer_coords(buf, "[B] Rebase").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(rebase_col + 1, rebase_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::SoftRebaselineModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (purge_col, purge_row) =
        find_footer_coords(terminal.backend().buffer(), "[P] Purge").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(purge_col + 1, purge_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::PurgeRawModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (wipe_col, wipe_row) = find_footer_coords(terminal.backend().buffer(), "[W] Wipe").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(wipe_col + 1, wipe_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::HardWipeModal { .. }));
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // 5. Global [?] Help and [q] Quit
    let (help_col, help_row) = find_footer_coords(terminal.backend().buffer(), "[?] Help").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(help_col + 1, help_row)),
        None
    );
    assert_eq!(app.modal, ModalState::Help);
    app.modal = ModalState::None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let (quit_col, quit_row) = find_footer_coords(terminal.backend().buffer(), "[q] Quit").unwrap();
    assert!(!app.should_quit);
    assert_eq!(
        app.handle_event(mouse_left_click(quit_col + 1, quit_row)),
        None
    );
    assert!(app.should_quit);
}

#[test]
fn test_mouse_footer_disabled_and_muted_guards() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.active_config = Some(bpmute::config::Config::default());
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:01",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        None,
    )];
    let mut active_session = make_history_session(
        "hist-active",
        "Polar H10",
        1_700_000_000_000,
        1_700_000_600_000,
        SessionStatus::Active,
        5,
    );
    active_session.wearable_mac_masked = "..:22:01".into();
    active_session.warmup_mu_hr = Some(72.0);
    app.history_sessions = vec![active_session.clone()];
    app.storage_stats = Some(bpmute::storage::StorageStats {
        db_size_bytes: 1024,
        wal_size_bytes: 0,
        db_size_formatted: "1.0 KB".into(),
        sessions_count: 1,
        session_epochs_count: 5,
        raw_samples_count: 100,
        session_feedback_count: 0,
        calibration_boundaries_count: 1,
        wearables_count: 1,
        session_epochs_retention: "90d".into(),
        raw_samples_retention: "7d".into(),
        calibration_maturity: CalibrationMaturity::Calibrated,
        active_calibration_boundary: Some(CalibrationBoundaryRecord {
            id: "bnd-1".into(),
            effective_ts_ms: 1_700_000_000_000,
            created_at_ms: 1_700_000_000_000,
            reason: BoundaryReason::ManualRebaseline,
            seed_sleep_hr: Some(55.0),
            reset_floors: false,
            reverted_at_ms: None,
        }),
    });

    let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();

    // 1. Active Monitoring Session in History: [f], [x], [D] must be muted and ignore clicks
    app.active_tab = Tab::History;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for label in ["[f] Feedback", "[x] Export", "[D] Delete"] {
        let (col, row) = find_footer_coords(terminal.backend().buffer(), label).unwrap();
        assert_eq!(
            terminal.backend().buffer()[(col, row)].fg,
            Color::DarkGray,
            "{label} must render muted when selected session is Active"
        );
        assert_eq!(app.handle_event(mouse_left_click(col + 1, row)), None);
        assert_eq!(app.modal, ModalState::None);
    }

    // 2. Settings: remove active Calibration Boundary -> [U] disappears and stale coords ignore clicks
    app.active_tab = Tab::Settings;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (undo_col, undo_row) =
        find_footer_coords(terminal.backend().buffer(), "[U] Undo Boundary").unwrap();
    app.storage_stats
        .as_mut()
        .unwrap()
        .active_calibration_boundary = None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_footer_coords(terminal.backend().buffer(), "[U] Undo Boundary").is_none());
    // Because [U] disappeared, [?] Help shifted into [U]'s former columns (proving dynamic HitMap alignment)
    assert_ne!(
        app.handle_event(mouse_left_click(undo_col + 1, undo_row)),
        Some(TuiCommand::CalibrationUndoBoundary)
    );
    app.modal = ModalState::None;

    // 3. Wearables with empty enrolled list: [n], [c], [u] are muted and ignore clicks
    app.active_tab = Tab::Wearables;
    app.enrolled_wearables.clear();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for label in ["[n] Rename", "[c] Reconnect", "[u] Unenroll"] {
        let (col, row) = find_footer_coords(terminal.backend().buffer(), label).unwrap();
        assert_eq!(terminal.backend().buffer()[(col, row)].fg, Color::DarkGray);
        assert_eq!(app.handle_event(mouse_left_click(col + 1, row)), None);
        assert_eq!(app.modal, ModalState::None);
    }

    // 4. Daemon offline: mutating footer actions across tabs are muted and ignore clicks,
    // while local actions ([d] Diagnostics, [E] Editor, [?] Help, [q] Quit) still work.
    app.daemon_connected = false;

    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (pause_col, pause_row) =
        find_footer_coords(terminal.backend().buffer(), "[p] Pause").unwrap();
    assert_eq!(
        terminal.backend().buffer()[(pause_col, pause_row)].fg,
        Color::DarkGray
    );
    assert_eq!(
        app.handle_event(mouse_left_click(pause_col + 1, pause_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);
    let (diag_col, diag_row) =
        find_footer_coords(terminal.backend().buffer(), "[d] Diagnostics").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(diag_col + 1, diag_row)),
        None
    );
    assert!(app.is_diagnostics_open);

    app.active_tab = Tab::Wearables;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (enroll_col, enroll_row) =
        find_footer_coords(terminal.backend().buffer(), "[e] Enroll").unwrap();
    assert_eq!(
        terminal.backend().buffer()[(enroll_col, enroll_row)].fg,
        Color::DarkGray
    );
    assert_eq!(
        app.handle_event(mouse_left_click(enroll_col + 1, enroll_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    app.active_tab = Tab::Settings;
    app.storage_stats
        .as_mut()
        .unwrap()
        .active_calibration_boundary = Some(CalibrationBoundaryRecord {
        id: "bnd-1".into(),
        effective_ts_ms: 1_700_000_000_000,
        created_at_ms: 1_700_000_000_000,
        reason: BoundaryReason::ManualRebaseline,
        seed_sleep_hr: Some(55.0),
        reset_floors: false,
        reverted_at_ms: None,
    });
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for label in [
        "[Space] Toggle",
        "[B] Rebase",
        "[P] Purge",
        "[W] Wipe",
        "[U] Undo Boundary",
    ] {
        let (col, row) = find_footer_coords(terminal.backend().buffer(), label).unwrap();
        assert_eq!(terminal.backend().buffer()[(col, row)].fg, Color::DarkGray);
        assert_eq!(app.handle_event(mouse_left_click(col + 1, row)), None);
        assert_eq!(app.modal, ModalState::None);
    }
    let (ed_col, ed_row) = find_footer_coords(terminal.backend().buffer(), "[E] Editor").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(ed_col + 1, ed_row)),
        Some(TuiCommand::EditorHandoff)
    );
}

#[test]
fn test_mouse_modal_footer_actions_and_orientation_hint_ignores() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.discovered_wearables = vec![DiscoveredWearable {
        address: "AA:BB:CC:DD:EE:01".into(),
        address_type: "public".into(),
        name: Some("Polar H10".into()),
        rssi: Some(-55),
        paired: false,
        already_enrolled: false,
        uuids: vec![],
    }];
    let sample_wearable = make_wearable(
        "w-1",
        "AA:BB:CC:11:22:01",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        None,
    );

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();

    // 1. Help modal footer: [Esc/?] Close Help and [q] Quit
    app.modal = ModalState::Help;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (close_col, close_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc/?] Close Help").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(close_col + 1, close_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::Help;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (quit_col, quit_row) = find_footer_coords(terminal.backend().buffer(), "[q] Quit").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(quit_col + 1, quit_row)),
        None
    );
    assert!(app.should_quit);
    app.should_quit = false;

    // 2. PausePopover footer
    app.modal = ModalState::PausePopover { selected_idx: 2 };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (sel_col, sel_row) =
        find_footer_coords(terminal.backend().buffer(), "[1-5/j/k] Select").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(sel_col + 1, sel_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::PausePopover { .. }));

    let (enter_col, enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Confirm").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(enter_col + 1, enter_row)),
        Some(TuiCommand::Pause(PauseParams {
            mode: Some(PauseMode::Duration),
            duration_sec: Some(3600),
        }))
    );
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::PausePopover { selected_idx: 0 };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (esc_col, esc_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(esc_col + 1, esc_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    // 3. EnrollmentModal footer: navigation hint ignored, [r] Rescan, [Enter] Enroll, [Esc] Cancel
    app.active_tab = Tab::Wearables;
    app.modal = ModalState::EnrollmentModal {
        scanning_remaining_ms: 5_000,
        selected_discovered_idx: 0,
        alias_input: "Sleep Strap".into(),
        alias_focused: false,
        enrolling: false,
        error_message: Some("old err".into()),
        pairing_prompt: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (nav_col, nav_row) =
        find_footer_coords(terminal.backend().buffer(), "[j/k/↑/↓] Select Wearable").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(nav_col + 1, nav_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::EnrollmentModal { .. }));

    let (rescan_col, rescan_row) =
        find_footer_coords(terminal.backend().buffer(), "[r] Rescan").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(rescan_col + 1, rescan_row)),
        Some(TuiCommand::EnrollStart(Some(30)))
    );
    if let ModalState::EnrollmentModal {
        scanning_remaining_ms,
        ref error_message,
        ..
    } = app.modal
    {
        assert_eq!(scanning_remaining_ms, 30_000);
        assert_eq!(*error_message, None);
    } else {
        panic!("EnrollmentModal should stay open on rescan");
    }

    let (enroll_col, enroll_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Enroll").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(enroll_col + 1, enroll_row)),
        Some(TuiCommand::EnrollSelect {
            address: "AA:BB:CC:DD:EE:01".into(),
            alias: Some("Sleep Strap".into()),
        })
    );

    let (e_esc_col, e_esc_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(e_esc_col + 1, e_esc_row)),
        Some(TuiCommand::EnrollCancel)
    );
    assert_eq!(app.modal, ModalState::None);

    // 4. RenameModal footer
    app.modal = ModalState::RenameModal {
        wearable_id: "w-1".into(),
        current_alias: "Old".into(),
        input: "New Name".into(),
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (save_col, save_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Save Alias").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(save_col + 1, save_row)),
        Some(TuiCommand::WearableRename {
            id: "w-1".into(),
            alias: Some("New Name".into()),
        })
    );
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::RenameModal {
        wearable_id: "w-1".into(),
        current_alias: "Old".into(),
        input: "New Name".into(),
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (r_esc_col, r_esc_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(r_esc_col + 1, r_esc_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    // 5. UnenrollModal footer
    app.modal = ModalState::UnenrollModal {
        wearable: sample_wearable.clone(),
        forget_bluez: true,
        delete_sessions: false,
        selected_button: UnenrollButton::Confirm,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for hint in ["[1/2/Space] Toggle", "[Tab/←/→] Button"] {
        let (h_col, h_row) = find_footer_coords(terminal.backend().buffer(), hint).unwrap();
        assert_eq!(app.handle_event(mouse_left_click(h_col + 1, h_row)), None);
        assert!(matches!(app.modal, ModalState::UnenrollModal { .. }));
    }
    let (u_enter_col, u_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Confirm").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(u_enter_col + 1, u_enter_row)),
        Some(TuiCommand::WearableUnenroll {
            id: "w-1".into(),
            forget_bluez: true,
            delete_sessions: false,
        })
    );
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::UnenrollModal {
        wearable: sample_wearable,
        forget_bluez: false,
        delete_sessions: false,
        selected_button: UnenrollButton::Confirm,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (u_esc_col, u_esc_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(u_esc_col + 1, u_esc_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    // 6. FeedbackModal footer
    app.active_tab = Tab::History;
    app.modal = ModalState::FeedbackModal {
        session_id: "s-1".into(),
        session_start_ts_ms: 1_700_000_000_000,
        session_end_ts_ms: 1_700_003_600_000,
        epochs_pruned: false,
        verdict_idx: 1,
        onset_hhmm_input: String::new(),
        avg_sleep_hr_input: "56.0".into(),
        active_field: bpmute::tui::app::FeedbackModalField::Verdict,
        error_message: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for hint in ["[Tab] Field", "[←/→/Space] Option"] {
        let (h_col, h_row) = find_footer_coords(terminal.backend().buffer(), hint).unwrap();
        assert_eq!(app.handle_event(mouse_left_click(h_col + 1, h_row)), None);
        assert!(matches!(app.modal, ModalState::FeedbackModal { .. }));
    }
    let (f_enter_col, f_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Submit").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(f_enter_col + 1, f_enter_row)),
        Some(TuiCommand::SessionSetFeedback {
            session_id: "s-1".into(),
            verdict: bpmute::config::PatchField::Set(FeedbackVerdict::FalsePositive),
            onset_hhmm: bpmute::config::PatchField::Clear,
            avg_sleep_hr: bpmute::config::PatchField::Set(56.0),
        })
    );
    assert_eq!(app.modal, ModalState::None);

    // 7. ExportTraceModal footer
    app.modal = ModalState::ExportTraceModal {
        session_id: "s-1".into(),
        format_idx: 0,
        destination_path: "/tmp/out.csv".into(),
        anonymize: true,
        active_field: bpmute::tui::app::ExportModalField::Submit,
        error_message: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for hint in ["[Tab] Field", "[←/→/Space] Toggle"] {
        let (h_col, h_row) = find_footer_coords(terminal.backend().buffer(), hint).unwrap();
        assert_eq!(app.handle_event(mouse_left_click(h_col + 1, h_row)), None);
        assert!(matches!(app.modal, ModalState::ExportTraceModal { .. }));
    }
    let (x_enter_col, x_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Export").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(x_enter_col + 1, x_enter_row)),
        Some(TuiCommand::SessionExportTrace {
            id: "s-1".into(),
            path: "/tmp/out.csv".into(),
            format: bpmute::replay::TraceFormat::Csv,
            no_anonymize: false,
        })
    );
    assert_eq!(app.modal, ModalState::None);

    // 8. DeleteSessionModal footer
    app.modal = ModalState::DeleteSessionModal {
        session_id: "s-1".into(),
        confirmed: true,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (d_hint_col, d_hint_row) =
        find_footer_coords(terminal.backend().buffer(), "[Tab/←/→] Button").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(d_hint_col + 1, d_hint_row)),
        None
    );
    assert!(matches!(app.modal, ModalState::DeleteSessionModal { .. }));
    let (d_enter_col, d_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Confirm Delete").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(d_enter_col + 1, d_enter_row)),
        Some(TuiCommand::SessionDelete { id: "s-1".into() })
    );
    assert_eq!(app.modal, ModalState::None);

    // 9. SoftRebaselineModal footer
    app.active_tab = Tab::Settings;
    app.modal = ModalState::SoftRebaselineModal {
        seed_sleep_hr_input: "54.5".into(),
        reset_floors: true,
        active_field: bpmute::tui::app::SoftRebaselineField::SeedSleepHr,
        error_message: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    for hint in ["[Tab] Field", "[Space] Toggle"] {
        let (h_col, h_row) = find_footer_coords(terminal.backend().buffer(), hint).unwrap();
        assert_eq!(app.handle_event(mouse_left_click(h_col + 1, h_row)), None);
        assert!(matches!(app.modal, ModalState::SoftRebaselineModal { .. }));
    }
    let (b_enter_col, b_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Submit").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(b_enter_col + 1, b_enter_row)),
        Some(TuiCommand::CalibrationSetBoundary {
            effective_ts_ms: None,
            seed_sleep_hr: Some(54.5),
            reset_floors: true,
        })
    );
    assert_eq!(app.modal, ModalState::None);

    // 10. PurgeRawModal footer
    app.modal = ModalState::PurgeRawModal { confirmed: true };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (p_enter_col, p_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Confirm Purge").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(p_enter_col + 1, p_enter_row)),
        Some(TuiCommand::DataPurgeRaw)
    );
    assert_eq!(app.modal, ModalState::None);

    // 11. HardWipeModal footer (validation error then valid WIPE, plus Esc cancel)
    app.modal = ModalState::HardWipeModal {
        typed_input: "nope".into(),
        error_message: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (w_enter_col, w_enter_row) =
        find_footer_coords(terminal.backend().buffer(), "[Enter] Confirm Wipe").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(w_enter_col + 1, w_enter_row)),
        None
    );
    assert!(matches!(
        app.modal,
        ModalState::HardWipeModal {
            error_message: Some(_),
            ..
        }
    ));

    if let ModalState::HardWipeModal {
        ref mut typed_input,
        ..
    } = app.modal
    {
        *typed_input = "WIPE".into();
    }
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(w_enter_col + 1, w_enter_row)),
        Some(TuiCommand::DataHardWipe {
            confirm: "WIPE".into(),
            wipe_all: false,
        })
    );
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::HardWipeModal {
        typed_input: String::new(),
        error_message: None,
    };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (w_esc_col, w_esc_row) =
        find_footer_coords(terminal.backend().buffer(), "[Esc] Cancel").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(w_esc_col + 1, w_esc_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);
}

#[test]
fn test_mouse_help_modal_scrolling_and_backdrop_dismissal() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.active_tab = Tab::Wearables;
    app.enrolled_wearables = vec![
        make_wearable(
            "w-1",
            "AA:BB:CC:11:22:01",
            Some("Strap 1"),
            StreamStatus::Streaming,
            Some(90),
            None,
        ),
        make_wearable(
            "w-2",
            "AA:BB:CC:11:22:02",
            Some("Strap 2"),
            StreamStatus::Disconnected,
            Some(70),
            None,
        ),
    ];

    // Open Help at minimum 60x18 viewport
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    assert_eq!(app.modal, ModalState::Help);

    let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    let initial_out = buffer_to_string(terminal.backend().buffer());
    assert!(initial_out.contains("Global Navigation:"));
    assert!(
        !initial_out.contains("Mouse: Click tabs/buttons/rows or scroll with mouse wheel."),
        "Bottom Help line overflows 60x18 viewport before scrolling"
    );

    // ScrollUp at top clamps cleanly at 0
    let (title_col, title_row) = find_text_coords(
        terminal.backend().buffer(),
        "BPMute Keyboard & Mouse Shortcuts",
    )
    .unwrap();
    app.handle_event(mouse_scroll_up(title_col + 2, title_row + 2));
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(buffer_to_string(terminal.backend().buffer()).contains("Global Navigation:"));

    // ScrollDown from inside the modal and from over the shadowed backdrop (0, 5)
    // reaches the bottom lines while leaving background Wearables selection untouched.
    app.handle_event(mouse_scroll_down(title_col + 2, title_row + 2));
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let after_one = buffer_to_string(terminal.backend().buffer());
    assert!(!after_one.contains("Global Navigation:"));

    // Scroll down past the end (e.g., 40 ticks) from shadowed background area (0, 5)
    for _ in 0..40 {
        app.handle_event(mouse_scroll_down(0, 5));
    }
    assert_eq!(
        app.selected_wearable_idx, 0,
        "Help wheel scrolling must not leak to background Wearables table"
    );
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let bottom_out = buffer_to_string(terminal.backend().buffer());
    assert!(
        bottom_out.contains("Unenroll selected wearable"),
        "Wearables Help section must be reachable by scrolling at 60x18"
    );
    assert!(
        bottom_out.contains("Click tabs/buttons/rows") && bottom_out.contains("wheel."),
        "Final Help line must be reachable by scrolling at 60x18"
    );

    // Scrolling up once from clamped bottom immediately moves up (no unclamped dead zone)
    app.handle_event(mouse_scroll_up(title_col + 2, title_row + 2));
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let scrolled_up_one = buffer_to_string(terminal.backend().buffer());
    assert_ne!(
        scrolled_up_one, bottom_out,
        "Single ScrollUp from clamped bottom must immediately scroll back up"
    );

    // Left-clicking inside the Help modal box does NOT close Help
    app.handle_event(mouse_left_click(title_col + 2, title_row + 3));
    assert_eq!(
        app.modal,
        ModalState::Help,
        "Clicking inside the Help modal box must not dismiss it"
    );

    // Left-clicking outside the Help modal box (on the backdrop) closes Help
    app.handle_event(mouse_left_click(0, 0));
    assert_eq!(
        app.modal,
        ModalState::None,
        "Clicking the backdrop outside the Help modal box must close Help"
    );

    // Reopening Help resets scroll offset back to top
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    assert_eq!(app.modal, ModalState::Help);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(buffer_to_string(terminal.backend().buffer()).contains("Global Navigation:"));

    // Backdrop click on left margin (0, 8) also dismisses Help
    app.handle_event(mouse_left_click(0, 8));
    assert_eq!(app.modal, ModalState::None);

    // Resize below 60x18 clears Help backdrop & scroll HitMap targets
    app.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    assert_eq!(app.modal, ModalState::Help);
    let mut small_term = Terminal::new(TestBackend::new(55, 15)).unwrap();
    small_term
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    app.handle_event(mouse_scroll_down(10, 5));
    assert_eq!(app.help_scroll_offset, 0);
    app.handle_event(mouse_left_click(0, 0));
    assert_eq!(app.modal, ModalState::Help);

    // --no-mouse suppresses Help wheel scroll and backdrop dismissal
    let mut app_nm = TuiApp::new(true, false, false);
    app_nm.handle_event(TuiEvent::Key(key(KeyCode::Char('?'))));
    terminal
        .draw(|f| app_nm.render(f.area(), f.buffer_mut()))
        .unwrap();
    app_nm.handle_event(mouse_scroll_down(10, 5));
    assert_eq!(app_nm.help_scroll_offset, 0);
    app_nm.handle_event(mouse_left_click(0, 0));
    assert_eq!(app_nm.modal, ModalState::Help);
}

#[test]
fn test_mouse_dashboard_alert_strip_actions() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.alerts = vec![DaemonAlert {
        id: alert_ids::PERSISTENT_SHIFT.into(),
        kind: "calibration".into(),
        severity: AlertSeverity::Info,
        message: "Persistent baseline shift detected".into(),
        dismissible: true,
    }];

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    let (accept_col, accept_row) = find_text_coords(buf, "[a] Accept").unwrap();
    let (ignore_col, ignore_row) = find_text_coords(buf, "[i] Ignore").unwrap();
    let (dismiss_col, dismiss_row) = find_text_coords(buf, "[x] Dismiss").unwrap();
    let (msg_col, msg_row) = find_text_coords(buf, "Persistent").unwrap();

    // Clicking message body or border does nothing
    assert_eq!(
        app.handle_event(mouse_left_click(msg_col + 1, msg_row)),
        None
    );
    assert_eq!(app.handle_event(mouse_left_click(0, msg_row - 1)), None);

    // [a] Accept and [i] Ignore dispatch AcceptShift and DismissShift
    assert_eq!(
        app.handle_event(mouse_left_click(accept_col + 1, accept_row)),
        Some(TuiCommand::AcceptShift)
    );
    assert_eq!(
        app.handle_event(mouse_left_click(ignore_col + 1, ignore_row)),
        Some(TuiCommand::DismissShift)
    );

    // [x] Dismiss dispatches DismissAlert and removes the alert locally
    assert_eq!(
        app.handle_event(mouse_left_click(dismiss_col + 1, dismiss_row)),
        Some(TuiCommand::DismissAlert {
            id: alert_ids::PERSISTENT_SHIFT.into(),
        })
    );
    assert!(app.alerts.is_empty());

    // Non-shift dismissible alert: [a] and [i] are absent, [x] Dismiss works
    app.alerts = vec![DaemonAlert {
        id: "warn-battery".into(),
        kind: "wearable".into(),
        severity: AlertSeverity::Warn,
        message: "Low battery".into(),
        dismissible: true,
    }];
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();
    assert!(find_text_coords_in_row(buf, accept_row, "[a] Accept").is_none());
    assert!(find_text_coords_in_row(buf, ignore_row, "[i] Ignore").is_none());
    let (d_col, d_row) = find_text_coords_in_row(buf, accept_row, "[x] Dismiss").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(d_col + 1, d_row)),
        Some(TuiCommand::DismissAlert {
            id: "warn-battery".into(),
        })
    );
    assert!(app.alerts.is_empty());

    // Non-dismissible non-shift alert: no action hints, clicks inside alert strip are ignored
    app.alerts = vec![DaemonAlert {
        id: alert_ids::LOGIND_INHIBITED.into(),
        kind: "action".into(),
        severity: AlertSeverity::Warn,
        message: "Desktop idle inhibited".into(),
        dismissible: false,
    }];
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();
    let (inh_col, inh_row) = find_text_coords(buf, "Desktop idle").unwrap();
    assert!(find_text_coords_in_row(buf, inh_row, "[x] Dismiss").is_none());
    assert_eq!(
        app.handle_event(mouse_left_click(inh_col + 2, inh_row)),
        None
    );
    assert_eq!(app.alerts.len(), 1);

    // Offline guard: even if an alert is present while disconnected, clicks do not dispatch
    app.daemon_connected = false;
    app.alerts = vec![DaemonAlert {
        id: alert_ids::PERSISTENT_SHIFT.into(),
        kind: "calibration".into(),
        severity: AlertSeverity::Info,
        message: "Persistent baseline shift detected".into(),
        dismissible: true,
    }];
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();
    let (off_a_col, off_a_row) = find_text_coords(buf, "[a] Accept").unwrap();
    let (off_i_col, off_i_row) = find_text_coords(buf, "[i] Ignore").unwrap();
    let (off_x_col, off_x_row) = find_text_coords(buf, "[x] Dismiss").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(off_a_col + 1, off_a_row)),
        None
    );
    assert_eq!(
        app.handle_event(mouse_left_click(off_i_col + 1, off_i_row)),
        None
    );
    assert_eq!(
        app.handle_event(mouse_left_click(off_x_col + 1, off_x_row)),
        None
    );
    assert_eq!(app.alerts.len(), 1);
}

#[test]
fn test_mouse_dashboard_zero_wearables_cta() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;

    // 1. At 100x24 online with no enrolled wearables, Getting Started CTA is shown
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();

    // Non-interactive CTA prose ignores clicks
    let (msg_col, msg_row) = find_text_coords(buf, "No BLE Heart Rate").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(msg_col + 1, msg_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Dashboard);
    assert_eq!(app.modal, ModalState::None);

    // Clicking "Wearables tab (3)" switches to Wearables without opening EnrollmentModal
    let (tab_cta_col, tab_cta_row) = find_text_coords(buf, "Wearables tab (3)").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(tab_cta_col + 2, tab_cta_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Wearables);
    assert_eq!(app.modal, ModalState::None);

    // Return to Dashboard, re-render, and click [e] -> switches to Wearables + opens EnrollmentModal + EnrollStart
    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (e_col, e_row) =
        find_text_coords(terminal.backend().buffer(), "[e] on the Dashboard").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(e_col + 1, e_row)),
        Some(TuiCommand::EnrollStart(Some(30)))
    );
    assert_eq!(app.active_tab, Tab::Wearables);
    assert!(matches!(app.modal, ModalState::EnrollmentModal { .. }));

    // 2. Narrow 60x18 viewport still keeps [e] and clipped "Wearables ta" clickable
    app.modal = ModalState::None;
    app.active_tab = Tab::Dashboard;
    let mut narrow = Terminal::new(TestBackend::new(60, 18)).unwrap();
    narrow
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let narrow_buf = narrow.backend().buffer();
    let (nw_col, nw_row) = find_text_coords(narrow_buf, "Wearables ta").unwrap();
    assert_eq!(app.handle_event(mouse_left_click(nw_col + 1, nw_row)), None);
    assert_eq!(app.active_tab, Tab::Wearables);

    // 3. Offline renders sparkline instead of CTA
    app.active_tab = Tab::Dashboard;
    app.daemon_connected = false;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "Getting Started").is_none());
}

#[test]
fn test_mouse_dashboard_system_card_diagnostics_and_readonly_cards() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.armed = true;
    app.latest_bpm = Some(62.0);
    app.latest_p_sleep = Some(0.18);
    app.is_diagnostics_open = true;
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(88),
        None,
    )];
    let mut status = make_daemon_status(ScheduleConfig::default());
    status.pid = 1;
    status.idle_backend = Some("ext-idle-notify".into());
    status.playing_players_count = Some(1);
    app.daemon_status = Some(status);

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // 1. Read-only cards ignore clicks and wheel scroll
    for needle in [
        "Live Heart Rate",
        "62",
        "Sleep State",
        "P(SleepNREM)",
        "30-Minute Heart Rate Trace",
    ] {
        let (col, row) = find_text_coords(terminal.backend().buffer(), needle).unwrap();
        let target_row = if needle.contains("Heart Rate") || needle == "Sleep State" {
            row + 1
        } else {
            row
        };
        assert_eq!(
            app.handle_event(mouse_left_click(col + 1, target_row)),
            None
        );
        assert_eq!(
            app.handle_event(mouse_scroll_down(col + 1, target_row)),
            None
        );
        assert_eq!(app.handle_event(mouse_scroll_up(col + 1, target_row)), None);
        assert_eq!(app.active_tab, Tab::Dashboard);
        assert_eq!(app.modal, ModalState::None);
        assert!(app.is_diagnostics_open);
    }

    // 2. Wearable & System card: middle status line is read-only; Wearable: switches to Wearables
    let (stream_col, stream_row) =
        find_text_coords(terminal.backend().buffer(), "Streaming |").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(stream_col + 1, stream_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Dashboard);

    let (w_col, w_row) = find_text_coords(terminal.backend().buffer(), "Wearable: Polar").unwrap();
    assert_eq!(app.handle_event(mouse_left_click(w_col + 1, w_row)), None);
    assert_eq!(app.active_tab, Tab::Wearables);

    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // 3. Armed / Paused / Disarmed line opens PausePopover when connected
    let (armed_col, armed_row) = find_text_coords(terminal.backend().buffer(), "Armed |").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(armed_col + 1, armed_row)),
        None
    );
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 0 });
    app.modal = ModalState::None;

    app.daemon_status.as_mut().unwrap().paused = true;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (paused_col, paused_row) =
        find_text_coords(terminal.backend().buffer(), "Paused |").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(paused_col + 1, paused_row)),
        None
    );
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 0 });
    app.modal = ModalState::None;

    app.daemon_status.as_mut().unwrap().paused = false;
    app.armed = false;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (dis_col, dis_row) = find_text_coords(terminal.backend().buffer(), "Disarmed |").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(dis_col + 1, dis_row)),
        None
    );
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 0 });
    app.modal = ModalState::None;

    // 4. Engine Diagnostics [d] header collapses diagnostics pane; body rows do not
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (diag_body_col, diag_body_row) =
        find_text_coords(terminal.backend().buffer(), "Idle Probe:").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(diag_body_col + 1, diag_body_row)),
        None
    );
    assert!(app.is_diagnostics_open);

    let (diag_hdr_col, diag_hdr_row) =
        find_text_coords(terminal.backend().buffer(), "Engine Diagnostics [d]").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(diag_hdr_col + 1, diag_hdr_row)),
        None
    );
    assert!(!app.is_diagnostics_open);

    // Re-rendering after collapse removes diagnostics header hit region
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "Engine Diagnostics [d]").is_none());
    assert_eq!(
        app.handle_event(mouse_left_click(diag_hdr_col + 1, diag_hdr_row)),
        None
    );
    assert!(!app.is_diagnostics_open);

    // 5. Offline: Wearable: still switches to Wearables, Disarmed line is a no-op
    app.daemon_connected = false;
    app.daemon_status = None;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (off_dis_col, off_dis_row) =
        find_text_coords(terminal.backend().buffer(), "Disarmed |").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(off_dis_col + 1, off_dis_row)),
        None
    );
    assert_eq!(app.modal, ModalState::None);

    let (off_w_col, off_w_row) =
        find_text_coords(terminal.backend().buffer(), "Wearable: Polar").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(off_w_col + 1, off_w_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Wearables);

    // 6. Below 80 cols (79x24): Wearable & System collapses so old coordinates no-op
    app.active_tab = Tab::Dashboard;
    let mut narrow = Terminal::new(TestBackend::new(79, 24)).unwrap();
    narrow
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(narrow.backend().buffer(), "Wearable & System").is_none());
    assert_eq!(
        app.handle_event(mouse_left_click(off_w_col + 1, off_w_row)),
        None
    );
    assert_eq!(app.active_tab, Tab::Dashboard);
}

#[test]
fn test_mouse_pause_popover_two_click_wheel_and_backdrop() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.grace_state = Some(GraceState {
        session_id: "s-grace".into(),
        remaining_sec: 30,
        total_sec: 60,
        planned_actions: vec!["Pause Media".into()],
        dry_run: false,
        phase: GracePhase::Countdown,
    });
    app.modal = ModalState::PausePopover { selected_idx: 0 };

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();

    // Verify all 5 options with state-based two-click selection and confirmation
    let expected_cases = [
        (0usize, "1. Resume monitoring", TuiCommand::Resume),
        (
            1usize,
            "2. Pause indefinitely",
            TuiCommand::Pause(PauseParams {
                mode: Some(PauseMode::Indefinite),
                duration_sec: None,
            }),
        ),
        (
            2usize,
            "3. Pause 1 hour",
            TuiCommand::Pause(PauseParams {
                mode: Some(PauseMode::Duration),
                duration_sec: Some(3600),
            }),
        ),
        (
            3usize,
            "4. Pause 2 hours",
            TuiCommand::Pause(PauseParams {
                mode: Some(PauseMode::Duration),
                duration_sec: Some(7200),
            }),
        ),
        (
            4usize,
            "5. Pause until 08:00 (Active Hours end)",
            TuiCommand::Pause(PauseParams {
                mode: Some(PauseMode::UntilMorning),
                duration_sec: None,
            }),
        ),
    ];

    for (idx, label, expected_cmd) in expected_cases {
        // Start with a different selected_idx when idx > 0 to prove first click selects, second confirms
        let initial_sel = if idx == 0 { 1 } else { 0 };
        app.modal = ModalState::PausePopover {
            selected_idx: initial_sel,
        };
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let (col, row) = find_text_coords(terminal.backend().buffer(), label).unwrap();

        // First click selects without dispatching
        assert_eq!(app.handle_event(mouse_left_click(col + 1, row)), None);
        assert_eq!(app.modal, ModalState::PausePopover { selected_idx: idx });

        // Second click on already-selected option confirms and closes popover
        assert_eq!(
            app.handle_event(mouse_left_click(col + 1, row)),
            Some(expected_cmd)
        );
        assert_eq!(app.modal, ModalState::None);
    }

    // Mouse-wheel scrolling navigates 0..=4 and clamps at both ends
    app.modal = ModalState::PausePopover { selected_idx: 0 };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (pop_col, pop_row) =
        find_text_coords(terminal.backend().buffer(), "Pause / Resume Monitoring").unwrap();

    // ScrollUp at 0 clamps at 0
    assert_eq!(
        app.handle_event(mouse_scroll_up(pop_col + 2, pop_row + 2)),
        None
    );
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 0 });

    // ScrollDown steps 0 -> 1 -> 2 -> 3 -> 4 and clamps at 4
    for expected in 1..=4 {
        assert_eq!(
            app.handle_event(mouse_scroll_down(pop_col + 2, pop_row + 2)),
            None
        );
        assert_eq!(
            app.modal,
            ModalState::PausePopover {
                selected_idx: expected
            }
        );
    }
    assert_eq!(app.handle_event(mouse_scroll_down(0, 5)), None);
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 4 });

    // ScrollUp steps back from 4 -> 3 (immediate, no unclamped dead zone)
    assert_eq!(app.handle_event(mouse_scroll_up(0, 5)), None);
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 3 });

    // Clicking popover title, border, or empty inner row below option 5 consumes without closing
    assert_eq!(
        app.handle_event(mouse_left_click(pop_col + 1, pop_row)),
        None
    );
    assert_eq!(
        app.handle_event(mouse_left_click(pop_col + 1, pop_row + 6)),
        None
    );
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 3 });

    // Clicking outside popover (dashboard area and header row) closes PausePopover
    assert_eq!(app.handle_event(mouse_left_click(0, 5)), None);
    assert_eq!(app.modal, ModalState::None);

    app.modal = ModalState::PausePopover { selected_idx: 0 };
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(app.handle_event(mouse_left_click(0, 0)), None);
    assert_eq!(app.modal, ModalState::None);

    // Resize below 60x18 clears HitMap so stale backdrop/wheel coords are ignored
    app.modal = ModalState::PausePopover { selected_idx: 1 };
    let mut small = Terminal::new(TestBackend::new(55, 15)).unwrap();
    small
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert_eq!(app.handle_event(mouse_scroll_down(10, 5)), None);
    assert_eq!(app.handle_event(mouse_left_click(0, 0)), None);
    assert_eq!(app.modal, ModalState::PausePopover { selected_idx: 1 });

    // --no-mouse suppresses PausePopover wheel, option click, and backdrop dismissal
    let mut app_nm = TuiApp::new(true, false, false);
    app_nm.daemon_connected = true;
    app_nm.modal = ModalState::PausePopover { selected_idx: 0 };
    terminal
        .draw(|f| app_nm.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (nm_col, nm_row) =
        find_text_coords(terminal.backend().buffer(), "2. Pause indefinitely").unwrap();
    assert_eq!(
        app_nm.handle_event(mouse_left_click(nm_col + 1, nm_row)),
        None
    );
    assert_eq!(app_nm.handle_event(mouse_scroll_down(0, 5)), None);
    assert_eq!(app_nm.handle_event(mouse_left_click(0, 0)), None);
    assert_eq!(app_nm.modal, ModalState::PausePopover { selected_idx: 0 });
}

#[test]
fn test_dashboard_active_hours_24_7_and_pause_popover_end_time() {
    use bpmute::config::{ClockTime, Config, ScheduleConfig};

    let mut app = TuiApp::new(false, false, false);
    app.handle_ipc(IpcEvent::Connected(make_daemon_status(
        ScheduleConfig::default(),
    )));
    app.active_config = Some(Config::default());

    let mut term80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term80
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_default = buffer_to_string(term80.backend().buffer());
    assert!(
        out_default.contains("Active: 24/7") && !out_default.contains("Sched: Off"),
        "System card must render glossary-aligned 24/7 status:\n{out_default}"
    );

    // ConfigLoaded updates schedule.end to 12:00 while Active Hours stays disabled.
    let cfg_12 = Config {
        schedule: ScheduleConfig {
            active_hours_enabled: false,
            start: ClockTime::new(23, 0).unwrap(),
            end: ClockTime::new(12, 0).unwrap(),
        },
        ..Default::default()
    };
    app.handle_ipc(IpcEvent::ConfigLoaded(cfg_12.clone()));

    app.modal = ModalState::PausePopover { selected_idx: 4 };
    for (w, h) in [(80, 24), (60, 18)] {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.render(f.area(), f.buffer_mut())).unwrap();
        let out_pop = buffer_to_string(term.backend().buffer());
        assert!(
            out_pop.contains("5. Pause until 12:00 (Active Hours end)"),
            "PausePopover at {w}x{h} must show dynamic schedule.end without clipping:\n{out_pop}"
        );
    }

    // Enabling Active Hours switches System card to the configured window.
    let mut cfg_on = cfg_12;
    cfg_on.schedule.active_hours_enabled = true;
    app.handle_ipc(IpcEvent::ConfigLoaded(cfg_on));
    app.modal = ModalState::None;
    term80
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_on = buffer_to_string(term80.backend().buffer());
    assert!(
        out_on.contains("23:00-12:00"),
        "System card must reflect ConfigLoaded Active Hours window:\n{out_on}"
    );
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_op_error_surfaces_feedback_banner() {
    let mut h = RealSocketTuiHarness::spawn(1, false).await;

    let export_path = h._temp.path().join("missing-trace.csv");
    h.app.handle_event(TuiEvent::Key(key(KeyCode::Char('2'))));
    h.app.handle_event(TuiEvent::Key(key(KeyCode::Char('x'))));
    if let ModalState::ExportTraceModal {
        ref mut destination_path,
        ..
    } = h.app.modal
    {
        *destination_path = export_path.to_string_lossy().into_owned();
    }
    let export_cmd = h
        .app
        .handle_event(TuiEvent::Key(key(KeyCode::Enter)))
        .unwrap();
    h.cmd_tx.send(export_cmd).await.unwrap();

    wait_for_app_state_with_cmds(&mut h.app, &mut h.event_rx, Some(&h.cmd_tx), |a| {
        a.op_feedback.as_ref().is_some_and(|fb| fb.is_error)
    })
    .await;

    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    terminal
        .draw(|f| h.app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let rendered = buffer_to_string(terminal.backend().buffer());
    assert!(rendered.contains("Error: no trace data available"));

    // Next key clears the transient op_feedback banner.
    h.app.handle_event(TuiEvent::Key(key(KeyCode::Char('2'))));
    assert!(h.app.op_feedback.is_none());

    h.shutdown().await;
}

#[test]
fn test_dashboard_braille_trace_title_guide_and_empty_fallback() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        Some("Chest"),
    )];

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let empty_buf = terminal.backend().buffer();
    let empty_out = buffer_to_string(empty_buf);

    assert!(empty_out.contains("30-Minute Heart Rate Trace"));
    assert!(!empty_out.contains("30-Minute Heart Rate Sparkline"));
    assert!(empty_out.contains("100bpm"));
    assert!(empty_out.contains("50bpm"));

    // Midpoint -15m vertical guide ('┆') must be rendered across plot rows in muted style
    let (_, top_lbl_row) = find_text_coords(empty_buf, "100bpm").unwrap();
    let (_, bot_lbl_row) = find_text_coords(empty_buf, "50bpm").unwrap();
    let mut guide_rows = 0;
    for y in top_lbl_row..=bot_lbl_row {
        let has_guide = (0..empty_buf.area.width).any(|x| empty_buf[(x, y)].symbol() == "┆");
        if has_guide {
            guide_rows += 1;
        }
    }
    assert_eq!(
        guide_rows,
        (bot_lbl_row - top_lbl_row + 1) as usize,
        "Expected -15m vertical guide '┆' on every plot row:\n{empty_out}"
    );

    // Feed 30 minutes of 1 Hz readings declining from 72 bpm to 56 bpm
    let t0 = 1_700_000_000_000i64;
    for sec in 0..=1800 {
        let bpm = 72.0 - (sec as f64 / 1800.0) * 16.0;
        app.handle_event(TuiEvent::ipc(IpcEvent::HrSample(HrSampleEvent {
            ts_ms: t0 + sec * 1_000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
            wearable_id: "w-1".into(),
            session_id: Some("s-1".into()),
        })));
    }

    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();
    let out = buffer_to_string(buf);

    let (_, top_row) = find_text_coords(buf, "74bpm").expect("auto-scaled top label 74bpm");
    let (_, bot_row) = find_text_coords(buf, "54bpm").expect("auto-scaled bottom label 54bpm");

    // Every chart column (from chart_x to chart_x + chart_w) should have at least one Braille cell
    // for a continuous 30-minute 1 Hz trace.
    let (now_col, _) = find_text_coords(buf, "Now").unwrap();
    let (start_col, _) = find_text_coords(buf, "-30m").unwrap();
    let chart_right = now_col + 2; // "Now" ends at chart_x + chart_w - 1
    let mut cols_with_braille = 0usize;
    let total_cols = (chart_right - start_col + 1) as usize;
    for x in start_col..=chart_right {
        let has_braille = (top_row..=bot_row).any(|y| {
            buf[(x, y)]
                .symbol()
                .chars()
                .next()
                .is_some_and(is_non_blank_braille)
        });
        if has_braille {
            cols_with_braille += 1;
        }
    }
    assert_eq!(
        cols_with_braille, total_cols,
        "Expected continuous Braille trace across all {total_cols} columns, got {cols_with_braille}:\n{out}"
    );
}

#[test]
fn test_dashboard_fixed_30m_axis_tick_drift_and_equal_timestamps() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        Some("Chest"),
    )];

    // 1. Feed a 2-minute (120s) burst of 1 Hz readings
    let t0 = 1_700_000_000_000i64;
    for sec in 0..=120 {
        let bpm = 60.0 + (sec as f64 / 120.0) * 6.0;
        app.handle_event(TuiEvent::ipc(IpcEvent::HrSample(HrSampleEvent {
            ts_ms: t0 + sec * 1_000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
            wearable_id: "w-1".into(),
            session_id: Some("s-1".into()),
        })));
    }

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf1 = terminal.backend().buffer().clone();
    let out1 = buffer_to_string(&buf1);

    let (start_col, _) = find_text_coords(&buf1, "-30m").unwrap();
    let (now_col, _) = find_text_coords(&buf1, "Now").unwrap();
    let chart_right = now_col + 2;
    let (_, top_row) = find_text_coords(&buf1, "69bpm").unwrap();
    let (_, bot_row) = find_text_coords(&buf1, "57bpm").unwrap();

    let braille_cols = |buf: &Buffer| -> Vec<u16> {
        (start_col..=chart_right)
            .filter(|&x| {
                (top_row..=bot_row).any(|y| {
                    buf[(x, y)]
                        .symbol()
                        .chars()
                        .next()
                        .is_some_and(is_non_blank_braille)
                })
            })
            .collect()
    };

    let cols_initial = braille_cols(&buf1);
    assert!(
        !cols_initial.is_empty(),
        "2-minute burst should render Braille trace:\n{out1}"
    );
    let burst_cutoff = chart_right.saturating_sub(8);
    assert!(
        cols_initial.iter().all(|&x| x >= burst_cutoff),
        "2-minute burst must stay anchored near Now (>= {burst_cutoff}), got {cols_initial:?}:\n{out1}"
    );

    // 2. Advance 20 minutes (4800 ticks * 250ms) during Signal Lost while connected -> trace drifts leftward
    app.enrolled_wearables[0].status = StreamStatus::SignalLost;
    for _ in 0..4800 {
        app.handle_event(TuiEvent::Tick);
    }
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf2 = terminal.backend().buffer().clone();
    let out2 = buffer_to_string(&buf2);
    let cols_shifted = braille_cols(&buf2);
    assert!(
        !cols_shifted.is_empty(),
        "Shifted 2-minute trace should still be visible at -22m..-20m:\n{out2}"
    );
    let mid_col = start_col + (chart_right - start_col) / 2;
    assert!(
        cols_shifted.iter().all(|&x| x < mid_col),
        "After 20m of ticks, 2m trace must sit left of -15m (< {mid_col}), leaving trailing dropout at Now; got {cols_shifted:?}:\n{out2}"
    );

    // 3. While disconnected, ticks must NOT advance window_end_ms
    app.daemon_connected = false;
    for _ in 0..4800 {
        app.handle_event(TuiEvent::Tick);
    }
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf3 = terminal.backend().buffer().clone();
    assert_eq!(
        braille_cols(&buf3),
        cols_shifted,
        "Ticks while disconnected must not advance the window"
    );

    // 4. Equal-timestamp fixture renders safely at the right edge without panics
    let mut eq_app = TuiApp::new(false, false, false);
    eq_app.daemon_connected = true;
    eq_app.enrolled_wearables = app.enrolled_wearables.clone();
    for bpm in [70.0, 65.0, 60.0] {
        eq_app.handle_event(TuiEvent::ipc(IpcEvent::HrSample(HrSampleEvent {
            ts_ms: 1_700_000_000_000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
            wearable_id: "w-1".into(),
            session_id: Some("s-1".into()),
        })));
    }
    terminal
        .draw(|f| eq_app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let eq_buf = terminal.backend().buffer();
    let eq_cols: Vec<u16> = (start_col..=chart_right)
        .filter(|&x| {
            (top_row..=bot_row).any(|y| {
                eq_buf[(x, y)]
                    .symbol()
                    .chars()
                    .next()
                    .is_some_and(is_non_blank_braille)
            })
        })
        .collect();
    assert_eq!(
        eq_cols,
        vec![chart_right],
        "Equal-timestamp fixture must plot safely at the right edge"
    );
}

#[test]
fn test_dashboard_gap_breaking_and_dynamic_y_autoscaling() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(90),
        Some("Chest"),
    )];

    // 4 segments across 24 minutes separated by:
    // - Gap 1: > 5s silent timestamp jump (minutes 3..6)
    // - Gap 2: NoContact with bogus 140 bpm (minutes 9..12)
    // - Gap 3: bpm <= 20.0 & NaN (minutes 15..18)
    // Valid HRs stay strictly within 58.0..62.0 bpm -> padded 56..64 -> min span 12 -> 54..66 bpm
    let t0 = 1_700_000_000_000i64;
    let push = |app: &mut TuiApp, sec: i64, bpm: f64, contact: ContactStatus| {
        app.handle_event(TuiEvent::ipc(IpcEvent::HrSample(HrSampleEvent {
            ts_ms: t0 + sec * 1_000,
            bpm,
            rr_ms: vec![],
            contact_status: contact,
            wearable_id: "w-1".into(),
            session_id: Some("s-1".into()),
        })));
    };

    // Segment 1: 0..180s
    for sec in 0..=180 {
        push(
            &mut app,
            sec,
            58.0 + (sec as f64 / 180.0) * 4.0,
            ContactStatus::Contact,
        );
    }
    // Gap 1: silent jump 181..360s (180s > 5s)
    // Segment 2: 360..540s
    for sec in 360..=540 {
        push(
            &mut app,
            sec,
            62.0 - ((sec - 360) as f64 / 180.0) * 4.0,
            ContactStatus::Contact,
        );
    }
    // Gap 2: NoContact 541..720s (with bogus 140 bpm that must NOT skew Y-axis)
    for sec in 541..720 {
        push(&mut app, sec, 140.0, ContactStatus::NoContact);
    }
    // Segment 3: 720..900s
    for sec in 720..=900 {
        push(
            &mut app,
            sec,
            58.0 + ((sec - 720) as f64 / 180.0) * 4.0,
            ContactStatus::Contact,
        );
    }
    // Gap 3: invalid bpm <= 20.0 and NaN 901..1080s
    for sec in 901..1080 {
        let bpm = if sec % 2 == 0 { 18.0 } else { f64::NAN };
        push(&mut app, sec, bpm, ContactStatus::Contact);
    }
    // Segment 4: 1080..1260s
    for sec in 1080..=1260 {
        push(
            &mut app,
            sec,
            62.0 - ((sec - 1080) as f64 / 180.0) * 4.0,
            ContactStatus::Contact,
        );
    }

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer();
    let out = buffer_to_string(buf);

    // Dynamic Y-axis auto-scaling: [58, 62] -> padded [56, 64] -> expanded to 12 bpm span [54, 66]
    let (_, top_row) = find_text_coords(buf, "66bpm").expect("auto-scaled 66bpm label");
    let (_, bot_row) = find_text_coords(buf, "54bpm").expect("auto-scaled 54bpm label");

    let (start_col, _) = find_text_coords(buf, "-30m").unwrap();
    let (now_col, _) = find_text_coords(buf, "Now").unwrap();
    let chart_right = now_col + 2;

    // Count distinct contiguous column runs of Braille glyphs across the chart.
    // 4 valid segments separated by 3 outages must produce 4 separate runs with empty gap columns between them!
    let mut runs = 0usize;
    let mut in_run = false;
    for x in start_col..=chart_right {
        let has_braille = (top_row..=bot_row).any(|y| {
            buf[(x, y)]
                .symbol()
                .chars()
                .next()
                .is_some_and(is_non_blank_braille)
        });
        if has_braille && !in_run {
            runs += 1;
            in_run = true;
        } else if !has_braille {
            in_run = false;
        }
    }
    assert_eq!(
        runs, 4,
        "Expected 4 disconnected Braille segments separated by empty gap columns:\n{out}"
    );
}

#[test]
fn test_battery_hidden_when_disconnected_on_dashboard_and_wearables() {
    let mut app = TuiApp::new(false, false, false);
    app.daemon_connected = true;
    app.enrolled_wearables = vec![
        make_wearable(
            "w-1",
            "AA:BB:CC:11:22:33",
            Some("Polar H10"),
            StreamStatus::Disconnected,
            Some(85),
            Some("Chest"),
        ),
        make_wearable(
            "w-2",
            "AA:BB:CC:44:55:66",
            Some("Wrist Watch"),
            StreamStatus::Connecting,
            Some(74),
            Some("Wrist"),
        ),
    ];

    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();

    // 1. Dashboard with Disconnected primary wearable must show (--) and hide 85%
    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let dash_dc = buffer_to_string(terminal.backend().buffer());
    assert!(
        dash_dc.contains("Wearable: Polar H10 (--)"),
        "Dashboard must show (--) when disconnected:\n{dash_dc}"
    );
    assert!(
        !dash_dc.contains("85%"),
        "Dashboard must not display ghost battery percentage:\n{dash_dc}"
    );

    // 2. Wearables tab: Disconnected row shows -- (not 85%), Connecting row shows 74%
    app.active_tab = Tab::Wearables;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let wear_out = buffer_to_string(terminal.backend().buffer());
    assert!(
        !wear_out.contains("85%"),
        "Wearables table must not display ghost battery for Disconnected row:\n{wear_out}"
    );
    assert!(
        wear_out.contains("74%"),
        "Wearables table must display battery for Connecting row:\n{wear_out}"
    );

    // 3. Dashboard with SignalLost / Connecting connected states still displays battery
    app.enrolled_wearables[0].status = StreamStatus::SignalLost;
    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let dash_sig_lost = buffer_to_string(terminal.backend().buffer());
    assert!(
        dash_sig_lost.contains("Wearable: Polar H10 (85%)"),
        "Dashboard must show battery during SignalLost:\n{dash_sig_lost}"
    );

    // 4. Daemon disconnected -> battery hidden on both Dashboard and Wearables
    app.handle_ipc(IpcEvent::Disconnected);
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let dash_offline = buffer_to_string(terminal.backend().buffer());
    assert!(
        dash_offline.contains("Wearable: Polar H10 (--)"),
        "Dashboard must show (--) when daemon is disconnected:\n{dash_offline}"
    );
    assert!(!dash_offline.contains("85%"));

    app.active_tab = Tab::Wearables;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let wear_offline = buffer_to_string(terminal.backend().buffer());
    assert!(
        !wear_offline.contains("85%") && !wear_offline.contains("74%"),
        "Wearables table must hide battery when daemon is disconnected:\n{wear_offline}"
    );
}

#[test]
fn test_grace_tick_activity_hold_banner_and_hit_map() {
    use bpmute::ipc::GraceTickEvent;

    // 1. Legacy GraceTickEvent JSON without `phase` deserializes with `GracePhase::Countdown`
    let legacy_tick: GraceTickEvent = serde_json::from_value(serde_json::json!({
        "session_id": "s-legacy",
        "remaining_sec": 23,
        "total_sec": 30,
        "power_action": "suspend",
        "dry_run": false,
        "planned_steps": ["Pause Media", "Suspend"]
    }))
    .expect("legacy GraceTickEvent JSON without phase must deserialize");
    assert_eq!(legacy_tick.phase, GracePhase::Countdown);

    for (ascii, no_color) in [(false, false), (true, true)] {
        let mut app = TuiApp::new(false, ascii, no_color);
        app.daemon_connected = true;

        // Countdown GraceTick -> GRACE: 23s
        app.handle_ipc(IpcEvent::GraceTick(legacy_tick.clone()));
        let mut term_80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term_80
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let out_countdown = buffer_to_string(term_80.backend().buffer());
        assert!(
            out_countdown.contains("GRACE: 23s"),
            "countdown tick must render GRACE: 23s (ascii={ascii}, no_color={no_color}):\n{out_countdown}"
        );
        assert!(!out_countdown.contains("ACTIVITY HOLD:"));

        // ActivityHold GraceTick -> ACTIVITY HOLD: 10s (with populated steps exercising clipping at 80x24)
        let hold_tick = GraceTickEvent {
            session_id: "s-hold".into(),
            remaining_sec: 10,
            total_sec: 30,
            power_action: bpmute::config::PowerAction::Suspend,
            dry_run: false,
            planned_steps: vec![
                "Pause Media".into(),
                "Custom Hook".into(),
                "Lock Screen".into(),
                "Suspend".into(),
            ],
            phase: GracePhase::ActivityHold,
        };
        app.handle_ipc(IpcEvent::GraceTick(hold_tick));
        term_80
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let out_hold_80 = buffer_to_string(term_80.backend().buffer());
        assert!(
            out_hold_80.contains("ACTIVITY HOLD: 10s"),
            "activity hold tick must render ACTIVITY HOLD: 10s at 80x24 (ascii={ascii}, no_color={no_color}):\n{out_hold_80}"
        );
        assert!(out_hold_80.contains("[c] Cancel"));
        assert!(out_hold_80.contains("[s] Snooze"));

        // Verify HitMap targets on 80x24
        let buf_80 = term_80.backend().buffer();
        let (c_col, c_row) = find_text_coords(buf_80, "[c] Cancel").unwrap();
        let (s_col, s_row) = find_text_coords(buf_80, "[s] Snooze").unwrap();
        assert_eq!(
            app.handle_event(mouse_left_click(c_col + 1, c_row)),
            Some(TuiCommand::CancelGrace)
        );
        assert_eq!(
            app.handle_event(mouse_left_click(s_col + 1, s_row)),
            Some(TuiCommand::SnoozeGrace(None))
        );

        // Verify wide layout (>= 96 cols) renders full [c] Cancel (I'm Awake) and HitMap
        let mut term_wide = Terminal::new(TestBackend::new(104, 24)).unwrap();
        term_wide
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let buf_wide = term_wide.backend().buffer();
        let (wc_col, wc_row) = find_text_coords(buf_wide, "[c] Cancel (I'm Awake)").unwrap();
        let (ws_col, ws_row) = find_text_coords(buf_wide, "[s] Snooze").unwrap();
        assert_eq!(
            app.handle_event(mouse_left_click(wc_col + 18, wc_row)),
            Some(TuiCommand::CancelGrace)
        );
        assert_eq!(
            app.handle_event(mouse_left_click(ws_col + 2, ws_row)),
            Some(TuiCommand::SnoozeGrace(None))
        );

        // Terminal GraceTick(0) clears grace_state
        app.handle_ipc(IpcEvent::GraceTick(GraceTickEvent {
            session_id: "s-hold".into(),
            remaining_sec: 0,
            total_sec: 30,
            power_action: bpmute::config::PowerAction::Suspend,
            dry_run: false,
            planned_steps: vec!["Pause Media".into(), "Suspend".into()],
            phase: GracePhase::ActivityHold,
        }));
        assert!(app.grace_state.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_tui_reopen_preserves_30m_trailing_gap_after_disconnect() {
    use bpmute::daemon::WearableEvent;
    use bpmute::sleep_engine::{HrPacket, StreamState};
    use bpmute::storage::WearableDescriptor;
    use chrono::TimeZone;
    use common::daemon::TestWearableSource;

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);
    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 22, 10, 0, 0).unwrap();
    let clock = Arc::new(VirtualClock::starting_at(start_utc));
    let (source, w_tx) = TestWearableSource::new();

    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_wearable_source(Arc::new(source)),
    )
    .await
    .unwrap();

    let desc = WearableDescriptor {
        mac: "EC:09:86:B0:EC:05".to_string(),
        address_type: "random".to_string(),
        alias: Some("Watch".to_string()),
        advertised_name: Some("HUAWEI WATCH HR-C05".to_string()),
        supports_rr: false,
        supports_contact: true,
    };
    let t0 = start_utc.timestamp_millis();
    daemon
        .core()
        .persistence
        .upsert_wearable(desc.clone(), t0)
        .await
        .unwrap();

    // 1. Open TUI #1 while connected and stream a 2-minute HR burst
    let (mut app1, mut event_rx1, shutdown_tx1, bridge_task1) =
        spawn_tui_bridge_session(&paths.socket_path);
    wait_for_app_state(&mut app1, &mut event_rx1, |a| {
        a.daemon_connected && !a.enrolled_wearables.is_empty()
    })
    .await;

    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t0,
        },
    })
    .await
    .unwrap();

    for sec in 0..=120 {
        let bpm = 60.0 + (sec as f64 / 120.0) * 6.0;
        w_tx.send(WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: HrPacket {
                ts_ms: t0 + sec * 1_000,
                bpm,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
        })
        .await
        .unwrap();
    }

    let last_sample_ts = t0 + 120_000;
    wait_for_app_state(&mut app1, &mut event_rx1, |a| {
        a.sparkline_data
            .samples
            .back()
            .is_some_and(|s| s.ts_ms == last_sample_ts)
    })
    .await;

    // Advance virtual time to match the 2-minute burst and disconnect wearable
    tokio::time::advance(Duration::from_secs(120)).await;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Disconnected,
            ts_ms: last_sample_ts,
        },
    })
    .await
    .unwrap();
    wait_for_app_state(&mut app1, &mut event_rx1, |a| {
        a.active_wearable()
            .is_some_and(|w| w.status == StreamStatus::Disconnected)
    })
    .await;

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let (cols_initial, start_col, chart_right, out1) =
        render_dashboard_braille_cols(&mut terminal, &mut app1, "69bpm", "57bpm");
    let chart_w = chart_right - start_col + 1;
    assert!(
        !cols_initial.is_empty(),
        "Initial burst must render Braille trace:\n{out1}"
    );
    let burst_cutoff = chart_right.saturating_sub(8);
    assert!(
        cols_initial.iter().all(|&x| x >= burst_cutoff),
        "Initial burst must sit near Now (>= {burst_cutoff}), got {cols_initial:?}:\n{out1}"
    );

    // Close TUI #1 while wearable stays disconnected
    let _ = shutdown_tx1.send(true);
    let _ = bridge_task1.await;

    // 2. Advance virtual time 10 minutes while disconnected, then open a fresh TUI #2
    tokio::time::advance(Duration::from_secs(600)).await;
    tokio::task::yield_now().await;

    let (mut app2, mut event_rx2, shutdown_tx2, bridge_task2) =
        spawn_tui_bridge_session(&paths.socket_path);
    wait_for_app_state(&mut app2, &mut event_rx2, |a| {
        a.daemon_connected
            && !a.enrolled_wearables.is_empty()
            && !a.sparkline_data.samples.is_empty()
    })
    .await;

    assert_eq!(
        app2.sparkline_data.samples.back().unwrap().ts_ms,
        last_sample_ts,
        "Daemon Snapshot must preserve original sample timestamps"
    );
    assert!(
        app2.sparkline_data
            .window_end_ms
            .is_some_and(|end| end >= last_sample_ts + 600_000),
        "Reopened TUI window_end_ms must reflect >=10m elapsed since disconnect (expected >= {}, got {:?})",
        last_sample_ts + 600_000,
        app2.sparkline_data.window_end_ms
    );
    assert_eq!(
        app2.latest_bpm, None,
        "Reopened TUI must not hydrate stale BPM while disconnected"
    );
    assert!(!app2.contact_ok);

    let (cols_reopen, _, _, out2) =
        render_dashboard_braille_cols(&mut terminal, &mut app2, "69bpm", "57bpm");
    assert!(
        !cols_reopen.is_empty(),
        "Reopened TUI after 10m disconnect must still show historical trace:\n{out2}"
    );
    let gap_cutoff = chart_right.saturating_sub(chart_w / 4);
    assert!(
        cols_reopen.iter().all(|&x| x < gap_cutoff),
        "Reopened TUI trace must sit left of >=10m trailing gap (< {gap_cutoff}), not flush at Now; got {cols_reopen:?}:\n{out2}"
    );

    let _ = shutdown_tx2.send(true);
    let _ = bridge_task2.await;

    // 3. Advance another 25 minutes (>= 35m after disconnect) and reopen TUI #3 -> stale trace clipped empty
    tokio::time::advance(Duration::from_secs(1500)).await;
    tokio::task::yield_now().await;

    let (mut app3, mut event_rx3, shutdown_tx3, bridge_task3) =
        spawn_tui_bridge_session(&paths.socket_path);
    wait_for_app_state(&mut app3, &mut event_rx3, |a| {
        a.daemon_connected
            && !a.enrolled_wearables.is_empty()
            && !a.sparkline_data.samples.is_empty()
    })
    .await;

    assert_eq!(app3.latest_bpm, None);
    assert!(!app3.contact_ok);

    let (cols_expired, _, _, out3) =
        render_dashboard_braille_cols(&mut terminal, &mut app3, "100bpm", "50bpm");
    assert!(
        cols_expired.is_empty(),
        "After >30m disconnect, reopened TUI must clip stale trace empty, got {cols_expired:?}:\n{out3}"
    );

    let _ = shutdown_tx3.send(true);
    let _ = bridge_task3.await;
    daemon.shutdown().await;
}

#[test]
fn test_dashboard_snapshot_server_now_ms_edge_cases() {
    use bpmute::ipc::{EnrolledWearableStatus, SnapshotEvent};

    let base_status = make_daemon_status(ScheduleConfig::default());
    let disconnected_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Disconnected,
        None,
        Some("Chest"),
    )];
    let streaming_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(88),
        Some("Chest"),
    )];
    let connecting_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:11:22:33",
        Some("Polar H10"),
        StreamStatus::Connecting,
        Some(88),
        Some("Chest"),
    )];

    let t0 = 1_700_000_000_000i64;
    let last_ts = t0 + 120_000;
    let ring: Vec<HrSampleEvent> = (0..=120)
        .map(|sec| HrSampleEvent {
            ts_ms: t0 + sec * 1_000,
            bpm: 60.0 + (sec as f64 / 120.0) * 6.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
            wearable_id: "w-1".into(),
            session_id: Some("s-1".into()),
        })
        .collect();

    let apply_snapshot = |wearables: Vec<EnrolledWearableStatus>,
                          hr_ring_buffer: Vec<HrSampleEvent>,
                          server_now_ms: Option<i64>| {
        let mut app = TuiApp::new(false, false, false);
        app.enrolled_wearables = wearables;
        app.handle_ipc(IpcEvent::Snapshot(Box::new(SnapshotEvent {
            status: base_status.clone(),
            hr_ring_buffer,
            alerts: vec![],
            server_now_ms,
        })));
        app
    };

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // 1. server_now_ms = last_ts + 20m -> trace sits left of -15m, Tick advances further, stale BPM cleared
    let now_20m = last_ts + 20 * 60_000;
    let mut app_20m = apply_snapshot(disconnected_wearables.clone(), ring.clone(), Some(now_20m));
    assert_eq!(app_20m.sparkline_data.window_end_ms, Some(now_20m));
    assert_eq!(app_20m.latest_bpm, None);
    assert!(!app_20m.contact_ok);
    let (cols_20m, start_col, chart_right, out_20m) =
        render_dashboard_braille_cols(&mut terminal, &mut app_20m, "69bpm", "57bpm");
    let mid_col = start_col + (chart_right - start_col) / 2;
    assert!(
        !cols_20m.is_empty() && cols_20m.iter().all(|&x| x < mid_col),
        "Snapshot at +20m must sit left of -15m (< {mid_col}), got {cols_20m:?}:\n{out_20m}"
    );
    app_20m.handle_event(TuiEvent::Tick);
    assert_eq!(app_20m.sparkline_data.window_end_ms, Some(now_20m + 250));

    // 2. server_now_ms = last_ts + 35m -> all stale samples clipped empty, default 100..50bpm Y bounds
    let mut app_35m = apply_snapshot(
        disconnected_wearables.clone(),
        ring.clone(),
        Some(last_ts + 35 * 60_000),
    );
    assert_eq!(app_35m.latest_bpm, None);
    assert!(!app_35m.contact_ok);
    let (cols_35m, _, _, out_35m) =
        render_dashboard_braille_cols(&mut terminal, &mut app_35m, "100bpm", "50bpm");
    assert!(
        cols_35m.is_empty(),
        "Snapshot at +35m must clip stale samples empty, got {cols_35m:?}:\n{out_35m}"
    );

    // 3. server_now_ms = None (legacy JSON payload without field) -> anchors at max_sample_ts (near Now)
    let legacy_snapshot: SnapshotEvent = serde_json::from_value(json!({
        "status": base_status,
        "hr_ring_buffer": ring,
        "alerts": []
    }))
    .expect("legacy Snapshot JSON without server_now_ms must deserialize");
    assert_eq!(legacy_snapshot.server_now_ms, None);
    let mut app_none = apply_snapshot(streaming_wearables.clone(), ring.clone(), None);
    assert_eq!(app_none.sparkline_data.window_end_ms, Some(last_ts));
    assert_eq!(app_none.latest_bpm, Some(66.0));
    assert!(app_none.contact_ok);
    let (cols_none, _, chart_right, out_none) =
        render_dashboard_braille_cols(&mut terminal, &mut app_none, "69bpm", "57bpm");
    let burst_cutoff = chart_right.saturating_sub(8);
    assert!(
        !cols_none.is_empty() && cols_none.iter().all(|&x| x >= burst_cutoff),
        "Legacy Snapshot without server_now_ms must stay anchored near Now (>= {burst_cutoff}):\n{out_none}"
    );

    // 4. server_now_ms < last_ts -> clamped to max_ts via max_ts.max(now)
    let app_skew = apply_snapshot(
        streaming_wearables.clone(),
        ring.clone(),
        Some(last_ts - 60_000),
    );
    assert_eq!(app_skew.sparkline_data.window_end_ms, Some(last_ts));
    assert_eq!(app_skew.latest_bpm, Some(66.0));
    assert!(app_skew.contact_ok);

    // 5. Empty hr_ring_buffer with server_now_ms: Some(now) -> window_end_ms stays None
    let app_empty = apply_snapshot(
        disconnected_wearables.clone(),
        vec![],
        Some(last_ts + 600_000),
    );
    assert_eq!(app_empty.sparkline_data.window_end_ms, None);
    assert_eq!(app_empty.latest_bpm, None);
    assert!(!app_empty.contact_ok);

    // 6. Fresh live Snapshot (<= 5s old, Streaming) hydrates latest_bpm and contact_ok
    let app_live = apply_snapshot(
        streaming_wearables.clone(),
        ring.clone(),
        Some(last_ts + 1_000),
    );
    assert_eq!(app_live.latest_bpm, Some(66.0));
    assert!(app_live.contact_ok);

    // 7. Stale Snapshot (> 5s old) even while Connecting/Streaming clears latest_bpm and contact_ok
    let app_connecting_stale = apply_snapshot(connecting_wearables, ring.clone(), Some(now_20m));
    assert_eq!(app_connecting_stale.latest_bpm, None);
    assert!(!app_connecting_stale.contact_ok);
    let app_streaming_stale = apply_snapshot(streaming_wearables, ring.clone(), Some(now_20m));
    assert_eq!(app_streaming_stale.latest_bpm, None);
    assert!(!app_streaming_stale.contact_ok);

    // 8. Disconnected wearable clears latest_bpm and contact_ok even if sample timestamp is 1s old
    let app_dc_race = apply_snapshot(disconnected_wearables, ring, Some(last_ts + 1_000));
    assert_eq!(app_dc_race.latest_bpm, None);
    assert!(!app_dc_race.contact_ok);
}

#[test]
fn test_tuiapp_tracks_session_close_deadline_and_counts_down_on_ticks() {
    let mut status = make_daemon_status(ScheduleConfig::default());
    let deadline_ms = 1_700_000_120_001i64; // 2 minutes window + 1ms
    status.session_close_deadline_ms = Some(deadline_ms);

    let mut app = TuiApp::new(false, false, false);
    assert_eq!(app.session_close_deadline_ms, None);
    assert_eq!(app.session_close_remaining_sec(), None);

    // 1. Initial Snapshot hydrates session_close_deadline_ms, daemon_clock_offset_ms, and daemon_now_ms
    let server_now = 1_700_000_000_000i64;
    app.handle_ipc(IpcEvent::Snapshot(Box::new(bpmute::ipc::SnapshotEvent {
        status: status.clone(),
        hr_ring_buffer: vec![],
        alerts: vec![],
        server_now_ms: Some(server_now),
    })));

    assert_eq!(app.session_close_deadline_ms, Some(deadline_ms));
    assert!(app.daemon_clock_offset_ms.is_some());
    assert_eq!(app.daemon_now_ms, Some(server_now));
    // Remaining sec at server_now: 120_001.saturating_sub(1).div_ceil(1000) = 120 sec (2m 0s)
    assert_eq!(app.session_close_remaining_sec(), Some(120));
    assert_eq!(
        bpmute::tui::format_close_countdown(app.session_close_remaining_sec().unwrap()),
        "2m 0s"
    );

    // 2. UI ticks advance daemon_now_ms smoothly without extra IPC
    // 4 ticks = 1 second
    for _ in 0..4 {
        app.handle_event(TuiEvent::Tick);
    }
    assert_eq!(app.daemon_now_ms, Some(server_now + 1_000));
    // Remaining sec is now 119 sec (1m 59s)
    assert_eq!(app.session_close_remaining_sec(), Some(119));
    assert_eq!(
        bpmute::tui::format_close_countdown(app.session_close_remaining_sec().unwrap()),
        "1m 59s"
    );

    // 3. Live StateChanged tightens deadline or clears it
    let tightened_deadline = 1_700_000_030_001i64;
    status.session_close_deadline_ms = Some(tightened_deadline);
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));
    assert_eq!(app.session_close_deadline_ms, Some(tightened_deadline));
    // At server_now + 1000: remaining is (30_001 - 1000) = 29_001 -> 29 sec
    assert_eq!(app.session_close_remaining_sec(), Some(29));
    assert_eq!(
        bpmute::tui::format_close_countdown(app.session_close_remaining_sec().unwrap()),
        "0m 29s"
    );

    // 4. StateChanged clearing deadline (e.g. streaming resumed) reverts it to None
    status.session_close_deadline_ms = None;
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));
    assert_eq!(app.session_close_deadline_ms, None);
    assert_eq!(app.session_close_remaining_sec(), None);

    // 5. Disconnection clears deadline and clock offset
    app.session_close_deadline_ms = Some(deadline_ms);
    app.handle_ipc(IpcEvent::Disconnected);
    assert_eq!(app.session_close_deadline_ms, None);
    assert_eq!(app.daemon_clock_offset_ms, None);
    assert_eq!(app.daemon_now_ms, None);
}

#[test]
fn test_dashboard_and_history_render_close_countdown_and_end_session_action() {
    let deadline_ms = 1_700_000_120_001i64;
    let server_now = 1_700_000_000_000i64;

    let mut status = make_daemon_status(ScheduleConfig::default());
    status.monitoring_state = MonitoringState::Candidate;
    status.session_close_deadline_ms = Some(deadline_ms);

    let mut app = TuiApp::new(false, false, false);
    app.handle_ipc(IpcEvent::Snapshot(Box::new(bpmute::ipc::SnapshotEvent {
        status: status.clone(),
        hr_ring_buffer: vec![],
        alerts: vec![],
        server_now_ms: Some(server_now),
    })));

    let active_session = make_history_session(
        "sess-closing",
        "Watch",
        server_now - 600_000,
        server_now,
        SessionStatus::Active,
        40,
    );
    app.history_sessions = vec![active_session.clone()];
    app.selected_session_idx = 0;

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // 1. Dashboard rendering: Sleep State card and Footer
    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer().clone();

    // Verify row 0 preserves "State: Candidate"
    assert!(find_text_coords(&buf, "State: Candidate").is_some());
    // Verify row 1 renders "Closing in 2m 0s"
    assert!(find_text_coords(&buf, "Closing in 2m 0s").is_some());
    // Verify footer contains "[E] End Session"
    assert!(find_text_coords(&buf, "[E] End Session").is_some());

    // Verify clicking footer "[E] End Session" triggers SessionEnd command
    let (end_col, end_row) = find_text_coords(&buf, "[E] End Session").unwrap();
    let cmd = app.handle_event(mouse_left_click(end_col + 1, end_row));
    assert_eq!(cmd, Some(TuiCommand::SessionEnd));

    // Simulate daemon push confirming session closure
    let mut closed_entry = active_session.clone();
    closed_entry.status = SessionStatus::Closed;
    closed_entry.end_reason = Some(SessionEndReason::ManualClose);
    app.handle_ipc(IpcEvent::SessionClosed(Box::new(make_session_detail(
        &closed_entry,
        vec![],
    ))));
    status.monitoring_state = MonitoringState::Idle;
    status.session_close_deadline_ms = None;
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));
    assert_eq!(app.monitoring_state, MonitoringState::Idle);
    assert_eq!(app.history_sessions[0].status, SessionStatus::Closed);
    assert_eq!(
        app.history_sessions[0].end_reason,
        Some(SessionEndReason::ManualClose)
    );

    // 2. History rendering: [CLOSING] badge, detail countdown, and Footer
    // Re-arm closing state for History test
    status.monitoring_state = MonitoringState::Candidate;
    status.session_close_deadline_ms = Some(deadline_ms);
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));
    app.history_sessions[0].status = SessionStatus::Active;
    app.history_sessions[0].end_reason = None;

    app.active_tab = Tab::History;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_hist = terminal.backend().buffer().clone();

    // Verify session list row renders "[CLOSING]"
    assert!(find_text_coords(&buf_hist, "[CLOSING]").is_some());
    // Verify detail pane header shows "Outcome: Closing in 2m 0s"
    assert!(find_text_coords(&buf_hist, "Outcome: Closing in 2m 0s").is_some());
    // Verify History footer also contains "[E] End Session"
    assert!(find_text_coords(&buf_hist, "[E] End Session").is_some());
    let (h_col, h_row) = find_text_coords(&buf_hist, "[E] End Session").unwrap();
    let cmd_hist = app.handle_event(mouse_left_click(h_col + 1, h_row));
    assert_eq!(cmd_hist, Some(TuiCommand::SessionEnd));

    // 3. Clear deadline (streaming resumes / session closes) -> lines revert cleanly and [E] End Session disappears
    status.session_close_deadline_ms = None;
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));

    app.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_resumed = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_resumed, "Closing in").is_none());
    assert!(find_text_coords(&buf_resumed, "P(SleepNREM):").is_some());
    assert!(find_text_coords(&buf_resumed, "[E] End Session").is_none());

    app.active_tab = Tab::History;
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_hist_resumed = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_hist_resumed, "[CLOSING]").is_none());
    assert!(find_text_coords(&buf_hist_resumed, "Closing in").is_none());
    assert!(find_text_coords(&buf_hist_resumed, "[E] End Session").is_none());

    // 4. Pressing 'E' or 'e' is a no-op when Idle or deadline is None
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('e')))),
        None
    );
    app.active_tab = Tab::Dashboard;
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );

    // 5. Pressing 'E' when closing triggers SessionEnd
    status.monitoring_state = MonitoringState::Candidate;
    status.session_close_deadline_ms = Some(deadline_ms);
    app.handle_ipc(IpcEvent::StateChanged(status.clone()));
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        Some(TuiCommand::SessionEnd)
    );
    // Lowercase 'e' does not trigger SessionEnd (History tab has no 'e' binding)
    app.active_tab = Tab::History;
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('e')))),
        None
    );

    // 6. Verification with --ascii and NO_COLOR themes at 80x24
    let mut app_ascii = TuiApp::new_with_theme(false, Theme::new(true, true), false);
    app_ascii.handle_ipc(IpcEvent::Snapshot(Box::new(bpmute::ipc::SnapshotEvent {
        status: status.clone(),
        hr_ring_buffer: vec![],
        alerts: vec![],
        server_now_ms: Some(server_now),
    })));
    app_ascii.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app_ascii.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_ascii = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_ascii, "State: Candidate").is_some());
    assert!(find_text_coords(&buf_ascii, "Closing in 2m 0s").is_some());
    assert!(find_text_coords(&buf_ascii, "[E] End Session").is_some());

    app_ascii.active_tab = Tab::History;
    app_ascii.history_sessions = vec![make_history_session(
        "sess-closing-ascii",
        "Watch",
        server_now - 600_000,
        server_now,
        SessionStatus::Active,
        40,
    )];
    terminal
        .draw(|f| app_ascii.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_ascii_hist = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_ascii_hist, "[CLOSING]").is_some());
    assert!(find_text_coords(&buf_ascii_hist, "Outcome: Closing in 2m 0s").is_some());
    assert!(find_text_coords(&buf_ascii_hist, "[E] End Session").is_some());

    // 7. Compact 60x18 viewport verification (CODING_STANDARDS.md)
    let mut term_compact = Terminal::new(TestBackend::new(60, 18)).unwrap();
    app.active_tab = Tab::Dashboard;
    term_compact
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_compact_dash = term_compact.backend().buffer().clone();
    assert!(find_text_coords(&buf_compact_dash, "Closing in 2m 0s").is_some());
    assert!(find_text_coords(&buf_compact_dash, "[E] End Session").is_some());

    app.active_tab = Tab::History;
    term_compact
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_compact_hist = term_compact.backend().buffer().clone();
    assert!(find_text_coords(&buf_compact_hist, "[CLOSING]").is_some());
    assert!(find_text_coords(&buf_compact_hist, "Closing in").is_some());
    assert!(find_text_coords(&buf_compact_hist, "[E]").is_some());
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_tui_bridge_session_close_countdown_and_end_session_flow() {
    use bpmute::daemon::WearableEvent;
    use bpmute::sleep_engine::{HrPacket, StreamState};
    use bpmute::storage::WearableDescriptor;
    use chrono::TimeZone;
    use common::daemon::TestWearableSource;

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);
    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    let start_utc = Utc.with_ymd_and_hms(2026, 11, 22, 10, 0, 0).unwrap();
    let clock = Arc::new(VirtualClock::starting_at(start_utc));
    let (source, w_tx) = TestWearableSource::new();

    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_wearable_source(Arc::new(source)),
    )
    .await
    .unwrap();

    let desc = WearableDescriptor {
        mac: "EC:09:86:B0:EC:05".to_string(),
        address_type: "random".to_string(),
        alias: Some("Watch".to_string()),
        advertised_name: Some("HUAWEI WATCH HR-C05".to_string()),
        supports_rr: false,
        supports_contact: true,
    };
    let t0 = start_utc.timestamp_millis();
    daemon
        .core()
        .persistence
        .upsert_wearable(desc.clone(), t0)
        .await
        .unwrap();

    // Virtual-time keepalive ticker: prevents Tokio paused-time auto-advance from
    // jumping across the 15-minute gap deadline while tasks park on Unix socket I/O
    // and SQLite worker threads (ADR-0007 / docs/agents/testing.md).
    let (stop_ticker_tx, mut stop_ticker_rx) = watch::channel(false);
    let ticker_task = tokio::spawn(async move {
        while !*stop_ticker_rx.borrow() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                _ = stop_ticker_rx.changed() => break,
            }
        }
    });

    // 1. Open TUI #1 while daemon is connected
    let (mut app1, mut event_rx1, cmd_tx1, shutdown_tx1, bridge_task1) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);
    wait_for_app_state(&mut app1, &mut event_rx1, |a| {
        a.daemon_connected && !a.enrolled_wearables.is_empty()
    })
    .await;

    // While Idle, [E] End Session is hidden and pressing 'E' is a no-op
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app1.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_none());
    assert_eq!(
        app1.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );

    // 2. Start streaming and send packets to open a Monitoring Session
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t0,
        },
    })
    .await
    .unwrap();

    for sec in 0..=15 {
        w_tx.send(WearableEvent::HrPacket {
            wearable: desc.clone(),
            packet: HrPacket {
                ts_ms: t0 + sec * 1_000,
                bpm: 65.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
        })
        .await
        .unwrap();
    }

    wait_for_app_state_with_cmds(&mut app1, &mut event_rx1, Some(&cmd_tx1), |a| {
        a.monitoring_state != MonitoringState::Idle
    })
    .await;

    // While Streaming, [E] End Session is hidden in both footers and pressing 'E' is a no-op
    terminal
        .draw(|f| app1.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_none());
    assert_eq!(
        app1.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );

    app1.active_tab = Tab::History;
    terminal
        .draw(|f| app1.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_none());
    assert_eq!(
        app1.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );

    // 3. Disconnect wearable -> enters gap with 15-minute countdown (ADR-0012)
    let t_dc = t0 + 15_000;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Disconnected,
            ts_ms: t_dc,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app1, &mut event_rx1, Some(&cmd_tx1), |a| {
        a.session_close_deadline_ms.is_some() && !a.history_sessions.is_empty()
    })
    .await;

    // Verify Dashboard rendering: Sleep State card row 0 & 1, footer [E] End Session
    app1.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app1.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_dc = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_dc, "State: Warmup").is_some());
    assert!(find_text_coords(&buf_dc, "Closing in").is_some());
    assert!(find_text_coords(&buf_dc, "[E] End Session").is_some());

    // Verify History rendering: [CLOSING] and Outcome: Closing in ...
    app1.active_tab = Tab::History;
    terminal
        .draw(|f| app1.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_hist_dc = terminal.backend().buffer().clone();
    assert!(find_text_coords(&buf_hist_dc, "[CLOSING]").is_some());
    assert!(find_text_coords(&buf_hist_dc, "Outcome: Closing in").is_some());
    assert!(find_text_coords(&buf_hist_dc, "[E] End Session").is_some());

    // 4. Test TUI reopen mid-countdown: close TUI #1, advance 60s, open fresh TUI #2
    let _ = shutdown_tx1.send(true);
    let _ = bridge_task1.await;

    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;

    let (mut app2, mut event_rx2, cmd_tx2, shutdown_tx2, bridge_task2) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.daemon_connected
            && a.session_close_deadline_ms.is_some()
            && !a.history_sessions.is_empty()
    })
    .await;

    // Remaining seconds reflects the elapsed 60 seconds (15m window -> ~14m remaining)
    let rem_sec = app2
        .session_close_remaining_sec()
        .expect("remaining sec must be present");
    assert!(
        (820..=860).contains(&rem_sec),
        "Expected remaining sec ~840s (14m) after 60s elapsed; got {rem_sec}"
    );

    app2.active_tab = Tab::Dashboard;
    terminal
        .draw(|f| app2.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "Closing in").is_some());
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_some());

    // 5. Test reconnect clearing: Wearable reconnects and resumes streaming
    let t_resume = t_dc + 65_000;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t_resume,
        },
    })
    .await
    .unwrap();

    w_tx.send(WearableEvent::HrPacket {
        wearable: desc.clone(),
        packet: HrPacket {
            ts_ms: t_resume,
            bpm: 66.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.session_close_deadline_ms.is_none()
    })
    .await;

    // Reverts row 1 to P(SleepNREM) and hides [E] End Session
    terminal
        .draw(|f| app2.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "Closing in").is_none());
    assert!(find_text_coords(terminal.backend().buffer(), "P(SleepNREM):").is_some());
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_none());
    assert_eq!(
        app2.handle_event(TuiEvent::Key(key(KeyCode::Char('E')))),
        None
    );

    // Complete Warmup into Monitoring so manual closure persists session #1 as Closed.
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams::warmup(t_resume + 1_000),
    )
    .await;
    wait_for_app_state_with_budget(&mut app2, &mut event_rx2, Some(&cmd_tx2), 2000, |a| {
        a.monitoring_state == MonitoringState::Monitoring
    })
    .await;

    // 6. Disconnect again and test mouse click closure
    let t_dc2 = t_resume + 505_000;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Disconnected,
            ts_ms: t_dc2,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.session_close_deadline_ms.is_some()
    })
    .await;

    terminal
        .draw(|f| app2.render(f.area(), f.buffer_mut()))
        .unwrap();
    let (click_col, click_row) =
        find_text_coords(terminal.backend().buffer(), "[E] End Session").unwrap();

    // Mouse click immediately returns SessionEnd command (no optimistic mutation)
    let click_cmd = app2.handle_event(mouse_left_click(click_col + 1, click_row));
    assert_eq!(click_cmd, Some(TuiCommand::SessionEnd));

    // Dispatch the SessionEnd command over the real socket
    cmd_tx2.send(click_cmd.unwrap()).await.unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.monitoring_state == MonitoringState::Idle
            && a.session_close_deadline_ms.is_none()
            && a.history_sessions
                .first()
                .is_some_and(|s| s.status == SessionStatus::Closed)
            && a.op_feedback
                .as_ref()
                .is_some_and(|f| f.message == "Monitoring session ended")
    })
    .await;

    // Verify concise status feedback in banner
    terminal
        .draw(|f| app2.render(f.area(), f.buffer_mut()))
        .unwrap();
    assert!(find_text_coords(terminal.backend().buffer(), "Monitoring session ended").is_some());
    assert!(find_text_coords(terminal.backend().buffer(), "[E] End Session").is_none());

    // 7. Test keyboard 'E' closure on subsequent incomplete-Warmup session -> discards from History
    let t_new = t_dc2 + 10_000;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t_new,
        },
    })
    .await
    .unwrap();

    w_tx.send(WearableEvent::HrPacket {
        wearable: desc.clone(),
        packet: HrPacket {
            ts_ms: t_new,
            bpm: 64.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.monitoring_state != MonitoringState::Idle && a.history_sessions.len() == 2
    })
    .await;

    // Disconnect
    let t_dc3 = t_new + 5_000;
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Disconnected,
            ts_ms: t_dc3,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.session_close_deadline_ms.is_some()
    })
    .await;

    // Key 'E' immediately invokes session.end and discards incomplete-Warmup session #2
    let key_cmd = app2.handle_event(TuiEvent::Key(key(KeyCode::Char('E'))));
    assert_eq!(key_cmd, Some(TuiCommand::SessionEnd));
    cmd_tx2.send(key_cmd.unwrap()).await.unwrap();

    wait_for_app_state_with_cmds(&mut app2, &mut event_rx2, Some(&cmd_tx2), |a| {
        a.monitoring_state == MonitoringState::Idle
            && a.session_close_deadline_ms.is_none()
            && a.history_sessions.len() == 1
            && a.history_sessions[0].end_reason == Some(SessionEndReason::ManualClose)
            && a.op_feedback
                .as_ref()
                .is_some_and(|f| f.message == "Incomplete Warmup session discarded")
    })
    .await;

    let _ = shutdown_tx2.send(true);
    let _ = bridge_task2.await;
    let _ = stop_ticker_tx.send(true);
    let _ = ticker_task.await;
    daemon.shutdown().await;
}

#[test]
fn test_dashboard_standby_badge_live_telemetry_rendering() {
    use bpmute::config::{ClockTime, ScheduleConfig};
    use bpmute::ipc::protocol::HrSampleEvent;
    use bpmute::sleep_engine::ContactStatus;

    let schedule = ScheduleConfig {
        active_hours_enabled: true,
        start: ClockTime::new(23, 0).unwrap(),
        end: ClockTime::new(8, 0).unwrap(),
    };

    let build_test_app =
        |no_color: bool, ascii: bool, schedule_cfg: ScheduleConfig, armed: bool| {
            let mut app = TuiApp::new(false, no_color, ascii);
            app.daemon_connected = true;
            let mut status = make_daemon_status(schedule_cfg);
            status.monitoring_state = MonitoringState::Standby;
            status.armed = armed;
            app.daemon_status = Some(status);
            app.monitoring_state = MonitoringState::Standby;
            app.armed = armed;
            app.latest_bpm = Some(68.0);
            app.contact_ok = true;
            app.sparkline_data.quiet_wake_baseline = Some(72.0);
            app.sparkline_data.sleeping_hr = Some(58.0);
            app.enrolled_wearables = vec![make_wearable(
                "w-1",
                "AA:BB:CC:11:22:33",
                Some("Polar H10"),
                StreamStatus::Streaming,
                Some(85),
                Some("Chest"),
            )];
            app.sparkline_data.push_sample(HrSampleEvent {
                bpm: 68.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
                wearable_id: "w-1".into(),
                session_id: None,
                ts_ms: 1_700_000_000_000,
            });
            app
        };

    // 1. Outside Active Hours (active_hours_enabled=true, armed=false): [STANDBY - Arms at 23:00]
    let mut app = build_test_app(false, false, schedule.clone(), false);
    render_canonical_viewports(&mut app, |buf, w, h| {
        let out = buffer_to_string(buf);
        assert!(
            find_text_coords(buf, "State: Standby").is_some(),
            "expected State: Standby at {w}x{h} in:\n{out}"
        );
        assert!(
            find_text_coords(buf, "[STANDBY - Arms at 23:00]").is_some(),
            "expected Standby badge at {w}x{h} in:\n{out}"
        );
        assert!(
            find_text_coords(buf, "68 BPM").is_some(),
            "expected live BPM at {w}x{h} in:\n{out}"
        );
        if w >= 80 {
            assert!(
                find_text_coords(buf, "(85%)").is_some(),
                "expected battery at {w}x{h} in:\n{out}"
            );
        }
    });

    // 2. ASCII and NO_COLOR mode outside Active Hours across 80x24 and 60x18
    let mut app_ascii = build_test_app(true, true, schedule.clone(), false);
    render_canonical_viewports(&mut app_ascii, |buf_ascii, w, h| {
        let out_ascii = buffer_to_string(buf_ascii);
        assert!(
            out_ascii.is_ascii(),
            "must be strictly ASCII at {w}x{h} in:\n{out_ascii}"
        );
        assert!(
            find_text_coords(buf_ascii, "State: Standby").is_some(),
            "expected State: Standby at {w}x{h} in:\n{out_ascii}"
        );
        assert!(
            find_text_coords(buf_ascii, "[STANDBY - Arms at 23:00]").is_some(),
            "expected Standby badge at {w}x{h} in:\n{out_ascii}"
        );
        assert!(
            find_text_coords(buf_ascii, "68 BPM").is_some(),
            "expected live BPM at {w}x{h} in:\n{out_ascii}"
        );
        if w >= 80 {
            assert!(
                find_text_coords(buf_ascii, "(85%)").is_some(),
                "expected battery at {w}x{h} in:\n{out_ascii}"
            );
        }

        // NO_COLOR check: every cell Color::Reset
        for y in 0..buf_ascii.area.height {
            for x in 0..buf_ascii.area.width {
                let cell = &buf_ascii[(x, y)];
                assert_eq!(cell.fg, Color::Reset);
                assert_eq!(cell.bg, Color::Reset);
            }
        }
    });

    // 3. Post-sleep Standby inside Active Hours (armed=true) and 24/7 mode (active_hours_enabled=false)
    let schedule_24_7 = ScheduleConfig {
        active_hours_enabled: false,
        ..schedule.clone()
    };
    for (label, sched_case) in [
        ("inside_active_hours", schedule.clone()),
        ("24_7_mode", schedule_24_7),
    ] {
        for (no_color, ascii) in [(false, false), (true, true)] {
            let mut post_app = build_test_app(no_color, ascii, sched_case.clone(), true);
            render_canonical_viewports(&mut post_app, |buf, w, h| {
                let out = buffer_to_string(buf);
                if ascii {
                    assert!(
                        out.is_ascii(),
                        "{label} must be strictly ASCII at {w}x{h} in:\n{out}"
                    );
                }
                assert!(
                    find_text_coords(buf, "State: Standby").is_some(),
                    "{label}: expected State: Standby at {w}x{h} in:\n{out}"
                );
                assert!(
                    find_text_coords(buf, "[STANDBY - Session ended]").is_some(),
                    "{label}: expected [STANDBY - Session ended] at {w}x{h} in:\n{out}"
                );
                assert!(
                    find_text_coords(buf, "[STANDBY - Arms at").is_none(),
                    "{label}: must not show Arms at in post-sleep Standby at {w}x{h} in:\n{out}"
                );
                assert!(
                    find_text_coords(buf, "68 BPM").is_some(),
                    "{label}: expected live BPM at {w}x{h} in:\n{out}"
                );
            });
        }
    }
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_tui_bridge_standby_and_live_telemetry_e2e() {
    use bpmute::daemon::WearableEvent;
    use bpmute::sleep_engine::{ContactStatus, HrPacket, StreamState};
    use bpmute::storage::WearableDescriptor;
    use chrono::{Local, TimeZone};
    use common::daemon::TestWearableSource;

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);

    // 14:00 Local time is outside active hours [23:00, 08:00)
    let local_14h = Local.with_ymd_and_hms(2026, 11, 19, 14, 0, 0).unwrap();
    let start_utc = local_14h.with_timezone(&Utc);
    let t0 = start_utc.timestamp_millis();
    let clock = Arc::new(VirtualClock::starting_at(start_utc));

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = bpmute::config::ClockTime::new(23, 0).unwrap();
    loaded.config.schedule.end = bpmute::config::ClockTime::new(8, 0).unwrap();

    let (source, w_tx) = TestWearableSource::new();

    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_wearable_source(Arc::new(source)),
    )
    .await
    .unwrap();

    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:77".to_string(),
        address_type: "public".to_string(),
        alias: Some("Standby Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    daemon
        .core()
        .persistence
        .upsert_wearable(desc.clone(), t0)
        .await
        .unwrap();

    let (mut app, mut event_rx, cmd_tx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);

    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.daemon_connected && !a.enrolled_wearables.is_empty()
    })
    .await;

    // Connect wearable outside active hours -> transitions to Standby
    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t0,
        },
    })
    .await
    .unwrap();

    // Stream telemetry HrPacket (65 BPM)
    w_tx.send(WearableEvent::HrPacket {
        wearable: desc.clone(),
        packet: HrPacket {
            ts_ms: t0 + 1_000,
            bpm: 65.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.monitoring_state == MonitoringState::Standby
            && a.latest_bpm == Some(65.0)
            && !a.sparkline_data.samples.is_empty()
    })
    .await;

    // Verify rendering in 80x24 baseline
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    let out = buffer_to_string(&buf);

    assert!(
        find_text_coords(&buf, "State: Standby").is_some(),
        "expected State: Standby in:\n{out}"
    );
    assert!(
        find_text_coords(&buf, "[STANDBY - Arms at 23:00]").is_some(),
        "expected Standby badge in:\n{out}"
    );
    assert!(
        find_text_coords(&buf, "65 BPM").is_some(),
        "expected 65 BPM in:\n{out}"
    );

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_tui_bridge_post_sleep_standby_session_ended_e2e() {
    use bpmute::daemon::WearableEvent;
    use bpmute::ipc::IpcClient;
    use bpmute::sleep_engine::{ContactStatus, HrPacket, StreamState};
    use bpmute::storage::WearableDescriptor;
    use chrono::{Local, TimeZone};
    use common::daemon::TestWearableSource;

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);

    // 23:00 Local time inside [22:00, 08:00) Active Hours
    let local_23h = Local.with_ymd_and_hms(2026, 11, 19, 23, 0, 0).unwrap();
    let start_utc = local_23h.with_timezone(&Utc);
    let t0 = start_utc.timestamp_millis();
    let clock = Arc::new(VirtualClock::starting_at(start_utc));

    let mut loaded =
        LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();
    loaded.config.schedule.active_hours_enabled = true;
    loaded.config.schedule.start = bpmute::config::ClockTime::new(22, 0).unwrap();
    loaded.config.schedule.end = bpmute::config::ClockTime::new(8, 0).unwrap();

    let (source, w_tx) = TestWearableSource::new();

    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_wearable_source(Arc::new(source)),
    )
    .await
    .unwrap();

    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:66".to_string(),
        address_type: "public".to_string(),
        alias: Some("PostSleep Strap".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    daemon
        .core()
        .persistence
        .upsert_wearable(desc.clone(), t0)
        .await
        .unwrap();

    let (mut app, mut event_rx, cmd_tx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);

    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.daemon_connected && !a.enrolled_wearables.is_empty()
    })
    .await;

    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            status: StreamStatus::Streaming,
            ts_ms: t0,
        },
    })
    .await
    .unwrap();

    // Warmup (500s) + sleep descent (700s) -> Sleeping
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams::warmup(t0 + 1000),
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(500)).await;

    common::daemon::send_sleep_descent_stream(&w_tx, &desc, t0 + 501 * 1000, 700, 68.0, 58.0).await;
    tokio::time::advance(std::time::Duration::from_secs(700)).await;

    common::tui::wait_for_app_state_with_budget(
        &mut app,
        &mut event_rx,
        Some(&cmd_tx),
        5000,
        |a| a.monitoring_state == MonitoringState::Sleeping,
    )
    .await;

    // 25 min sustained wakefulness inside Active Hours -> post-sleep Standby (armed=true)
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: t0 + 1201 * 1000,
            count_sec: 1500,
            base_bpm: 80.0,
            bpm_amplitude: 2.6,
            contact: ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(1500)).await;

    // Stream live HR while in post-sleep Standby
    w_tx.send(WearableEvent::HrPacket {
        wearable: desc.clone(),
        packet: HrPacket {
            ts_ms: t0 + 2701 * 1000,
            bpm: 74.0,
            rr_ms: vec![810.0],
            contact_status: ContactStatus::Contact,
        },
    })
    .await
    .unwrap();

    common::tui::wait_for_app_state_with_budget(
        &mut app,
        &mut event_rx,
        Some(&cmd_tx),
        5000,
        |a| {
            a.monitoring_state == MonitoringState::Standby
                && a.armed
                && a.latest_bpm == Some(74.0)
                && a.history_sessions.len() == 1
        },
    )
    .await;

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    let out = buffer_to_string(&buf);
    assert!(
        find_text_coords(&buf, "[STANDBY - Session ended]").is_some(),
        "expected [STANDBY - Session ended] inside Active Hours in:\n{out}"
    );
    assert!(
        find_text_coords(&buf, "74 BPM").is_some(),
        "expected live 74 BPM in:\n{out}"
    );

    // Advance past 08:00 (outside Active Hours) and send a packet -> switches to [STANDBY - Arms at 22:00]
    let remaining_to_0805 = (9 * 3600 + 5 * 60) - 2701;
    tokio::time::advance(std::time::Duration::from_secs(remaining_to_0805 as u64)).await;
    w_tx.send(WearableEvent::HrPacket {
        wearable: desc,
        packet: HrPacket {
            ts_ms: t0 + (9 * 3600 + 5 * 60) * 1000,
            bpm: 72.0,
            rr_ms: vec![833.0],
            contact_status: ContactStatus::Contact,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.monitoring_state == MonitoringState::Standby && !a.armed
    })
    .await;

    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_out = terminal.backend().buffer().clone();
    let out_after = buffer_to_string(&buf_out);
    assert!(
        find_text_coords(&buf_out, "[STANDBY - Arms at 22:00]").is_some(),
        "expected [STANDBY - Arms at 22:00] after crossing window end in:\n{out_after}"
    );

    // Confirm SQLite still has only 1 session (no phantom second session)
    let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
    let list = rpc
        .request("session.list", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(list["total_count"], 1);

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon.shutdown().await;
}

#[test]
fn test_sleeping_dashboard_actions_keyboard_mouse_ascii_and_viewports() {
    let mut status = common::tui::make_daemon_status(ScheduleConfig::default());
    status.monitoring_state = MonitoringState::Sleeping;

    let mut app = TuiApp::new(false, false, false);
    app.handle_event(TuiEvent::ipc(IpcEvent::Connected(status)));
    app.enrolled_wearables = vec![make_wearable(
        "w-1",
        "AA:BB:CC:DD:EE:11",
        Some("Polar H10"),
        StreamStatus::Streaming,
        Some(85),
        Some("Chest"),
    )];
    app.latest_bpm = Some(55.0);
    app.latest_p_sleep = Some(0.95);

    for (w, h, ascii, no_color) in [
        (60, 18, false, false),
        (80, 24, false, false),
        (104, 30, false, false),
        (80, 24, true, true),
        (60, 18, true, false),
    ] {
        app.theme = Theme::new(no_color, ascii);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let out = buffer_to_string(buf);
        assert!(
            out.contains("SLEEPING"),
            "Sleeping banner missing at {w}x{h} (ascii={ascii}):\n{out}"
        );
        let (awake_col, awake_row) = find_text_coords_in_row(buf, 1, "[c] I'm Awake (FP)")
            .unwrap_or_else(|| panic!("missing [c] I'm Awake (FP) on row 1 at {w}x{h}:\n{out}"));
        let (snooze_col, snooze_row) = find_text_coords_in_row(buf, 1, "[s] Snooze")
            .unwrap_or_else(|| panic!("missing [s] Snooze on row 1 at {w}x{h}:\n{out}"));
        if ascii {
            assert!(
                out.is_ascii(),
                "ASCII mode at {w}x{h} leaked non-ASCII characters:\n{out}"
            );
        }

        assert_eq!(
            app.handle_event(mouse_left_click(awake_col + 2, awake_row)),
            Some(TuiCommand::CancelGrace),
            "clicking [c] I'm Awake (FP) at {w}x{h} must dispatch CancelGrace"
        );
        assert_eq!(
            app.handle_event(mouse_left_click(snooze_col + 2, snooze_row)),
            Some(TuiCommand::SnoozeGrace(None)),
            "clicking [s] Snooze at {w}x{h} must dispatch SnoozeGrace"
        );
    }

    // Footer on Dashboard also exposes clickable Sleeping actions
    app.theme = Theme::new(false, false);
    let mut term_80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term_80
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf_80 = term_80.backend().buffer();
    let (fc_col, fc_row) = find_footer_coords(buf_80, "[c] I'm Awake").unwrap();
    let (fs_col, fs_row) = find_footer_coords(buf_80, "[s] Snooze").unwrap();
    assert_eq!(
        app.handle_event(mouse_left_click(fc_col + 1, fc_row)),
        Some(TuiCommand::CancelGrace)
    );
    assert_eq!(
        app.handle_event(mouse_left_click(fs_col + 1, fs_row)),
        Some(TuiCommand::SnoozeGrace(None))
    );

    // Keyboard 'c' and 's' on Dashboard dispatch CancelGrace and SnoozeGrace
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('c')))),
        Some(TuiCommand::CancelGrace)
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('s')))),
        Some(TuiCommand::SnoozeGrace(None))
    );

    // On Wearables tab while Sleeping, 'c' must remain Reconnect (no conflict!)
    app.active_tab = Tab::Wearables;
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('c')))),
        Some(TuiCommand::WearableConnect {
            id: "w-1".to_string()
        })
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('s')))),
        None
    );

    // Offline daemon must not expose Sleeping recovery controls
    app.active_tab = Tab::Dashboard;
    app.daemon_connected = false;
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('c')))),
        None
    );
    assert_eq!(
        app.handle_event(TuiEvent::Key(key(KeyCode::Char('s')))),
        None
    );
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_sleeping_recovery_im_awake_and_snooze_tui_e2e() {
    use bpmute::daemon::{WearableDescriptor, WearableEvent};
    use bpmute::sleep_engine::{StreamState, StreamStatus};

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);

    let executor = Arc::new(FakeActionExecutor::new());
    executor.set_playing_players(&["org.mpris.MediaPlayer2.mpv"]);

    let cli_overrides = CliOverrides::default();
    let mut loaded = LoadedConfig::load(&paths.config_file, &env, &cli_overrides).unwrap();
    loaded.config.actions = ActionsConfig {
        pause_media: true,
        power_action: PowerAction::None,
        grace_period_sec: Some(10),
        snooze_duration_min: 10,
        ..ActionsConfig::default()
    };

    let t0_dt = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 11, 19, 23, 0, 0).unwrap();
    let t0 = t0_dt.timestamp_millis();
    let clock = Arc::new(VirtualClock::starting_at(t0_dt));
    let (source, w_tx) = common::daemon::TestWearableSource::new();
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, Arc::new(env), clock)
            .with_wearable_source(Arc::new(source))
            .with_action_executor(executor),
    )
    .await
    .unwrap();

    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:11".to_string(),
        address_type: "public".to_string(),
        alias: Some("Polar H10".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };
    daemon
        .core()
        .persistence
        .upsert_wearable(desc.clone(), t0)
        .await
        .unwrap();

    let (mut app, mut event_rx, cmd_tx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);
    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.daemon_connected
    })
    .await;

    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            ts_ms: t0,
            status: StreamStatus::Streaming,
        },
    })
    .await
    .unwrap();

    // Warmup (500s) + sleep descent (700s) -> Sleeping
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams::warmup(t0 + 1000),
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(500)).await;

    common::daemon::send_sleep_descent_stream(&w_tx, &desc, t0 + 501 * 1000, 700, 68.0, 55.0).await;
    tokio::time::advance(std::time::Duration::from_secs(700)).await;

    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Sleeping && a.grace_state.is_none()
    })
    .await;

    // Advance past 15-min Rapid Wake Window (960s) with sleep HR
    common::daemon::send_sleep_descent_stream(&w_tx, &desc, t0 + 1201 * 1000, 960, 55.0, 54.0)
        .await;
    tokio::time::advance(std::time::Duration::from_secs(960)).await;
    tokio::task::yield_now().await;

    // 1. Click [s] Snooze on the Dashboard banner over real socket
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    assert!(find_text_coords_in_row(&buf, 1, "[c] I'm Awake (FP)").is_some());
    let (s_col, s_row) = find_text_coords_in_row(&buf, 1, "[s] Snooze").unwrap();
    let snooze_cmd = app
        .handle_event(mouse_left_click(s_col + 1, s_row))
        .unwrap();
    cmd_tx.send(snooze_cmd).await.unwrap();

    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Monitoring
    })
    .await;

    // Verify banner disappears once back in Monitoring
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let out_after_snooze = buffer_to_string(terminal.backend().buffer());
    assert!(!out_after_snooze.contains("[c] I'm Awake (FP)"));

    // 2. Wait past 10m snooze with wake HR, re-enter Sleeping, then press 'c' (I'm Awake FP)
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams {
            start_ts_ms: t0 + 2161 * 1000,
            count_sec: 700,
            base_bpm: 68.0,
            bpm_amplitude: 2.2,
            contact: ContactStatus::Contact,
        },
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(700)).await;

    common::daemon::send_sleep_descent_stream(&w_tx, &desc, t0 + 2861 * 1000, 700, 68.0, 54.0)
        .await;
    tokio::time::advance(std::time::Duration::from_secs(700)).await;

    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Sleeping && a.grace_state.is_none()
    })
    .await;

    let awake_cmd = app
        .handle_event(TuiEvent::Key(key(KeyCode::Char('c'))))
        .unwrap();
    assert_eq!(awake_cmd, TuiCommand::CancelGrace);
    cmd_tx.send(awake_cmd).await.unwrap();

    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Monitoring
    })
    .await;

    // Close session and verify persisted counts
    drop(w_tx);
    let mut rpc = IpcClient::connect(&paths.socket_path).await.unwrap();
    let mut verified_closed = false;
    for _ in 0..50 {
        let list = rpc
            .request("session.list", serde_json::json!({}))
            .await
            .unwrap();
        if list["total_count"] == 1 && list["sessions"][0]["status"] == "closed" {
            let sid = list["sessions"][0]["id"].as_str().unwrap();
            let detail = rpc
                .request("session.get", serde_json::json!({ "id": sid }))
                .await
                .unwrap();
            assert_eq!(detail["session"]["snooze_count"], 1);
            assert_eq!(detail["session"]["rapid_wake_fp_count"], 1);
            verified_closed = true;
            break;
        }
        tokio::time::advance(std::time::Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
    }
    assert!(
        verified_closed,
        "session must close and persist recovery counts"
    );

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon.shutdown().await;
}

#[test]
fn test_tui_dashboard_renders_settling_countdown_across_viewports_and_ascii() {
    let server_now = 1_700_000_000_000i64;
    let settling_until_ms = server_now + 1_200_001i64; // 20m 0s remaining

    let mut status = make_daemon_status(ScheduleConfig::default());
    status.monitoring_state = MonitoringState::Monitoring;
    status.settling_until_ms = Some(settling_until_ms);

    for (ascii, no_color) in [(false, false), (true, true)] {
        let mut app = TuiApp::new(false, ascii, no_color);
        assert_eq!(app.settling_until_ms, None);
        assert_eq!(app.settling_remaining_sec(), None);

        app.handle_ipc(IpcEvent::Snapshot(Box::new(bpmute::ipc::SnapshotEvent {
            status: status.clone(),
            hr_ring_buffer: vec![],
            alerts: vec![],
            server_now_ms: Some(server_now),
        })));
        assert_eq!(app.settling_until_ms, Some(settling_until_ms));
        assert_eq!(app.settling_remaining_sec(), Some(1200));

        for (w, h) in [(80, 24), (60, 18)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| app.render(f.area(), f.buffer_mut()))
                .unwrap();
            let out = buffer_to_string(terminal.backend().buffer());
            assert!(
                out.contains("State: Monitoring") && out.contains("Settling: 20m 0s"),
                "Dashboard must render Settling countdown at {w}x{h} (ascii={ascii}):\n{out}"
            );
            if ascii {
                assert!(
                    out.is_ascii(),
                    "ASCII Dashboard output must stay ASCII:\n{out}"
                );
            }
        }

        // Advance 4 UI ticks (1s) -> 19m 59s
        for _ in 0..4 {
            app.handle_event(TuiEvent::Tick);
        }
        assert_eq!(app.settling_remaining_sec(), Some(1199));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let out_tick = buffer_to_string(terminal.backend().buffer());
        assert!(
            out_tick.contains("Settling: 19m 59s"),
            "Tick must advance Settling countdown:\n{out_tick}"
        );

        // StateChanged clearing settling_until_ms restores P(SleepNREM) display
        let mut cleared_status = status.clone();
        cleared_status.settling_until_ms = None;
        app.handle_ipc(IpcEvent::StateChanged(cleared_status));
        assert_eq!(app.settling_until_ms, None);
        assert_eq!(app.settling_remaining_sec(), None);
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let out_cleared = buffer_to_string(terminal.backend().buffer());
        assert!(
            !out_cleared.contains("Settling:") && out_cleared.contains("P(SleepNREM):"),
            "Cleared settling_until_ms must revert to P(SleepNREM):\n{out_cleared}"
        );

        // Disconnect clears settling_until_ms
        app.handle_ipc(IpcEvent::StateChanged(status.clone()));
        assert_eq!(app.settling_until_ms, Some(settling_until_ms));
        app.handle_ipc(IpcEvent::Disconnected);
        assert_eq!(app.settling_until_ms, None);

        // SessionDiscarded clears settling_until_ms even if StateChanged arrives separately
        app.handle_ipc(IpcEvent::StateChanged(status.clone()));
        assert_eq!(app.settling_until_ms, Some(settling_until_ms));
        app.handle_ipc(IpcEvent::SessionDiscarded(
            bpmute::ipc::SessionDiscardedEvent {
                session_id: "sess-discard".to_string(),
                wearable_id: "w-1".to_string(),
                end_reason: bpmute::sleep_engine::SessionEndReason::StreamEnded,
            },
        ));
        assert_eq!(app.settling_until_ms, None);
    }
}

#[test]
fn test_tui_dashboard_settling_controls_key_mouse_eligibility_and_ascii() {
    use bpmute::ipc::protocol::{SettleAction, SettleParams};

    let server_now = 1_700_000_000_000i64;
    let settling_until_ms = server_now + 900_000i64;

    for (ascii, no_color) in [(false, false), (true, true)] {
        let mut app = TuiApp::new(false, ascii, no_color);

        // 1. Disconnected / Idle / Standby / Confirmed / Sleeping omit [w] and [k] and ignore keys.
        for state in [
            MonitoringState::Idle,
            MonitoringState::Standby,
            MonitoringState::Confirmed,
            MonitoringState::Sleeping,
        ] {
            let mut status = make_daemon_status(ScheduleConfig::default());
            status.monitoring_state = state;
            app.handle_ipc(IpcEvent::Snapshot(Box::new(bpmute::ipc::SnapshotEvent {
                status,
                hr_ring_buffer: vec![],
                alerts: vec![],
                server_now_ms: Some(server_now),
            })));
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|f| app.render(f.area(), f.buffer_mut()))
                .unwrap();
            let out = buffer_to_string(terminal.backend().buffer());
            assert!(
                !out.contains("[w]") && !out.contains("[k]"),
                "state {state} must not render [w]/[k]:\n{out}"
            );
            assert_eq!(
                app.handle_event(TuiEvent::Key(key(KeyCode::Char('w')))),
                None
            );
            assert_eq!(
                app.handle_event(TuiEvent::Key(key(KeyCode::Char('k')))),
                None
            );
        }

        // 2. Monitoring without settling: shows [w] Settle, hides [k] Skip, emits Start on key & click.
        let mut mon_status = make_daemon_status(ScheduleConfig::default());
        mon_status.monitoring_state = MonitoringState::Monitoring;
        mon_status.settling_until_ms = None;
        app.handle_ipc(IpcEvent::StateChanged(mon_status.clone()));

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let out = buffer_to_string(&buf);
        assert!(out.contains("[w] Settle"), "expected [w] Settle:\n{out}");
        assert!(!out.contains("[k] Skip"), "unexpected [k] Skip:\n{out}");
        if ascii {
            assert!(out.is_ascii());
        }

        let cmd_w = app.handle_event(TuiEvent::Key(key(KeyCode::Char('w'))));
        assert_eq!(
            cmd_w,
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Start,
                duration_sec: None,
            }))
        );
        // No optimistic mutation before daemon StateChanged.
        assert_eq!(app.settling_until_ms, None);
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('k')))),
            None
        );

        let (w_col, w_row) = find_text_coords_in_row(&buf, 23, "[w] Settle").unwrap();
        assert_eq!(
            app.handle_event(mouse_left_click(w_col + 1, w_row)),
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Start,
                duration_sec: None,
            }))
        );

        // 3. Monitoring with active settling: shows [w] Extend and [k] Skip, works at 80x24 and 60x18.
        let mut active_status = mon_status;
        active_status.settling_until_ms = Some(settling_until_ms);
        app.handle_ipc(IpcEvent::StateChanged(active_status.clone()));

        for (w, h) in [(80, 24), (60, 18)] {
            let mut t_vp = Terminal::new(TestBackend::new(w, h)).unwrap();
            t_vp.draw(|f| app.render(f.area(), f.buffer_mut())).unwrap();
            let vp_buf = t_vp.backend().buffer().clone();
            let vp_out = buffer_to_string(&vp_buf);
            if ascii {
                assert!(
                    vp_out.is_ascii(),
                    "ASCII viewport {w}x{h} leaked unicode:\n{vp_out}"
                );
            }
            assert!(
                vp_out.contains("[w] Extend"),
                "expected [w] Extend at {w}x{h}:\n{vp_out}"
            );
            assert!(
                vp_out.contains("[k] Skip"),
                "expected [k] Skip at {w}x{h}:\n{vp_out}"
            );
            let footer_row = h - 1;
            let (ext_col, ext_row) = find_text_coords_in_row(&vp_buf, footer_row, "[w] Extend")
                .unwrap_or_else(|| panic!("missing [w] Extend hit target at {w}x{h}:\n{vp_out}"));
            assert_eq!(
                app.handle_event(mouse_left_click(ext_col + 1, ext_row)),
                Some(TuiCommand::SettleControl(SettleParams {
                    action: SettleAction::Extend,
                    duration_sec: None,
                }))
            );
            let (skip_col, skip_row) = find_text_coords_in_row(&vp_buf, footer_row, "[k] Skip")
                .unwrap_or_else(|| panic!("missing [k] Skip hit target at {w}x{h}:\n{vp_out}"));
            assert_eq!(
                app.handle_event(mouse_left_click(skip_col + 1, skip_row)),
                Some(TuiCommand::SettleControl(SettleParams {
                    action: SettleAction::Skip,
                    duration_sec: None,
                }))
            );
        }

        // Elapsed settling_until_ms before StateChanged disables [k] Skip and reverts [w] to Settle.
        let mut elapsed_status = active_status;
        elapsed_status.settling_until_ms = Some(server_now);
        app.handle_ipc(IpcEvent::StateChanged(elapsed_status));
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let elapsed_out = buffer_to_string(terminal.backend().buffer());
        assert!(elapsed_out.contains("[w] Settle"));
        assert!(!elapsed_out.contains("[k] Skip"));
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('w')))),
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Start,
                duration_sec: None,
            }))
        );
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('k')))),
            None
        );

        // Restore active settling for 80x24 key checks.
        let mut active_status2 = make_daemon_status(ScheduleConfig::default());
        active_status2.monitoring_state = MonitoringState::Monitoring;
        active_status2.settling_until_ms = Some(settling_until_ms);
        app.handle_ipc(IpcEvent::StateChanged(active_status2));

        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('w')))),
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Extend,
                duration_sec: None,
            }))
        );
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('k')))),
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Skip,
                duration_sec: None,
            }))
        );

        // 4. Candidate shows [w] Settle (not [k] Skip) and emits Start.
        let mut cand_status = make_daemon_status(ScheduleConfig::default());
        cand_status.monitoring_state = MonitoringState::Candidate;
        app.handle_ipc(IpcEvent::StateChanged(cand_status));
        terminal
            .draw(|f| app.render(f.area(), f.buffer_mut()))
            .unwrap();
        let cand_out = buffer_to_string(terminal.backend().buffer());
        assert!(cand_out.contains("[w] Settle"));
        assert!(!cand_out.contains("[k] Skip"));
        assert_eq!(
            app.handle_event(TuiEvent::Key(key(KeyCode::Char('w')))),
            Some(TuiCommand::SettleControl(SettleParams {
                action: SettleAction::Start,
                duration_sec: None,
            }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn test_real_socket_tui_dashboard_settling_start_extend_skip_and_candidate_cancel_e2e() {
    use bpmute::daemon::{DaemonHandle, DaemonOptions, VirtualClock, WearableEvent};
    use bpmute::sleep_engine::{StreamState, StreamStatus};
    use bpmute::storage::WearableDescriptor;
    use chrono::TimeZone;
    use common::daemon::TestWearableSource;

    let temp = TempDir::new().unwrap();
    let (paths, env) = make_test_paths(&temp);
    let loaded = LoadedConfig::load(&paths.config_file, &env, &CliOverrides::default()).unwrap();

    let t0_dt = chrono::Utc
        .with_ymd_and_hms(2026, 11, 23, 23, 0, 0)
        .unwrap();
    let t0 = t0_dt.timestamp_millis();
    let clock = std::sync::Arc::new(VirtualClock::starting_at(t0_dt));
    let (source, w_tx) = TestWearableSource::new();
    let daemon = DaemonHandle::spawn(
        DaemonOptions::for_testing(paths.clone(), loaded, std::sync::Arc::new(env), clock)
            .with_wearable_source(std::sync::Arc::new(source)),
    )
    .await
    .unwrap();

    let (mut app, mut event_rx, cmd_tx, shutdown_tx, bridge_task) =
        spawn_tui_bridge_session_with_cmds(&paths.socket_path);
    wait_for_app_state_with_cmds(&mut app, &mut event_rx, Some(&cmd_tx), |a| {
        a.daemon_connected
    })
    .await;

    // 0. Real-socket OpCompleted error feedback when monitor.settle is rejected in Idle.
    cmd_tx
        .send(TuiCommand::SettleControl(
            bpmute::ipc::protocol::SettleParams {
                action: bpmute::ipc::protocol::SettleAction::Skip,
                duration_sec: None,
            },
        ))
        .await
        .unwrap();
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.op_feedback
            .as_ref()
            .is_some_and(|fb| fb.is_error && fb.message.to_ascii_lowercase().contains("idle"))
    })
    .await;

    let desc = WearableDescriptor {
        mac: "AA:BB:CC:DD:EE:67".to_string(),
        address_type: "public".to_string(),
        alias: Some("TUI Settle Band".to_string()),
        advertised_name: Some("Polar H10".to_string()),
        supports_rr: true,
        supports_contact: true,
    };

    w_tx.send(WearableEvent::StreamState {
        wearable: desc.clone(),
        state: StreamState {
            ts_ms: t0,
            status: StreamStatus::Streaming,
        },
    })
    .await
    .unwrap();

    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Warmup
    })
    .await;

    // 1. Press 'w' -> starts 15m settling window over real IPC socket.
    let cmd_start = app
        .handle_event(TuiEvent::Key(key(KeyCode::Char('w'))))
        .unwrap();
    cmd_tx.send(cmd_start).await.unwrap();
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.settling_until_ms == Some(t0 + 15 * 60_000)
    })
    .await;

    // 2. Click [w] Extend -> extends to t0 + 30m.
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    let (ext_col, ext_row) = find_text_coords_in_row(&buf, 23, "[w] Extend").unwrap();
    let cmd_ext = app
        .handle_event(mouse_left_click(ext_col + 1, ext_row))
        .unwrap();
    cmd_tx.send(cmd_ext).await.unwrap();
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.settling_until_ms == Some(t0 + 30 * 60_000)
    })
    .await;

    // 3. Click [k] Skip -> clears settling_until_ms.
    terminal
        .draw(|f| app.render(f.area(), f.buffer_mut()))
        .unwrap();
    let buf2 = terminal.backend().buffer().clone();
    let (skip_col, skip_row) = find_text_coords_in_row(&buf2, 23, "[k] Skip").unwrap();
    let cmd_skip = app
        .handle_event(mouse_left_click(skip_col + 1, skip_row))
        .unwrap();
    cmd_tx.send(cmd_skip).await.unwrap();
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.settling_until_ms.is_none()
    })
    .await;

    // 4. Advance through Warmup into Candidate, then press 'w' -> cancels Candidate back to Monitoring.
    common::daemon::send_synthetic_wave_stream(
        &w_tx,
        &desc,
        common::daemon::SyntheticStreamParams::warmup(t0 + 1_000),
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(500)).await;
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Monitoring
    })
    .await;

    common::daemon::send_sleep_descent_stream(&w_tx, &desc, t0 + 501_000, 420, 72.0, 56.0).await;
    tokio::time::advance(std::time::Duration::from_secs(420)).await;
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Candidate
    })
    .await;

    let cmd_cand = app
        .handle_event(TuiEvent::Key(key(KeyCode::Char('w'))))
        .unwrap();
    cmd_tx.send(cmd_cand).await.unwrap();
    wait_for_app_state_with_budget(&mut app, &mut event_rx, Some(&cmd_tx), 5000, |a| {
        a.monitoring_state == MonitoringState::Monitoring && a.settling_until_ms.is_some()
    })
    .await;

    let _ = shutdown_tx.send(true);
    let _ = bridge_task.await;
    daemon.shutdown().await;
}
