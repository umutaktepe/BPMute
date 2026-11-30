use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::actions::grace::{GraceControlCmd, GraceRunOutcome, GraceRunParams};
use crate::actions::pipeline::{PipelineContext, PipelineResult};
use crate::actions::traits::PowerActionResult;
use crate::config::PowerAction;
use crate::daemon::EngineControlEvent;
use crate::idle::{compute_effective_grace_period, is_power_action_refused};
use crate::ipc::protocol::{ErrorPayload, error_codes};
use crate::sleep_engine::{DetectorState, GraceOutcome, GraceResult};

use super::{DaemonCore, ipc_err};

pub(crate) const RAPID_WAKE_WINDOW_MS: i64 = 900_000; // 15 min (ADR-0016)

pub(super) struct RapidWakeWatchState {
    session_id: String,
    wearable_id: String,
    until_ms: i64,
    cancel_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl RapidWakeWatchState {
    fn cancel(self) {
        let _ = self.cancel_tx.send(true);
        if let Some(task) = self.task {
            task.abort();
        }
    }
}

impl DaemonCore {
    /// Arms the 15-minute `Rapid Wake Window` for `power_action = none` and returns a cancellation receiver.
    pub(crate) fn arm_rapid_wake_window(
        &self,
        session_id: &str,
        wearable_id: &str,
        until_ms: i64,
    ) -> watch::Receiver<bool> {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if let Some(prev) = guard.take() {
            prev.cancel();
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        *guard = Some(RapidWakeWatchState {
            session_id: session_id.to_string(),
            wearable_id: wearable_id.to_string(),
            until_ms,
            cancel_tx,
            task: None,
        });
        cancel_rx
    }

    pub(crate) fn is_rapid_wake_active_for(&self, session_id: &str) -> bool {
        let guard = self.rapid_wake_watch.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|rw| rw.session_id == session_id && !*rw.cancel_tx.borrow())
    }

    pub(crate) fn attach_rapid_wake_task(&self, session_id: &str, task: JoinHandle<()>) {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if let Some(ref mut rw) = *guard
            && rw.session_id == session_id
            && !*rw.cancel_tx.borrow()
        {
            rw.task = Some(task);
        } else {
            task.abort();
        }
    }

    /// Returns whether a `Rapid Wake Window` watch is currently armed and unexpired.
    pub fn is_rapid_wake_watch_active(&self) -> bool {
        let now_ms = self.clock.now_utc().timestamp_millis();
        let guard = self.rapid_wake_watch.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|rw| now_ms < rw.until_ms && !*rw.cancel_tx.borrow())
    }

    pub(crate) fn is_in_rapid_wake_window(&self, now_ms: i64) -> bool {
        let guard = self.rapid_wake_watch.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|rw| now_ms < rw.until_ms && !*rw.cancel_tx.borrow())
    }

    pub(crate) fn cancel_rapid_wake_if_expired(&self, now_ms: i64) {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if guard.as_ref().is_some_and(|rw| now_ms >= rw.until_ms)
            && let Some(rw) = guard.take()
        {
            rw.cancel();
        }
    }

    pub(crate) fn try_consume_rapid_wake_fp_from_desktop(
        &self,
        now_ms: i64,
    ) -> Option<(String, String)> {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        let rw = guard.take()?;
        let within_window = now_ms < rw.until_ms;
        let ids = (rw.session_id.clone(), rw.wearable_id.clone());
        rw.cancel();
        within_window.then_some(ids)
    }

    pub(crate) fn try_consume_rapid_wake_fp_from_mpris(
        &self,
        session_id: &str,
        now_ms: i64,
    ) -> Option<(String, String)> {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if !guard
            .as_ref()
            .is_some_and(|rw| rw.session_id == session_id && !*rw.cancel_tx.borrow())
        {
            return None;
        }
        let rw = guard.take()?;
        let _ = rw.cancel_tx.send(true);
        // Do not abort rw.task here because this is called from within the MPRIS watch task itself.
        (now_ms < rw.until_ms).then_some((rw.session_id, rw.wearable_id))
    }

    pub(crate) fn clear_rapid_wake_task_if_same(&self, session_id: &str) {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if guard.as_ref().is_some_and(|rw| rw.session_id == session_id) {
            guard.take();
        }
    }

    /// Cancels any active `Rapid Wake Window` watch task cleanly.
    pub(crate) fn cancel_rapid_wake_watch(&self) {
        let mut guard = self.rapid_wake_watch.lock().unwrap();
        if let Some(rw) = guard.take() {
            rw.cancel();
        }
    }

    /// Returns whether the daemon is currently running an active Grace Period.
    pub fn is_in_grace_period(&self) -> bool {
        self.active_grace_tx.lock().unwrap().is_some()
    }

    /// Returns whether sleep triggers are currently armed.
    pub fn is_armed(&self) -> bool {
        let guard = self.inner.lock().expect("daemon state mutex poisoned");
        super::is_armed_locked(&guard, self.clock.as_ref())
    }

    /// Returns whether runtime or configuration dry-run mode is active.
    pub fn is_dry_run(&self) -> bool {
        let guard = self.inner.lock().expect("daemon state mutex poisoned");
        guard.dry_run || guard.loaded_config.config.actions.dry_run
    }

    pub fn set_active_grace(&self, tx: mpsc::Sender<GraceControlCmd>, params: GraceRunParams) {
        let mut guard_tx = self.active_grace_tx.lock().unwrap();
        let mut guard_p = self.active_grace_params.lock().unwrap();
        *guard_tx = Some(tx);
        *guard_p = Some(params);
    }

    pub fn clear_active_grace(&self) {
        let mut guard_tx = self.active_grace_tx.lock().unwrap();
        let mut guard_p = self.active_grace_params.lock().unwrap();
        *guard_tx = None;
        *guard_p = None;
    }

    pub fn clear_active_grace_for(&self, tx: &mpsc::Sender<GraceControlCmd>) {
        let mut guard_tx = self.active_grace_tx.lock().unwrap();
        if guard_tx.as_ref().is_some_and(|cur| cur.same_channel(tx)) {
            let mut guard_p = self.active_grace_params.lock().unwrap();
            *guard_tx = None;
            *guard_p = None;
        }
    }

    pub(crate) fn clear_post_trigger_sleep_state(&self) {
        *self.sleep_triggered_at.lock().unwrap() = None;
        *self.trigger_power_action.lock().unwrap() = PowerAction::None;
    }

    async fn recover_from_sleeping(
        &self,
        outcome: GraceResult,
        err_msg: &'static str,
    ) -> Result<(), ErrorPayload> {
        let is_sleeping = {
            let guard = self.inner.lock().expect("daemon state mutex poisoned");
            guard.detector_state == DetectorState::Sleeping
        };
        if !is_sleeping {
            return Err(ipc_err(error_codes::PRECONDITION_FAILED, err_msg));
        }

        let ts_ms = self.clock.now_utc().timestamp_millis();
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .engine_ctrl_tx
            .send(EngineControlEvent::RecoverFromSleeping {
                outcome: GraceOutcome { ts_ms, outcome },
                reply: tx,
            })
            .await
            .is_err()
        {
            return Err(ipc_err(
                error_codes::INTERNAL_ERROR,
                "daemon engine loop is not running",
            ));
        }
        rx.await.map_err(|_| {
            ipc_err(
                error_codes::INTERNAL_ERROR,
                "engine loop dropped sleeping recovery reply",
            )
        })?
    }

    pub async fn cancel_grace(&self) -> Result<(), ErrorPayload> {
        let tx = self.active_grace_tx.lock().unwrap().clone();
        if let Some(sender) = tx
            && sender.send(GraceControlCmd::Cancel).await.is_ok()
        {
            return Ok(());
        }
        self.recover_from_sleeping(
            GraceResult::PostTriggerRapidWake,
            "no active grace period or sleeping state to cancel",
        )
        .await
    }

    pub async fn snooze_grace(&self, duration_sec: Option<u32>) -> Result<u32, ErrorPayload> {
        let default_sec = {
            let guard = self.inner.lock().unwrap();
            guard.loaded_config.config.actions.snooze_duration_min * 60
        };
        let eff = duration_sec.unwrap_or(default_sec);
        let tx = self.active_grace_tx.lock().unwrap().clone();
        if let Some(sender) = tx
            && sender
                .send(GraceControlCmd::Snooze {
                    duration_sec: Some(eff),
                })
                .await
                .is_ok()
        {
            return Ok(eff);
        }
        self.recover_from_sleeping(
            GraceResult::Snoozed { duration_sec: eff },
            "no active grace period or sleeping state to snooze",
        )
        .await?;
        Ok(eff)
    }

    pub async fn signal_arousal_abort(&self) {
        let tx = self.active_grace_tx.lock().unwrap().clone();
        if let Some(sender) = tx {
            let _ = sender.send(GraceControlCmd::ArousalAbort).await;
        }
    }

    pub async fn signal_signal_lost(&self) {
        let tx = self.active_grace_tx.lock().unwrap().clone();
        if let Some(sender) = tx {
            let _ = sender.send(GraceControlCmd::SignalLost).await;
        }
    }

    pub async fn signal_prepare_for_sleep(&self, start: bool) {
        if start {
            let tx = self.active_grace_tx.lock().unwrap().clone();
            if let Some(sender) = tx {
                let _ = sender.send(GraceControlCmd::PrepareForSleep).await;
            }
        } else {
            let triggered_at = *self.sleep_triggered_at.lock().unwrap();
            if let Some(ts) = triggered_at {
                let now_ms = self.clock.now_utc().timestamp_millis();
                let elapsed_ms = now_ms.saturating_sub(ts);
                if elapsed_ms < 300_000 {
                    *self.rapid_resume_within_5m.lock().unwrap() = true;
                    self.deliver_grace_outcome(GraceOutcome {
                        ts_ms: now_ms,
                        outcome: GraceResult::PostTriggerRapidWake,
                    })
                    .await;
                } else {
                    *self.rapid_resume_within_5m.lock().unwrap() = false;
                }
                *self.sleep_triggered_at.lock().unwrap() = None;
            }
        }
    }

    pub fn take_trigger_power_action(&self) -> PowerAction {
        let mut guard = self.trigger_power_action.lock().unwrap();
        let act = *guard;
        *guard = PowerAction::None;
        act
    }

    pub fn take_rapid_resume(&self) -> bool {
        let mut guard = self.rapid_resume_within_5m.lock().unwrap();
        let r = *guard;
        *guard = false;
        r
    }

    pub async fn start_test_trigger(
        self: &Arc<Self>,
        grace_sec: Option<u32>,
    ) -> Result<u32, ErrorPayload> {
        if self.is_in_grace_period() {
            return Err(ipc_err(
                error_codes::CONFLICT,
                "grace period is already active",
            ));
        }
        let (params, eff_sec) = {
            let guard = self.inner.lock().unwrap();
            let mut cfg = guard.loaded_config.config.actions.clone();
            let raw_sec = grace_sec.unwrap_or_else(|| cfg.effective_grace_period_sec());
            let eff_sec = raw_sec;
            cfg.grace_period_sec = Some(eff_sec);
            let params = GraceRunParams {
                session_id: "test-trigger-session".to_string(),
                wearable_id: "test-trigger-wearable".to_string(),
                config: cfg,
                grace_urgency: guard.loaded_config.config.notifications.grace_urgency,
                dry_run: true,
            };
            (params, eff_sec)
        };

        let (tx, rx) = mpsc::channel(8);
        let tx_owner = tx.clone();
        self.set_active_grace(tx, params.clone());

        let core = Arc::clone(self);
        tokio::spawn(async move {
            let report = core.coordinator.run(params, rx).await;
            core.clear_active_grace_for(&tx_owner);
            if let GraceRunOutcome::Completed(gr) = report.outcome
                && gr.outcome == GraceResult::Expired
            {
                let ctx = PipelineContext {
                    session_id: "test-trigger-session".to_string(),
                    wearable_id: "test-trigger-wearable".to_string(),
                    event: "dry_run".to_string(),
                    dry_run: true,
                    restore_sink_volume: None,
                };
                let cfg = core
                    .inner
                    .lock()
                    .unwrap()
                    .loaded_config
                    .config
                    .actions
                    .clone();
                let _ = core.pipeline.execute(&ctx, &cfg).await;
            }
        });

        Ok(eff_sec)
    }

    async fn persist_active_sleep_trigger(
        &self,
        session_id: Option<&str>,
        sleeping_ts_ms: i64,
        action: PowerAction,
    ) {
        let Some(sid) = session_id else {
            return;
        };
        if let Err(err) = self
            .persistence
            .mark_session_sleep_trigger(sid.to_string(), sleeping_ts_ms, action)
            .await
        {
            tracing::warn!(
                error = %err,
                ?action,
                "failed to persist active session sleep trigger state"
            );
        }
    }

    pub async fn deliver_grace_outcome(&self, outcome: GraceOutcome) {
        let _ = self
            .engine_ctrl_tx
            .send(EngineControlEvent::GraceOutcome(outcome))
            .await;
    }

    async fn deliver_silent_expired(&self, ts_ms: i64) {
        if !self.is_dry_run() {
            self.deliver_grace_outcome(GraceOutcome {
                ts_ms,
                outcome: GraceResult::Expired,
            })
            .await;
        }
    }

    pub async fn handle_confirmed_sleep_onset(self: &Arc<Self>, ts_ms: i64) {
        let (is_paused, cfg, active_session_id, wearable_id) = {
            let guard = self.inner.lock().unwrap();
            (
                guard.paused,
                guard.loaded_config.config.clone(),
                guard.active_session_id.clone(),
                guard
                    .active_wearable_id
                    .clone()
                    .unwrap_or_else(|| "default-wearable".to_string()),
            )
        };
        let session_id = active_session_id
            .clone()
            .unwrap_or_else(|| "default-session".to_string());

        if is_paused {
            tracing::info!(
                "sleep onset confirmed but triggers are paused; transitioning silently to Sleeping"
            );
            self.deliver_silent_expired(ts_ms).await;
            return;
        }

        if cfg.schedule.active_hours_enabled
            && !cfg
                .schedule
                .is_within_active_hours(self.clock.now_local().time())
        {
            tracing::info!(
                "sleep onset confirmed but outside active hours; transitioning silently to Sleeping"
            );
            self.deliver_silent_expired(ts_ms).await;
            return;
        }

        // 2-minute desktop input pre-gate:
        // Desktop activity within trailing 2 min suppresses entering Grace Period
        let is_active = self
            .idle_probe
            .is_user_active_trailing(Duration::from_secs(120))
            .await
            .unwrap_or(false);
        if is_active {
            tracing::info!(
                "desktop activity detected within trailing 2-min pre-gate window; suppressing Grace Period"
            );
            self.deliver_grace_outcome(GraceOutcome {
                ts_ms,
                outcome: GraceResult::AbortedNoPenalty,
            })
            .await;
            return;
        }

        if cfg.actions.pause_media
            && cfg.actions.custom_command.is_empty()
            && !cfg.actions.lock_screen
            && cfg.actions.power_action == PowerAction::None
        {
            let has_playing = self
                .action_executor
                .has_playing_players(&cfg.actions.ignore_players)
                .await
                .unwrap_or(false);
            if !has_playing {
                tracing::info!(
                    "strictly pause_media pipeline with 0 active players; skipping Grace Period and transitioning silently to Sleeping"
                );
                self.deliver_silent_expired(ts_ms).await;
                return;
            }
        }

        let mut eff_actions = cfg.actions.clone();
        let eff_grace = compute_effective_grace_period(
            eff_actions.effective_grace_period_sec(),
            self.idle_probe.backend_kind(),
            eff_actions.power_action,
        );
        eff_actions.grace_period_sec = Some(eff_grace);

        if is_power_action_refused(
            self.idle_probe.backend_kind(),
            eff_actions.power_action,
            eff_actions.strict_idle_backend,
        ) {
            tracing::warn!(
                action = %eff_actions.power_action,
                "destructive power action refused due to strict_idle_backend on degraded idle probe"
            );
            let _ = self
                .notifier
                .show_warning(
                    "Power Action Refused",
                    "Destructive power action refused because strict_idle_backend is enabled and no desktop idle backend is available.",
                    false,
                )
                .await;
            eff_actions.power_action = PowerAction::None;
        } else if self.idle_probe.backend_kind().is_degraded()
            && matches!(
                eff_actions.power_action,
                PowerAction::Suspend | PowerAction::Poweroff
            )
        {
            let _ = self
                .notifier
                .show_warning(
                    "Degraded Idle Backend",
                    "No desktop idle backend available. Enforcing a >= 90s Grace Period safety floor.",
                    false,
                )
                .await;
        }

        let params = GraceRunParams {
            session_id: session_id.clone(),
            wearable_id: wearable_id.clone(),
            config: eff_actions.clone(),
            grace_urgency: cfg.notifications.grace_urgency,
            dry_run: self.is_dry_run(),
        };

        let (tx, rx) = mpsc::channel(8);
        let tx_owner = tx.clone();
        self.set_active_grace(tx, params.clone());

        let core = Arc::clone(self);
        tokio::spawn(async move {
            let report = core.coordinator.run(params, rx).await;
            core.clear_active_grace_for(&tx_owner);
            match report.outcome {
                GraceRunOutcome::Completed(gr) => {
                    if gr.outcome == GraceResult::Expired {
                        core.set_detector_phase(
                            DetectorState::Sleeping,
                            Some(session_id.clone()),
                            Some(wearable_id.clone()),
                        );
                        let rapid_wake_cancel_rx = (eff_actions.power_action == PowerAction::None
                            && !core.is_dry_run())
                        .then(|| {
                            core.arm_rapid_wake_window(
                                &session_id,
                                &wearable_id,
                                gr.ts_ms.saturating_add(RAPID_WAKE_WINDOW_MS),
                            )
                        });
                        if !core.is_dry_run() {
                            *core.sleep_triggered_at.lock().unwrap() = Some(gr.ts_ms);
                            *core.trigger_power_action.lock().unwrap() = eff_actions.power_action;
                            // Deliver Sleeping transition and persist trigger metadata before any
                            // destructive power action can trigger SIGTERM or OS shutdown.
                            core.deliver_grace_outcome(gr).await;
                            if matches!(
                                eff_actions.power_action,
                                PowerAction::Suspend | PowerAction::Poweroff
                            ) {
                                core.persist_active_sleep_trigger(
                                    active_session_id.as_deref(),
                                    gr.ts_ms,
                                    eff_actions.power_action,
                                )
                                .await;
                            }
                        }
                        let ctx = PipelineContext {
                            session_id: session_id.clone(),
                            wearable_id: wearable_id.clone(),
                            event: "sleep_trigger".to_string(),
                            dry_run: core.is_dry_run(),
                            restore_sink_volume: report.restore_sink_volume,
                        };
                        let res = match core.pipeline.execute(&ctx, &eff_actions).await {
                            Ok(res) => res,
                            Err(err) => {
                                tracing::warn!(error = %err, "sleep action pipeline aborted");
                                PipelineResult::default()
                            }
                        };
                        if !core.is_dry_run()
                            && eff_actions.power_action != PowerAction::None
                            && !matches!(res.power_action_result, Some(PowerActionResult::Executed))
                        {
                            *core.trigger_power_action.lock().unwrap() = PowerAction::None;
                            core.persist_active_sleep_trigger(
                                active_session_id.as_deref(),
                                gr.ts_ms,
                                PowerAction::None,
                            )
                            .await;
                        }
                        match res.power_action_result {
                            Some(PowerActionResult::RefusedInhibited(ref reason)) => {
                                core.set_logind_inhibited_alert(Some(reason));
                            }
                            Some(PowerActionResult::Executed) => {
                                core.set_logind_inhibited_alert(None);
                            }
                            _ => {}
                        }

                        if let Some(mut cancel_rx) = rapid_wake_cancel_rx
                            && !res.paused_players.is_empty()
                            && core.is_rapid_wake_active_for(&session_id)
                        {
                            let c_watch = Arc::clone(&core);
                            let paused_targets = res.paused_players.clone();
                            let s_id = session_id.clone();
                            let mut shutdown_rx = core.shutdown_rx.clone();
                            let task = tokio::spawn(async move {
                                let resumed = tokio::select! {
                                    biased;
                                    _ = shutdown_rx.changed() => false,
                                    _ = cancel_rx.changed() => false,
                                    resumed = c_watch.action_executor.watch_mpris_resume(&paused_targets) => resumed,
                                };
                                if resumed {
                                    let now_ms = c_watch.clock.now_utc().timestamp_millis();
                                    if let Some((s, w)) =
                                        c_watch.try_consume_rapid_wake_fp_from_mpris(&s_id, now_ms)
                                    {
                                        tracing::info!(
                                            "MPRIS player resumed playback within 15-min Rapid Wake Window; recording FP"
                                        );
                                        c_watch.set_detector_phase(
                                            DetectorState::Monitoring,
                                            Some(s),
                                            Some(w),
                                        );
                                        c_watch
                                            .deliver_grace_outcome(GraceOutcome {
                                                ts_ms: now_ms,
                                                outcome: GraceResult::PostTriggerRapidWake,
                                            })
                                            .await;
                                    }
                                } else {
                                    c_watch.clear_rapid_wake_task_if_same(&s_id);
                                }
                            });
                            core.attach_rapid_wake_task(&session_id, task);
                        }
                    } else {
                        if matches!(
                            gr.outcome,
                            GraceResult::Cancelled
                                | GraceResult::Snoozed { .. }
                                | GraceResult::AbortedNoPenalty
                        ) {
                            let is_still_active = {
                                let guard = core.inner.lock().expect("daemon state mutex poisoned");
                                guard.active_session_id.as_deref() == Some(&session_id)
                                    && guard.detector_state != DetectorState::Idle
                            };
                            if is_still_active {
                                core.set_detector_phase(
                                    DetectorState::Monitoring,
                                    Some(session_id.clone()),
                                    Some(wearable_id.clone()),
                                );
                            }
                        }
                        if !core.is_dry_run() {
                            core.deliver_grace_outcome(gr).await;
                        }
                    }
                }
                GraceRunOutcome::AsymmetricSignalLost => {
                    core.set_detector_phase(
                        DetectorState::Monitoring,
                        Some(session_id.clone()),
                        Some(wearable_id.clone()),
                    );
                    let ctx = PipelineContext {
                        session_id,
                        wearable_id,
                        event: "sleep_trigger".to_string(),
                        dry_run: core.is_dry_run(),
                        restore_sink_volume: None,
                    };
                    let mut non_disruptive = cfg.actions.clone();
                    non_disruptive.custom_command.clear();
                    non_disruptive.lock_screen = false;
                    non_disruptive.power_action = PowerAction::None;
                    let _ = core.pipeline.execute(&ctx, &non_disruptive).await;
                    if !core.is_dry_run() {
                        let now_ms = core.clock.now_utc().timestamp_millis();
                        core.deliver_grace_outcome(GraceOutcome {
                            ts_ms: now_ms,
                            outcome: GraceResult::Expired,
                        })
                        .await;
                    }
                }
            }
        });
    }
}
