use chrono::TimeZone;
use crossterm::event::{KeyCode, KeyEvent};

use super::app::{
    ActiveHoursField, CorePreference, Day1SeedField, ExportModalField, FeedbackModalField,
    ModalState, SoftRebaselineField, Tab, TuiApp, UnenrollButton,
};
use super::event::TuiCommand;
use super::trace::time_to_column;
use crate::calibration::FeedbackVerdict;
use crate::ipc::protocol::{SettleAction, SettleParams};

mod modal;
mod modal_actions;
mod mouse;

pub(super) fn step_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let max_idx = len.saturating_sub(1) as isize;
    (current as isize + delta).clamp(0, max_idx) as usize
}

impl TuiApp {
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<TuiCommand> {
        self.op_feedback = None;

        // 1. If text input is focused, suspend all global hotkeys and handle typing
        if self.is_input_focused() {
            return self.handle_text_input_key(key);
        }

        // 2. Handle active modals
        if self.modal != ModalState::None {
            return self.handle_modal_key(key);
        }

        // 2b. History Epoch chart inspect mode overrides horizontal tab-switching keys
        if self.is_history_chart_inspecting() {
            match key.code {
                KeyCode::Left | KeyCode::Char('h') => {
                    self.history_inspect.step(-1);
                    return None;
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    self.history_inspect.step(1);
                    return None;
                }
                KeyCode::Home => {
                    self.history_inspect.set_col(0);
                    return None;
                }
                KeyCode::End => {
                    let max_col = self.history_inspect.chart_width.saturating_sub(1);
                    self.history_inspect.set_col(max_col);
                    return None;
                }
                KeyCode::Esc | KeyCode::Enter => {
                    self.history_inspect.clear();
                    return None;
                }
                _ => {}
            }
        }

        // 3. Global hotkeys when no modal is open
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                None
            }
            KeyCode::Char('?') => {
                self.open_help_modal();
                None
            }
            KeyCode::Char('1') => self.switch_tab(Tab::Dashboard),
            KeyCode::Char('2') => self.switch_tab(Tab::History),
            KeyCode::Char('3') => self.switch_tab(Tab::Wearables),
            KeyCode::Char('4') => self.switch_tab(Tab::Settings),
            KeyCode::Tab | KeyCode::Char('l') | KeyCode::Right => {
                self.switch_tab(self.active_tab.next())
            }
            KeyCode::BackTab | KeyCode::Char('h') | KeyCode::Left => {
                self.switch_tab(self.active_tab.prev())
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if self.active_tab == Tab::Wearables
                    && self.selected_wearable_idx + 1 < self.enrolled_wearables.len()
                {
                    self.selected_wearable_idx += 1;
                } else if self.active_tab == Tab::History
                    && self.selected_session_idx + 1 < self.history_sessions.len()
                {
                    return self.select_history_session(self.selected_session_idx + 1);
                } else if self.active_tab == Tab::Settings
                    && self.selected_setting_idx + 1 < CorePreference::COUNT
                {
                    self.selected_setting_idx += 1;
                }
                None
            }
            KeyCode::Char('k') | KeyCode::Up if self.active_tab != Tab::Dashboard => {
                if self.active_tab == Tab::Wearables {
                    self.selected_wearable_idx = self.selected_wearable_idx.saturating_sub(1);
                } else if self.active_tab == Tab::History {
                    return self
                        .select_history_session(self.selected_session_idx.saturating_sub(1));
                } else if self.active_tab == Tab::Settings {
                    self.selected_setting_idx = self.selected_setting_idx.saturating_sub(1);
                }
                None
            }
            // Global Grace Period controls (disabled while daemon offline)
            KeyCode::Char('c') if self.daemon_connected && self.grace_state.is_some() => {
                Some(TuiCommand::CancelGrace)
            }
            KeyCode::Char('s') if self.daemon_connected && self.grace_state.is_some() => {
                Some(TuiCommand::SnoozeGrace(None))
            }
            // Tab-specific controls
            _ => self.handle_tab_key(key),
        }
    }

    pub(super) fn switch_tab(&mut self, target: Tab) -> Option<TuiCommand> {
        if self.active_tab == target {
            return None;
        }
        self.history_inspect.clear();
        self.active_tab = target;
        if target == Tab::History && self.daemon_connected {
            Some(TuiCommand::RefreshSessions)
        } else {
            None
        }
    }

    fn handle_tab_key(&mut self, key: KeyEvent) -> Option<TuiCommand> {
        if matches!(self.active_tab, Tab::Dashboard | Tab::History)
            && key.code == KeyCode::Char('E')
            && self.daemon_connected
            && self.session_close_deadline_ms.is_some()
        {
            return self.end_active_session();
        }

        match self.active_tab {
            Tab::Dashboard => match key.code {
                KeyCode::Char('d') => self.toggle_diagnostics(),
                KeyCode::Char('p') if self.daemon_connected => self.open_pause_popover(),
                KeyCode::Char('c') if self.can_recover_sleeping() => Some(TuiCommand::CancelGrace),
                KeyCode::Char('s') if self.can_recover_sleeping() => {
                    Some(TuiCommand::SnoozeGrace(None))
                }
                KeyCode::Char('w') if self.can_start_or_extend_settling() => {
                    Some(self.settle_start_or_extend_cmd())
                }
                KeyCode::Char('k') if self.can_skip_settling() => Some(Self::settle_skip_cmd()),
                KeyCode::Char('e')
                    if self.daemon_connected && self.enrolled_wearables.is_empty() =>
                {
                    self.enroll_from_dashboard()
                }
                KeyCode::Char('a')
                    if self.daemon_connected && self.has_persistent_shift_alert() =>
                {
                    Some(TuiCommand::AcceptShift)
                }
                KeyCode::Char('i')
                    if self.daemon_connected && self.has_persistent_shift_alert() =>
                {
                    Some(TuiCommand::DismissShift)
                }
                KeyCode::Char('x') if self.daemon_connected => self.dismiss_active_alert(),
                _ => None,
            },
            Tab::Wearables if self.daemon_connected => match key.code {
                KeyCode::Char('e') => Some(self.open_enrollment_modal()),
                KeyCode::Char('n') if self.can_act_on_selected_wearable() => {
                    self.open_rename_selected_wearable_modal()
                }
                KeyCode::Char('c') if self.can_act_on_selected_wearable() => {
                    self.reconnect_selected_wearable()
                }
                KeyCode::Char('u') if self.can_act_on_selected_wearable() => {
                    self.open_unenroll_selected_wearable_modal()
                }
                _ => None,
            },
            Tab::History => match key.code {
                KeyCode::Enter | KeyCode::Char('i') => {
                    self.enter_history_chart_inspect();
                    None
                }
                KeyCode::Char('f') if self.can_act_on_selected_session() => {
                    self.open_history_feedback_modal()
                }
                KeyCode::Char('x') if self.can_act_on_selected_session() => {
                    self.open_history_export_modal()
                }
                KeyCode::Char('D') if self.can_act_on_selected_session() => {
                    self.open_history_delete_modal()
                }
                _ => None,
            },
            Tab::Settings => match key.code {
                KeyCode::Char('E') => Some(TuiCommand::EditorHandoff),
                KeyCode::Char(' ') | KeyCode::Enter if self.daemon_connected => {
                    self.toggle_selected_setting()
                }
                KeyCode::Char('S') if self.daemon_connected => self.open_day1_seed_modal(),
                KeyCode::Char('B') if self.daemon_connected => self.open_soft_rebaseline_modal(),
                KeyCode::Char('P') if self.daemon_connected => self.open_purge_raw_modal(),
                KeyCode::Char('W') if self.daemon_connected => self.open_hard_wipe_modal(),
                KeyCode::Char('U') if self.daemon_connected => {
                    Some(TuiCommand::CalibrationUndoBoundary)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn settle_start_or_extend_cmd(&self) -> TuiCommand {
        let action = if self.is_settling_active() {
            SettleAction::Extend
        } else {
            SettleAction::Start
        };
        TuiCommand::SettleControl(SettleParams {
            action,
            duration_sec: None,
        })
    }

    pub(super) fn settle_skip_cmd() -> TuiCommand {
        TuiCommand::SettleControl(SettleParams {
            action: SettleAction::Skip,
            duration_sec: None,
        })
    }

    pub(super) fn select_history_session(&mut self, idx: usize) -> Option<TuiCommand> {
        let sid = self.history_sessions.get(idx)?.id.clone();
        if self.selected_session_idx != idx {
            self.history_inspect.clear();
        }
        self.selected_session_idx = idx;
        if self
            .selected_session_detail
            .as_ref()
            .is_some_and(|d| d.session.id != sid)
        {
            self.selected_session_detail = None;
        }
        if !self.daemon_connected {
            self.load_session_detail_offline(&sid);
            None
        } else {
            Some(TuiCommand::SessionGet { id: sid })
        }
    }

    pub(super) fn enter_history_chart_inspect(&mut self) {
        let chart_w = self.history_inspect.chart_width;
        if self.is_history_chart_inspecting() || chart_w == 0 {
            return;
        }
        let Some(entry) = self.history_sessions.get(self.selected_session_idx) else {
            return;
        };
        let has_epochs = self
            .selected_session_detail
            .as_ref()
            .is_some_and(|d| d.session.id == entry.id && !d.epochs.is_empty());
        if !has_epochs {
            return;
        }
        let t_start = entry.start_ts_ms;
        let t_end = entry.end_ts_ms;
        let ascii = self.theme.ascii;
        let in_window = |ts: i64| ts >= t_start && ts <= t_end;
        let init_col = if let Some(ts) = entry.sleeping_ts_ms.filter(|&t| in_window(t)) {
            time_to_column(ts, t_start, t_end, chart_w, ascii)
        } else if let Some(ts) = entry.onset_confirmed_ts_ms.filter(|&t| in_window(t)) {
            time_to_column(ts, t_start, t_end, chart_w, ascii)
        } else {
            (chart_w / 2).min(chart_w.saturating_sub(1))
        };
        self.history_inspect.set_col(init_col);
    }

    pub(super) fn toggle_diagnostics(&mut self) -> Option<TuiCommand> {
        self.is_diagnostics_open = !self.is_diagnostics_open;
        if self.is_diagnostics_open && self.daemon_connected {
            Some(TuiCommand::RefreshStatus)
        } else {
            None
        }
    }

    pub(super) fn open_pause_popover(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        self.modal = ModalState::PausePopover { selected_idx: 0 };
        None
    }

    pub(super) fn dismiss_active_alert(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        let alert = self.active_alert()?;
        if !alert.dismissible {
            return None;
        }
        let id = alert.id.clone();
        self.alerts.retain(|a| a.id != id);
        Some(TuiCommand::DismissAlert { id })
    }

    pub(super) fn enroll_from_dashboard(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected || !self.enrolled_wearables.is_empty() {
            return None;
        }
        self.active_tab = Tab::Wearables;
        Some(self.open_enrollment_modal())
    }

    pub(super) fn open_rename_selected_wearable_modal(&mut self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_wearable() {
            return None;
        }
        let w = &self.enrolled_wearables[self.selected_wearable_idx];
        let cur = w.wearable.alias.clone().unwrap_or_default();
        self.modal = ModalState::RenameModal {
            wearable_id: w.wearable.id.clone(),
            current_alias: cur.clone(),
            input: cur,
        };
        None
    }

    pub(super) fn reconnect_selected_wearable(&self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_wearable() {
            return None;
        }
        let id = self.enrolled_wearables[self.selected_wearable_idx]
            .wearable
            .id
            .clone();
        Some(TuiCommand::WearableConnect { id })
    }

    pub(super) fn open_unenroll_selected_wearable_modal(&mut self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_wearable() {
            return None;
        }
        let w = self.enrolled_wearables[self.selected_wearable_idx].clone();
        self.modal = ModalState::UnenrollModal {
            wearable: w,
            forget_bluez: false,
            delete_sessions: false,
            selected_button: UnenrollButton::Confirm,
        };
        None
    }

    pub(super) fn open_history_feedback_modal(&mut self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_session() {
            return None;
        }
        let s = self.history_sessions.get(self.selected_session_idx)?;
        let epochs_pruned = s.epochs_count == 0;
        let (v_idx, onset_str, hr_str) = if let Some(fb) = &s.feedback {
            let vi = match fb.verdict {
                None => 0,
                Some(FeedbackVerdict::FalsePositive) => 1,
                Some(FeedbackVerdict::MissedSleep) => 2,
                Some(FeedbackVerdict::AnomalousExclude) => 3,
            };
            let o = fb
                .manual_onset_ts_ms
                .and_then(|ts| {
                    chrono::Local
                        .timestamp_millis_opt(ts)
                        .earliest()
                        .map(|dt| dt.format("%H:%M").to_string())
                })
                .unwrap_or_default();
            let h = fb
                .manual_avg_sleep_hr
                .map(|v| format!("{v:.1}"))
                .unwrap_or_default();
            (vi, o, h)
        } else {
            (0, String::new(), String::new())
        };

        self.modal = ModalState::FeedbackModal {
            session_id: s.id.clone(),
            session_start_ts_ms: s.start_ts_ms,
            session_end_ts_ms: s.end_ts_ms,
            epochs_pruned,
            verdict_idx: v_idx,
            onset_hhmm_input: onset_str,
            avg_sleep_hr_input: hr_str,
            active_field: FeedbackModalField::Verdict,
            error_message: None,
        };
        None
    }

    pub(super) fn open_history_export_modal(&mut self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_session() {
            return None;
        }
        let s = self.history_sessions.get(self.selected_session_idx)?;
        let default_path = if let Some(ref paths) = self.offline_paths {
            paths
                .data_dir
                .join("exports")
                .join(format!("session-{}.csv", s.id))
                .to_string_lossy()
                .to_string()
        } else {
            format!("session-{}.csv", s.id)
        };
        self.modal = ModalState::ExportTraceModal {
            session_id: s.id.clone(),
            format_idx: 0,
            destination_path: default_path,
            anonymize: true,
            active_field: ExportModalField::Submit,
            error_message: None,
        };
        None
    }

    pub(super) fn open_history_delete_modal(&mut self) -> Option<TuiCommand> {
        if !self.can_act_on_selected_session() {
            return None;
        }
        let s = self.history_sessions.get(self.selected_session_idx)?;
        self.modal = ModalState::DeleteSessionModal {
            session_id: s.id.clone(),
            confirmed: true,
        };
        None
    }

    pub(super) fn open_day1_seed_modal(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        let seed_sleep_hr_input = self
            .day1_seed_sleep_hr
            .map(|v| format!("{v:.1}"))
            .unwrap_or_default();
        self.modal = ModalState::Day1SeedModal {
            seed_sleep_hr_input,
            active_field: Day1SeedField::SeedSleepHr,
            error_message: None,
        };
        None
    }

    pub(super) fn open_soft_rebaseline_modal(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        self.modal = ModalState::SoftRebaselineModal {
            seed_sleep_hr_input: String::new(),
            reset_floors: false,
            active_field: SoftRebaselineField::SeedSleepHr,
            error_message: None,
        };
        None
    }

    pub(super) fn open_purge_raw_modal(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        self.modal = ModalState::PurgeRawModal { confirmed: true };
        None
    }

    pub(super) fn open_hard_wipe_modal(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        self.modal = ModalState::HardWipeModal {
            typed_input: String::new(),
            error_message: None,
        };
        None
    }

    pub(super) fn toggle_selected_setting(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        let cfg = self.active_config.as_ref()?;
        let pref = CorePreference::from_index(self.selected_setting_idx)?;
        match pref {
            CorePreference::Sensitivity => {
                let next_sens = match cfg.detection.sensitivity {
                    crate::config::Sensitivity::Conservative => {
                        crate::config::Sensitivity::Balanced
                    }
                    crate::config::Sensitivity::Balanced => crate::config::Sensitivity::Responsive,
                    crate::config::Sensitivity::Responsive => {
                        crate::config::Sensitivity::Conservative
                    }
                };
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    detection: Some(crate::config::DetectionPatch {
                        sensitivity: Some(next_sens),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::PauseMedia => {
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    actions: Some(crate::config::ActionsPatch {
                        pause_media: Some(!cfg.actions.pause_media),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::LockScreen => {
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    actions: Some(crate::config::ActionsPatch {
                        lock_screen: Some(!cfg.actions.lock_screen),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::PowerAction => {
                let next_action = match cfg.actions.power_action {
                    crate::config::PowerAction::Suspend => crate::config::PowerAction::Poweroff,
                    crate::config::PowerAction::Poweroff => crate::config::PowerAction::None,
                    crate::config::PowerAction::None => crate::config::PowerAction::Suspend,
                };
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    actions: Some(crate::config::ActionsPatch {
                        power_action: Some(next_action),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::GracePeriod => {
                let cur = cfg.actions.grace_period_sec.unwrap_or(0);
                let next = match cur {
                    0..=15 => 30,
                    16..=30 => 60,
                    31..=60 => 90,
                    _ => 15,
                };
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    actions: Some(crate::config::ActionsPatch {
                        grace_period_sec: crate::config::PatchField::Set(next),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::DryRun => Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                actions: Some(crate::config::ActionsPatch {
                    dry_run: Some(!cfg.actions.dry_run),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            CorePreference::ActiveHours => self.open_active_hours_modal(),
            CorePreference::GraceUrgency => {
                let next_urgency = match cfg.notifications.grace_urgency {
                    crate::config::GraceUrgency::Auto => crate::config::GraceUrgency::Normal,
                    crate::config::GraceUrgency::Normal => crate::config::GraceUrgency::Critical,
                    crate::config::GraceUrgency::Critical => crate::config::GraceUrgency::Auto,
                };
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    notifications: Some(crate::config::NotificationsPatch {
                        grace_urgency: Some(next_urgency),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::GraceAudioFade => {
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    actions: Some(crate::config::ActionsPatch {
                        grace_fade_audio: Some(!cfg.actions.grace_fade_audio),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
            CorePreference::SettlingWindow => {
                let next = match cfg.detection.settling_window_min {
                    0..=9 => 10,
                    10..=14 => 15,
                    15..=19 => 20,
                    20..=29 => 30,
                    30..=44 => 45,
                    45..=59 => 60,
                    _ => 0,
                };
                Some(TuiCommand::ConfigUpdate(crate::config::ConfigPatch {
                    detection: Some(crate::config::DetectionPatch {
                        settling_window_min: Some(next),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            }
        }
    }

    pub(super) fn open_active_hours_modal(&mut self) -> Option<TuiCommand> {
        if !self.daemon_connected {
            return None;
        }
        let cfg = self.active_config.as_ref()?;
        self.modal = ModalState::ActiveHoursModal {
            enabled: cfg.schedule.active_hours_enabled,
            start_input: cfg.schedule.start.to_string(),
            end_input: cfg.schedule.end.to_string(),
            last_valid_start: cfg.schedule.start,
            last_valid_end: cfg.schedule.end,
            active_field: ActiveHoursField::Enabled,
            error_message: None,
        };
        None
    }
}
