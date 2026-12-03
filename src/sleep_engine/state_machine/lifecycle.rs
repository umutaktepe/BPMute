//! Session lifecycle, gap resolution, warmup calibration, and grace-period handling.

use crate::config::DetectionConfig;
use crate::sleep_engine::baseline::QuietWakeBaseline;
use crate::sleep_engine::hmm::STATE_SLEEP_NREM;
use crate::sleep_engine::ppg::{PpgPipeline, SIGMA_MIN_BPM};
use crate::sleep_engine::state_machine::{
    ActiveGap, CANCEL_COOLDOWN_MS, DEFAULT_EXPECTED_Z_SLEEP, MEDIUM_GAP_STABILIZATION_EPOCHS,
    SHORT_GAP_MAX_MS, SleepEngine, WARMUP_EPOCHS_CALIBRATED, WARMUP_EPOCHS_COLD_OR_LEARNING,
};
use crate::sleep_engine::types::{
    CalibrationMaturity, CalibrationPriors, DEFAULT_RUNTIME_SETTLING_SEC, DetectorState,
    EngineOutput, GapTier, GraceResult, MAX_SETTLING_CONTROL_SEC, MIN_SETTLING_CONTROL_SEC,
    ManualCloseError, PresetParams, SessionEndReason, SessionSummary, SettleControlError,
    SettlingControlAction, WearableFloor,
};

impl SleepEngine {
    /// Updates detection preset/advanced config live while preserving active session state.
    pub fn update_detection_config(&mut self, detection: DetectionConfig) {
        self.config.detection = detection;
        self.preset = PresetParams::resolve(&self.config.detection, &self.config.priors);
    }

    /// Updates personal calibration priors and per-Wearable variance floor live.
    pub fn update_calibration(&mut self, priors: CalibrationPriors, wearable_floor: WearableFloor) {
        self.config.priors = priors;
        self.config.wearable_floor = wearable_floor;
        self.preset = PresetParams::resolve(&self.config.detection, &self.config.priors);
    }

    /// Force-closes any active `Monitoring Session` (for daemon shutdown or Wearable switches).
    pub fn force_close_session(
        &mut self,
        ts_ms: i64,
        reason: SessionEndReason,
    ) -> Vec<EngineOutput> {
        let mut outputs = Vec::new();
        if self.state == DetectorState::Standby {
            self.exit_standby_to_idle(ts_ms, "standby ended", &mut outputs);
        } else if self.state != DetectorState::Idle {
            self.close_session(ts_ms, reason, &mut outputs);
        }
        outputs
    }

    /// Manually finalizes an active `Monitoring Session` while disconnected or in `Signal Lost`.
    ///
    /// Rejects manual closure if the engine is `Idle` or actively `Streaming`.
    /// On success, closes the session anchored to `end_ts_ms = gap_started_ms` with
    /// [`SessionEndReason::ManualClose`].
    pub fn manual_close_session(&mut self) -> Result<Vec<EngineOutput>, ManualCloseError> {
        if self.state == DetectorState::Idle || self.state == DetectorState::Standby {
            return Err(ManualCloseError::NoActiveSession);
        }
        let Some(gap) = self.active_gap else {
            return Err(ManualCloseError::StreamingActive);
        };
        let mut outputs = Vec::new();
        self.close_session(gap.started_ms, SessionEndReason::ManualClose, &mut outputs);
        Ok(outputs)
    }

    /// Applies a runtime `Settling Window` control action (`start`, `extend`, or `skip`) at `ts_ms`.
    pub fn apply_settling_control(
        &mut self,
        ts_ms: i64,
        action: SettlingControlAction,
    ) -> Result<Vec<EngineOutput>, SettleControlError> {
        let mut outputs = Vec::new();
        let active_until = self.expire_stale_settling_if_elapsed(ts_ms);

        match action {
            SettlingControlAction::Start { duration_sec } => {
                self.ensure_settle_start_or_extend_state("start")?;
                let default_sec = if self.config.detection.settling_window_min > 0 {
                    self.config.detection.settling_window_min.saturating_mul(60)
                } else {
                    DEFAULT_RUNTIME_SETTLING_SEC
                };
                let eff_sec = duration_sec
                    .unwrap_or(default_sec)
                    .clamp(MIN_SETTLING_CONTROL_SEC, MAX_SETTLING_CONTROL_SEC);
                let new_until = clamp_settling_until_ms(
                    ts_ms,
                    ts_ms.saturating_add(i64::from(eff_sec).saturating_mul(1000)),
                );
                self.cancel_candidate_for_settling(ts_ms, "settling window started", &mut outputs);
                self.settling_until_ms = Some(new_until);
            }
            SettlingControlAction::Extend { duration_sec } => {
                self.ensure_settle_start_or_extend_state("extend")?;
                let current_until = active_until
                    .ok_or(SettleControlError::NoActiveSettlingWindow { action: "extend" })?;
                let add_ms = i64::from(duration_sec.unwrap_or(DEFAULT_RUNTIME_SETTLING_SEC))
                    .saturating_mul(1000);
                let new_until =
                    clamp_settling_until_ms(ts_ms, current_until.saturating_add(add_ms));
                self.cancel_candidate_for_settling(ts_ms, "settling window extended", &mut outputs);
                self.settling_until_ms = Some(new_until);
            }
            SettlingControlAction::Skip => {
                if !matches!(
                    self.state,
                    DetectorState::Warmup | DetectorState::Monitoring
                ) {
                    return Err(SettleControlError::InvalidState {
                        action: "skip",
                        state: self.state,
                    });
                }
                if active_until.is_none() {
                    return Err(SettleControlError::NoActiveSettlingWindow { action: "skip" });
                }
                self.settling_until_ms = None;
                self.hmm.reset();
            }
        }

        Ok(outputs)
    }

    fn expire_stale_settling_if_elapsed(&mut self, ts_ms: i64) -> Option<i64> {
        let until = self.settling_until_ms?;
        if matches!(
            self.state,
            DetectorState::Warmup | DetectorState::Monitoring
        ) && ts_ms >= until
        {
            self.settling_until_ms = None;
            self.hmm.reset();
            None
        } else {
            Some(until)
        }
    }

    fn ensure_settle_start_or_extend_state(
        &self,
        action: &'static str,
    ) -> Result<(), SettleControlError> {
        if matches!(
            self.state,
            DetectorState::Warmup | DetectorState::Monitoring | DetectorState::Candidate
        ) {
            Ok(())
        } else {
            Err(SettleControlError::InvalidState {
                action,
                state: self.state,
            })
        }
    }

    fn cancel_candidate_for_settling(
        &mut self,
        ts_ms: i64,
        reason: &str,
        outputs: &mut Vec<EngineOutput>,
    ) {
        if self.state == DetectorState::Candidate {
            self.baseline.set_frozen(false);
            let p_sleep = self.hmm.probs()[STATE_SLEEP_NREM];
            self.return_to_monitoring(ts_ms, true, p_sleep, reason, outputs);
        }
    }

    pub(super) fn begin_or_tighten_gap(&mut self, ts_ms: i64, window_ms: i64) {
        if self.state == DetectorState::Idle || self.state == DetectorState::Standby {
            return;
        }
        let candidate_deadline = ts_ms.saturating_add(window_ms).saturating_add(1);
        match &mut self.active_gap {
            Some(gap) => {
                gap.deadline_ms = gap.deadline_ms.min(candidate_deadline);
            }
            None => {
                self.active_gap = Some(ActiveGap {
                    started_ms: ts_ms,
                    deadline_ms: candidate_deadline,
                });
            }
        }
    }

    pub(super) fn resolve_active_gap(
        &mut self,
        ts_ms: i64,
        reopen_on_close: bool,
        outputs: &mut Vec<EngineOutput>,
    ) {
        let Some(gap) = self.active_gap.take() else {
            return;
        };
        let duration_ms = (ts_ms - gap.started_ms).max(0);
        let session_idx = self.session_index.unwrap_or(1);

        if ts_ms >= gap.deadline_ms {
            outputs.push(EngineOutput::GapResolved {
                session_index: session_idx,
                ts_ms,
                tier: GapTier::LongSessionClose,
                duration_ms,
            });
            self.close_session(gap.started_ms, SessionEndReason::GapExceeded, outputs);
            if reopen_on_close {
                self.open_session(ts_ms, "stream resumed after gap exceeded", outputs);
            }
        } else if duration_ms <= SHORT_GAP_MAX_MS {
            self.ppg.on_short_gap_resume(ts_ms);
            self.last_any_packet_ts_ms = Some(ts_ms);
            self.last_valid_packet_ts_ms = Some(ts_ms);
            outputs.push(EngineOutput::GapResolved {
                session_index: session_idx,
                ts_ms,
                tier: GapTier::ShortPause,
                duration_ms,
            });
        } else {
            self.ppg.clear_rolling_windows(ts_ms);
            self.last_any_packet_ts_ms = Some(ts_ms);
            self.last_valid_packet_ts_ms = Some(ts_ms);
            if self.state == DetectorState::Candidate {
                self.baseline.set_frozen(false);
                let p_sleep = self.hmm.probs()[STATE_SLEEP_NREM];
                self.return_to_monitoring(
                    ts_ms,
                    true,
                    p_sleep,
                    "2-15 min gap candidate reset",
                    outputs,
                );
            }
            self.stabilization_remaining_epochs = MEDIUM_GAP_STABILIZATION_EPOCHS;
            outputs.push(EngineOutput::GapResolved {
                session_index: session_idx,
                ts_ms,
                tier: GapTier::MediumStabilize,
                duration_ms,
            });
        }
    }

    pub(super) fn handle_grace_outcome(
        &mut self,
        ts_ms: i64,
        outcome: GraceResult,
        outputs: &mut Vec<EngineOutput>,
    ) {
        let p_sleep = self.hmm.probs()[STATE_SLEEP_NREM];
        match outcome {
            GraceResult::Expired => {
                if self.state == DetectorState::Confirmed {
                    self.sleeping_ts_ms = Some(ts_ms);
                    self.sleeping_hr_anchor = self.last_hr_bpm_60s;
                    self.post_sleep_wake_sec = 0;
                    self.last_sleeping_desktop_activity_ms = None;
                    self.transition_to(
                        ts_ms,
                        DetectorState::Sleeping,
                        p_sleep,
                        "grace period expired",
                        outputs,
                    );
                }
            }
            GraceResult::Cancelled => {
                if self.state == DetectorState::Confirmed {
                    self.grace_cancel_count = self.grace_cancel_count.saturating_add(1);
                    let cooldown_until_ms = ts_ms.saturating_add(CANCEL_COOLDOWN_MS);
                    self.baseline.on_cancel_cooldown_start(cooldown_until_ms);
                    self.hmm.reset();
                    self.record_false_positive_cooldown(ts_ms, cooldown_until_ms, outputs);
                    self.return_to_monitoring(
                        ts_ms,
                        true,
                        p_sleep,
                        "grace period cancelled",
                        outputs,
                    );
                }
            }
            GraceResult::Snoozed { duration_sec } => {
                if matches!(
                    self.state,
                    DetectorState::Confirmed | DetectorState::Sleeping
                ) {
                    let reason = if self.state == DetectorState::Sleeping {
                        "sleeping snoozed"
                    } else {
                        "grace period snoozed"
                    };
                    self.snooze_count = self.snooze_count.saturating_add(1);
                    let until = ts_ms.saturating_add(i64::from(duration_sec).saturating_mul(1000));
                    self.suppress_candidate_until_ms = Some(until);
                    self.baseline.on_desktop_wake_hint();
                    self.clear_sleeping_accumulators();
                    self.return_to_monitoring(ts_ms, true, p_sleep, reason, outputs);
                }
            }
            GraceResult::AbortedNoPenalty => {
                if self.state == DetectorState::Confirmed {
                    self.baseline.on_desktop_wake_hint();
                    self.return_to_monitoring(
                        ts_ms,
                        true,
                        p_sleep,
                        "grace period aborted without penalty",
                        outputs,
                    );
                }
            }
            GraceResult::PostTriggerRapidWake => {
                if matches!(
                    self.state,
                    DetectorState::Confirmed | DetectorState::Sleeping
                ) {
                    self.rapid_wake_fp_count = self.rapid_wake_fp_count.saturating_add(1);
                    let cooldown_until_ms = ts_ms.saturating_add(CANCEL_COOLDOWN_MS);
                    self.baseline.on_rapid_wake_cooldown_start();
                    self.record_false_positive_cooldown(ts_ms, cooldown_until_ms, outputs);
                    self.clear_sleeping_accumulators();
                    self.return_to_monitoring(
                        ts_ms,
                        true,
                        p_sleep,
                        "post-trigger rapid wake false positive",
                        outputs,
                    );
                }
            }
        }
    }

    pub(super) fn return_to_monitoring(
        &mut self,
        ts_ms: i64,
        clear_onset_marks: bool,
        p_sleep: f64,
        reason: &str,
        outputs: &mut Vec<EngineOutput>,
    ) {
        self.reset_candidate_counters();
        self.confirmed_arousal_streak = 0;
        if clear_onset_marks {
            self.candidate_ts_ms = None;
            self.confirmed_ts_ms = None;
            self.onset_hr_bpm = None;
            self.pre_candidate_mu_hr = None;
            self.pre_candidate_sigma_hr = None;
            self.pre_candidate_ln_rmssd = None;
        }
        self.transition_to(ts_ms, DetectorState::Monitoring, p_sleep, reason, outputs);
    }

    pub(super) fn record_false_positive_cooldown(
        &mut self,
        ts_ms: i64,
        cooldown_until_ms: i64,
        outputs: &mut Vec<EngineOutput>,
    ) {
        self.suppress_candidate_until_ms = Some(cooldown_until_ms);
        let counted = !std::mem::replace(&mut self.fp_recorded_this_session, true);
        if counted {
            self.fp_count = self.fp_count.saturating_add(1);
        }
        outputs.push(EngineOutput::FalsePositiveRecorded {
            session_index: self.session_index.unwrap_or(1),
            ts_ms,
            counted,
        });
    }

    pub(super) fn has_wake_rebound(&self, hr_bpm: f64, z_hr: f64, p_sleep: f64) -> bool {
        self.sleeping_hr_anchor.is_some_and(|a| hr_bpm >= a + 4.0) || z_hr >= -0.8 || p_sleep < 0.30
    }

    pub(super) fn reset_candidate_counters(&mut self) {
        self.candidate_epochs = 0;
        self.candidate_dwell_sec = 0;
        self.candidate_hrv_valid_epochs = 0;
        self.candidate_arousal_streak = 0;
        self.candidate_low_p_sleep_streak = 0;
    }

    pub(super) fn required_warmup_epochs(&self) -> u32 {
        match self.config.priors.maturity {
            CalibrationMaturity::Calibrated => WARMUP_EPOCHS_CALIBRATED,
            _ => WARMUP_EPOCHS_COLD_OR_LEARNING,
        }
    }

    pub(super) fn evaluate_warmup_anomaly(&mut self) {
        let p = &self.config.priors;
        if let (Some(ref_hr), Some(mad), Some(mu)) = (
            p.wake_median.or(p.mu_wake),
            p.wake_mad_s,
            self.baseline.mu_hr(),
        ) && (mu - ref_hr).abs() > 2.5 * mad.max(SIGMA_MIN_BPM)
        {
            self.anomalous = true;
        }
    }

    pub(super) fn expected_z_sleep(&self, baseline_mu_hr: f64, baseline_sigma_hr: f64) -> f64 {
        let p = &self.config.priors;
        if self.anomalous || (p.maturity == CalibrationMaturity::ColdStart && p.mu_sleep.is_none())
        {
            return DEFAULT_EXPECTED_Z_SLEEP;
        }
        let denom = baseline_sigma_hr.max(SIGMA_MIN_BPM);
        let from_delta = p.delta_hr_onset.map(|d| (-d.abs()) / denom);
        let from_sleep_mu = p.mu_sleep.map(|ms| (ms - baseline_mu_hr) / denom);
        let personal = match (from_delta, from_sleep_mu) {
            (Some(a), Some(b)) => 0.5 * (a + b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return DEFAULT_EXPECTED_Z_SLEEP,
        };
        let weight = match p.maturity {
            CalibrationMaturity::ColdStart => 0.25,
            CalibrationMaturity::Learning => 0.5,
            CalibrationMaturity::Calibrated => 0.8,
        };
        ((1.0 - weight) * DEFAULT_EXPECTED_Z_SLEEP + weight * personal).clamp(-3.5, -1.6)
    }

    pub(super) fn snapshot_warmup_baseline(&mut self) {
        self.warmup_mu_hr = self.baseline.mu_hr();
        self.warmup_sigma_hr = Some(self.baseline.sigma_hr());
        self.warmup_ln_rmssd = self.baseline.mu_ln_rmssd();
    }

    pub(super) fn clear_sleeping_accumulators(&mut self) {
        self.post_sleep_wake_sec = 0;
        self.sleeping_ts_ms = None;
        self.sleeping_hr_anchor = None;
        self.last_sleeping_desktop_activity_ms = None;
        self.post_trigger_sleep_sec = 0;
        self.sleep_samples.clear();
    }

    pub(super) fn reset_session_accumulators(&mut self, ts_ms: i64) {
        self.session_start_ts_ms = Some(ts_ms);
        self.candidate_ts_ms = None;
        self.confirmed_ts_ms = None;
        self.warmup_mu_hr = None;
        self.warmup_sigma_hr = None;
        self.warmup_ln_rmssd = None;
        self.pre_candidate_mu_hr = None;
        self.pre_candidate_sigma_hr = None;
        self.pre_candidate_ln_rmssd = None;
        self.onset_hr_bpm = None;
        self.epochs_count = 0;
        self.warmup_completed = false;
        self.warmup_clean_epochs = 0;
        self.stabilization_remaining_epochs = 0;
        self.anomalous = false;
        self.fp_recorded_this_session = false;
        self.fp_count = 0;
        self.grace_cancel_count = 0;
        self.rapid_wake_fp_count = 0;
        self.snooze_count = 0;
        self.had_rr = false;
        self.sqi_sum = 0.0;
        self.sqi_count = 0;
        self.suppress_candidate_until_ms = None;
        self.settling_until_ms = None;
        self.active_gap = None;
        self.last_any_packet_ts_ms = None;
        self.last_valid_packet_ts_ms = None;
        self.reset_candidate_counters();
        self.confirmed_arousal_streak = 0;
        self.clear_sleeping_accumulators();
        self.last_hr_bpm_60s = None;
        self.last_z_hr = None;
        self.last_local_mad = None;
        self.last_ln_rmssd = None;

        self.ppg = PpgPipeline::new();
        self.ppg.set_epoch_anchor(ts_ms);
        self.baseline = QuietWakeBaseline::new();
        self.hmm.reset();
    }

    pub(super) fn transition_to(
        &mut self,
        ts_ms: i64,
        to: DetectorState,
        p_sleep: f64,
        reason: &str,
        outputs: &mut Vec<EngineOutput>,
    ) {
        let from = self.state;
        if from != to {
            self.state = to;
            outputs.push(EngineOutput::StateChanged {
                session_index: self.session_index.unwrap_or(0),
                ts_ms,
                from,
                to,
                p_sleep,
                reason: reason.to_string(),
            });
        }
    }

    pub(super) fn open_session(
        &mut self,
        ts_ms: i64,
        reason: &str,
        outputs: &mut Vec<EngineOutput>,
    ) {
        let next_idx = self.session_index.unwrap_or(0) + 1;
        self.session_index = Some(next_idx);
        self.reset_session_accumulators(ts_ms);
        if self.config.detection.settling_window_min > 0 {
            let duration_ms =
                i64::from(self.config.detection.settling_window_min).saturating_mul(60_000);
            self.settling_until_ms = Some(ts_ms.saturating_add(duration_ms));
        }

        let prev = self.state;
        self.state = DetectorState::Warmup;
        outputs.push(EngineOutput::SessionStarted {
            session_index: next_idx,
            ts_ms,
        });
        outputs.push(EngineOutput::StateChanged {
            session_index: next_idx,
            ts_ms,
            from: prev,
            to: DetectorState::Warmup,
            p_sleep: self.hmm.probs()[STATE_SLEEP_NREM],
            reason: reason.to_string(),
        });
    }

    fn build_summary(
        &self,
        session_index: u64,
        end_ts_ms: i64,
        end_reason: SessionEndReason,
        medians: (Option<f64>, Option<f64>, Option<f64>),
    ) -> SessionSummary {
        let (sleep_mu_hr, sleep_ln_rmssd, observed_hr_var_ratio) = medians;
        let typical_sqi = (self.sqi_count > 0).then(|| self.sqi_sum / self.sqi_count as f64);
        SessionSummary {
            session_index,
            start_ts_ms: self.session_start_ts_ms.unwrap_or(end_ts_ms),
            end_ts_ms,
            end_reason,
            candidate_ts_ms: self.candidate_ts_ms,
            confirmed_ts_ms: self.confirmed_ts_ms,
            sleeping_ts_ms: self.sleeping_ts_ms,
            anomalous: self.anomalous,
            fp_count: self.fp_count,
            warmup_mu_hr: self.warmup_mu_hr.or_else(|| self.baseline.mu_hr()),
            warmup_sigma_hr: self
                .warmup_sigma_hr
                .or_else(|| (self.epochs_count > 0).then(|| self.baseline.sigma_hr())),
            warmup_ln_rmssd: self.warmup_ln_rmssd.or_else(|| self.baseline.mu_ln_rmssd()),
            pre_candidate_mu_hr: self.pre_candidate_mu_hr,
            pre_candidate_sigma_hr: self.pre_candidate_sigma_hr,
            pre_candidate_ln_rmssd: self.pre_candidate_ln_rmssd,
            onset_hr_bpm: self.onset_hr_bpm,
            sleep_mu_hr,
            sleep_ln_rmssd,
            observed_hr_var_ratio,
            typical_sqi,
            post_trigger_sleep_sec: self.post_trigger_sleep_sec,
            had_rr: self.had_rr,
            grace_cancel_count: self.grace_cancel_count,
            rapid_wake_fp_count: self.rapid_wake_fp_count,
            snooze_count: self.snooze_count,
            warmup_completed: self.warmup_completed,
            epochs_count: self.epochs_count,
        }
    }

    /// Snapshots summary metrics for the currently active `Monitoring Session` without mutating state.
    pub(crate) fn snapshot_active_summary(
        &self,
        end_ts_ms: i64,
        end_reason: SessionEndReason,
    ) -> Option<SessionSummary> {
        let session_index = self.session_index?;
        Some(self.build_summary(
            session_index,
            end_ts_ms,
            end_reason,
            self.sleep_samples.peek_medians(),
        ))
    }

    fn close_session_to_state(
        &mut self,
        target_state: DetectorState,
        end_ts_ms: i64,
        end_reason: SessionEndReason,
        outputs: &mut Vec<EngineOutput>,
    ) {
        let reason_str = match (target_state, end_reason) {
            (DetectorState::Standby, SessionEndReason::ActiveHoursExpired) => {
                "active hours expired"
            }
            (DetectorState::Standby, SessionEndReason::SustainedWakefulness) => {
                "sustained post-sleep wakefulness"
            }
            (DetectorState::Standby, SessionEndReason::DesktopWakeRebound) => {
                "desktop wake rebound"
            }
            (DetectorState::Standby, _) => "monitoring session closed to standby",
            (DetectorState::Idle, _) => "monitoring session closed",
            _ => "session closed",
        };
        let Some(session_index) = self.session_index else {
            let prev = self.state;
            self.state = target_state;
            self.active_gap = None;
            self.settling_until_ms = None;
            if prev != target_state {
                outputs.push(EngineOutput::StateChanged {
                    session_index: 0,
                    ts_ms: end_ts_ms,
                    from: prev,
                    to: target_state,
                    p_sleep: self.hmm.probs()[STATE_SLEEP_NREM],
                    reason: match target_state {
                        DetectorState::Standby => "standby".to_string(),
                        _ => "standby ended".to_string(),
                    },
                });
            }
            return;
        };
        let medians = self.sleep_samples.finalize_medians();
        let summary = self.build_summary(session_index, end_ts_ms, end_reason, medians);
        let prev = self.state;
        self.state = target_state;
        self.active_gap = None;
        self.settling_until_ms = None;
        if prev != target_state {
            outputs.push(EngineOutput::StateChanged {
                session_index,
                ts_ms: end_ts_ms,
                from: prev,
                to: target_state,
                p_sleep: self.hmm.probs()[STATE_SLEEP_NREM],
                reason: reason_str.to_string(),
            });
        }
        outputs.push(EngineOutput::SessionEnded(summary));
    }

    pub(super) fn close_session(
        &mut self,
        end_ts_ms: i64,
        end_reason: SessionEndReason,
        outputs: &mut Vec<EngineOutput>,
    ) {
        self.close_session_to_state(DetectorState::Idle, end_ts_ms, end_reason, outputs);
    }

    pub(super) fn close_session_to_standby(
        &mut self,
        end_ts_ms: i64,
        end_reason: SessionEndReason,
        outputs: &mut Vec<EngineOutput>,
    ) {
        self.close_session_to_state(DetectorState::Standby, end_ts_ms, end_reason, outputs);
    }

    /// Returns the current state-machine phase.
    pub fn state(&self) -> DetectorState {
        self.state
    }

    /// Returns the active 1-based `Monitoring Session` index, if a session is open.
    pub fn current_session_index(&self) -> Option<u64> {
        self.session_index
    }

    /// Returns whether the active `Monitoring Session` is flagged as an `Anomalous Session`.
    pub fn is_session_anomalous(&self) -> bool {
        self.anomalous
    }

    /// Returns the millisecond timestamp until which `Candidate` entry is suppressed
    /// by an active `Settling Window`, if any.
    pub fn settling_until_ms(&self) -> Option<i64> {
        if self.state == DetectorState::Idle || self.state == DetectorState::Standby {
            None
        } else {
            self.settling_until_ms
        }
    }

    /// Returns the active gap start timestamp in milliseconds, if the engine is currently in a gap.
    pub fn gap_started_ms(&self) -> Option<i64> {
        if self.state == DetectorState::Idle || self.state == DetectorState::Standby {
            return None;
        }
        self.active_gap.map(|gap| gap.started_ms)
    }

    /// Returns the millisecond timestamp when the active gap will exceed its disconnect-reason-aware closure window.
    pub fn gap_deadline_ms(&self) -> Option<i64> {
        if self.state == DetectorState::Idle || self.state == DetectorState::Standby {
            return None;
        }
        self.active_gap.map(|gap| gap.deadline_ms)
    }

    /// Checks whether an active gap has exceeded its active closure deadline, closing the session if so.
    pub fn check_gap_timeout(&mut self, now_ms: i64) -> Vec<EngineOutput> {
        let mut outputs = Vec::new();
        if self.state != DetectorState::Idle
            && self.state != DetectorState::Standby
            && let Some(deadline_ms) = self.gap_deadline_ms()
            && now_ms >= deadline_ms
        {
            self.resolve_active_gap(now_ms, false, &mut outputs);
        }
        outputs
    }
}

fn clamp_settling_until_ms(ts_ms: i64, candidate_ms: i64) -> i64 {
    let min_until = ts_ms.saturating_add(i64::from(MIN_SETTLING_CONTROL_SEC) * 1000);
    let max_until = ts_ms.saturating_add(i64::from(MAX_SETTLING_CONTROL_SEC) * 1000);
    candidate_ms.clamp(min_until, max_until)
}
