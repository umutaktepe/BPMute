use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::config::{ActionsConfig, GraceUrgency, PowerAction};
use crate::daemon::DaemonClock;
use crate::idle::IdleProbe;
use crate::ipc::protocol::GraceTickEvent;
use crate::ipc::pubsub::EventBroker;
use crate::sleep_engine::{GraceOutcome, GraceResult};

use super::traits::{
    ActionExecutor, GraceNoticeSpec, GracePhase, NotificationEvent, Notifier, Urgency,
};

/// Fixed non-resetting duration of the `Activity Hold` phase once desktop activity is detected.
const ACTIVITY_HOLD_SEC: u32 = 10;
/// Maximum duration (in seconds) of `Grace Audio Fade` across the end of `Grace Period` (ADR-0017).
const GRACE_FADE_MAX_SEC: u32 = 60;
/// Minimum normalized sink volume required to activate `Grace Audio Fade` (`<= 5%` skips silently).
const GRACE_FADE_MIN_LEVEL: f64 = 0.05;
/// Tolerance for quantization/rounding differences when detecting manual sink volume changes.
const MANUAL_OVERRIDE_TOLERANCE: f64 = 0.03;

/// Control messages delivered to [`GraceCoordinator`] while a Grace Period is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraceControlCmd {
    Cancel,
    Snooze { duration_sec: Option<u32> },
    ArousalAbort,
    SignalLost,
    PrepareForSleep,
}

/// Parameters for starting a cancellable Grace Period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraceRunParams {
    pub session_id: String,
    pub wearable_id: String,
    pub config: ActionsConfig,
    pub grace_urgency: GraceUrgency,
    pub dry_run: bool,
}

/// Resolves the notification urgency for a Grace Period from `notifications.grace_urgency`
/// and `actions.power_action`.
fn resolve_grace_urgency(grace_urgency: GraceUrgency, power_action: PowerAction) -> Urgency {
    match grace_urgency {
        GraceUrgency::Auto => match power_action {
            PowerAction::None => Urgency::Normal,
            PowerAction::Suspend | PowerAction::Poweroff => Urgency::Critical,
        },
        GraceUrgency::Normal => Urgency::Normal,
        GraceUrgency::Critical => Urgency::Critical,
    }
}

/// Execution outcome of [`GraceCoordinator::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraceRunOutcome {
    Completed(GraceOutcome),
    AsymmetricSignalLost,
}

/// Complete report returned by [`GraceCoordinator::run`].
#[derive(Debug, Clone, PartialEq)]
pub struct GraceRunReport {
    pub outcome: GraceRunOutcome,
    /// Original sink volume level to restore immediately after `Pause()` completes
    /// when `Grace Audio Fade` ran to expiration without a manual user override.
    pub restore_sink_volume: Option<f64>,
}

enum GraceFadeState {
    Pending,
    Active {
        initial_level: f64,
        last_written: f64,
        span_sec: u32,
    },
    Inactive,
}

impl GraceFadeState {
    fn from_params(params: &GraceRunParams) -> Self {
        let is_dry_run = params.dry_run || params.config.dry_run;
        if params.config.grace_fade_audio && params.config.pause_media && !is_dry_run {
            Self::Pending
        } else {
            Self::Inactive
        }
    }

    async fn maybe_start(
        &mut self,
        remaining_sec: u32,
        executor: &dyn ActionExecutor,
        ignore_players: &[String],
    ) {
        if !matches!(self, Self::Pending)
            || remaining_sec == 0
            || remaining_sec > GRACE_FADE_MAX_SEC
        {
            return;
        }
        let has_playing = executor
            .has_playing_players(ignore_players)
            .await
            .unwrap_or(false);
        if !has_playing {
            *self = Self::Inactive;
            return;
        }
        let Some(vol) = executor.get_default_sink_volume().await else {
            *self = Self::Inactive;
            return;
        };
        if vol.muted || !vol.level.is_finite() || vol.level <= GRACE_FADE_MIN_LEVEL {
            *self = Self::Inactive;
            return;
        }
        *self = Self::Active {
            initial_level: vol.level,
            last_written: vol.level,
            span_sec: remaining_sec,
        };
    }

    async fn step_tick(
        &mut self,
        remaining_sec: u32,
        executor: &dyn ActionExecutor,
        ignore_players: &[String],
    ) {
        match *self {
            Self::Inactive => {}
            Self::Pending => {
                self.maybe_start(remaining_sec, executor, ignore_players)
                    .await;
            }
            Self::Active {
                initial_level,
                last_written,
                span_sec,
            } => {
                if self.check_manual_override(executor, last_written).await {
                    *self = Self::Inactive;
                    return;
                }
                let ratio = f64::from(remaining_sec) / f64::from(span_sec.max(1));
                let next_level = (initial_level * ratio).max(0.0);
                if executor.set_default_sink_volume(next_level).await {
                    *self = Self::Active {
                        initial_level,
                        last_written: next_level,
                        span_sec,
                    };
                } else {
                    *self = Self::Inactive;
                }
            }
        }
    }

    async fn restore_now(&mut self, executor: &dyn ActionExecutor) {
        let Self::Active {
            initial_level,
            last_written,
            ..
        } = *self
        else {
            *self = Self::Inactive;
            return;
        };
        *self = Self::Inactive;
        if self.check_manual_override(executor, last_written).await {
            return;
        }
        let _ = executor.set_default_sink_volume(initial_level).await;
    }

    fn take_restore_on_expiry(&mut self) -> Option<f64> {
        let state = std::mem::replace(self, Self::Inactive);
        match state {
            Self::Active { initial_level, .. } => Some(initial_level),
            Self::Pending | Self::Inactive => None,
        }
    }

    async fn check_manual_override(
        &self,
        executor: &dyn ActionExecutor,
        last_written: f64,
    ) -> bool {
        let Some(cur) = executor.get_default_sink_volume().await else {
            return true;
        };
        let overridden = cur.muted
            || !cur.level.is_finite()
            || (cur.level - last_written).abs() > MANUAL_OVERRIDE_TOLERANCE;
        if overridden {
            tracing::info!(
                expected = last_written,
                actual = cur.level,
                muted = cur.muted,
                "manual sink volume change detected during Grace Audio Fade; stopping fade"
            );
        }
        overridden
    }
}

/// Manages the cancellable Grace Period countdown, notification updates, and cancellation hooks.
pub struct GraceCoordinator {
    action_executor: Arc<dyn ActionExecutor>,
    notifier: Arc<dyn Notifier>,
    idle_probe: Arc<dyn IdleProbe>,
    clock: Arc<dyn DaemonClock>,
    broker: Arc<EventBroker>,
}

impl GraceCoordinator {
    /// Creates a new coordinator with injected action executor, notification, clock, and event broker boundaries.
    pub fn new(
        action_executor: Arc<dyn ActionExecutor>,
        notifier: Arc<dyn Notifier>,
        idle_probe: Arc<dyn IdleProbe>,
        clock: Arc<dyn DaemonClock>,
        broker: Arc<EventBroker>,
    ) -> Self {
        Self {
            action_executor,
            notifier,
            idle_probe,
            clock,
            broker,
        }
    }

    /// Runs the cancellable Grace Period countdown loop:
    /// - Manages single `replaces_id` notification updated every 5 s, then every 1 s in final 10 s
    ///   during `Countdown`, and every 1 s during `ActivityHold`
    /// - Transitions from `Countdown` to a fixed 10 s `ActivityHold` on the first post-settle idle event
    /// - Emits `GraceTick` push events every 1 s (and immediately upon entering `ActivityHold`)
    /// - Handles `Cancel`, `Snooze`, `NotificationClosed` (non-cancelling), and asymmetric `Signal Lost`
    /// - Closes notification via `CloseNotification(id)` upon exit
    pub async fn run(
        &self,
        params: GraceRunParams,
        mut ctrl_rx: mpsc::Receiver<GraceControlCmd>,
    ) -> GraceRunReport {
        let total_sec = params.config.effective_grace_period_sec();
        let mut remaining_sec = total_sec;
        let mut phase = GracePhase::Countdown;

        let urgency = resolve_grace_urgency(params.grace_urgency, params.config.power_action);

        let mut notif_rx = self.notifier.subscribe_actions();
        let mut active_notice_id = 0;
        let mut notice_dismissed = false;
        self.refresh_notice(
            &mut active_notice_id,
            notice_dismissed,
            GraceNoticeSpec {
                remaining_sec,
                total_sec,
                phase,
                urgency,
                dry_run: params.dry_run,
            },
        )
        .await;

        let mut idle_rx = self
            .idle_probe
            .watch_grace_period_activity(Duration::from_secs(1))
            .await
            .ok();

        let mut fade = GraceFadeState::from_params(&params);
        fade.maybe_start(
            remaining_sec,
            self.action_executor.as_ref(),
            &params.config.ignore_players,
        )
        .await;

        // Publish initial tick at start
        self.publish_tick(&params, remaining_sec, total_sec, phase);
        let mut tick_deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        loop {
            tokio::select! {
                biased;

                cmd_opt = ctrl_rx.recv() => {
                    let outcome = match cmd_opt {
                        None | Some(GraceControlCmd::ArousalAbort | GraceControlCmd::PrepareForSleep) => {
                            let now_ms = self.clock.now_utc().timestamp_millis();
                            GraceRunOutcome::Completed(GraceOutcome {
                                ts_ms: now_ms,
                                outcome: GraceResult::AbortedNoPenalty,
                            })
                        }
                        Some(GraceControlCmd::Cancel) => {
                            let now_ms = self.clock.now_utc().timestamp_millis();
                            GraceRunOutcome::Completed(GraceOutcome {
                                ts_ms: now_ms,
                                outcome: GraceResult::Cancelled,
                            })
                        }
                        Some(GraceControlCmd::Snooze { duration_sec }) => {
                            let now_ms = self.clock.now_utc().timestamp_millis();
                            let dur = duration_sec.unwrap_or(params.config.snooze_duration_min * 60);
                            GraceRunOutcome::Completed(GraceOutcome {
                                ts_ms: now_ms,
                                outcome: GraceResult::Snoozed { duration_sec: dur },
                            })
                        }
                        Some(GraceControlCmd::SignalLost) => {
                            let _ = self
                                .notifier
                                .show_info(
                                    "Signal Lost",
                                    "Wearable signal lost during Grace Period. Skipping disruptive actions.",
                                )
                                .await;
                            GraceRunOutcome::AsymmetricSignalLost
                        }
                    };
                    return self
                        .finish_early_exit(&mut fade, active_notice_id, &params, total_sec, phase, outcome)
                        .await;
                }

                Some(()) = async {
                    match idle_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Single-shot trigger: stop consuming idle events so continuous input
                    // never resets or extends the fixed 10 s Activity Hold timer.
                    phase = GracePhase::ActivityHold;
                    remaining_sec = ACTIVITY_HOLD_SEC;
                    idle_rx = None;
                    tick_deadline = tokio::time::Instant::now() + Duration::from_secs(1);

                    fade.restore_now(self.action_executor.as_ref()).await;
                    self.publish_tick(&params, remaining_sec, total_sec, phase);
                    tracing::info!(
                        "desktop user activity detected during Grace Period; entering 10s Activity Hold"
                    );

                    self.refresh_notice(
                        &mut active_notice_id,
                        notice_dismissed,
                        GraceNoticeSpec {
                            remaining_sec,
                            total_sec,
                            phase,
                            urgency,
                            dry_run: params.dry_run,
                        },
                    )
                    .await;
                }

                Some(notif_ev) = notif_rx.recv() => {
                    match notif_ev {
                        NotificationEvent::ActionInvoked { id, action_key } => {
                            if active_notice_id != 0 && id != active_notice_id {
                                continue;
                            }
                            let now_ms = self.clock.now_utc().timestamp_millis();
                            let result = if action_key == "cancel" || action_key == "default" {
                                Some(GraceResult::Cancelled)
                            } else if action_key == "snooze" {
                                Some(GraceResult::Snoozed {
                                    duration_sec: params.config.snooze_duration_min * 60,
                                })
                            } else {
                                None
                            };
                            if let Some(res) = result {
                                return self
                                    .finish_early_exit(
                                        &mut fade,
                                        active_notice_id,
                                        &params,
                                        total_sec,
                                        phase,
                                        GraceRunOutcome::Completed(GraceOutcome {
                                            ts_ms: now_ms,
                                            outcome: res,
                                        }),
                                    )
                                    .await;
                            }
                        }
                        NotificationEvent::NotificationClosed { id, reason } => {
                            if active_notice_id != 0 && id == active_notice_id {
                                active_notice_id = 0;
                                if reason == 2 {
                                    // Non-cancelling: user dismiss / swipe keeps countdown active
                                    // without repeatedly re-popping the dismissed notification.
                                    notice_dismissed = true;
                                }
                            }
                        }
                    }
                }

                _ = tokio::time::sleep_until(tick_deadline) => {
                    tick_deadline += Duration::from_secs(1);
                    remaining_sec = remaining_sec.saturating_sub(1);
                    if phase == GracePhase::Countdown {
                        fade.step_tick(
                            remaining_sec,
                            self.action_executor.as_ref(),
                            &params.config.ignore_players,
                        )
                        .await;
                    }
                    self.publish_tick(&params, remaining_sec, total_sec, phase);

                    if remaining_sec == 0 {
                        let now_ms = self.clock.now_utc().timestamp_millis();
                        self.close_notice_if_active(active_notice_id).await;
                        let (outcome, restore_sink_volume) = match phase {
                            GracePhase::Countdown => {
                                (GraceResult::Expired, fade.take_restore_on_expiry())
                            }
                            GracePhase::ActivityHold => (GraceResult::Cancelled, None),
                        };
                        return GraceRunReport {
                            outcome: GraceRunOutcome::Completed(GraceOutcome {
                                ts_ms: now_ms,
                                outcome,
                            }),
                            restore_sink_volume,
                        };
                    }

                    let should_refresh_notice = match phase {
                        GracePhase::Countdown => {
                            remaining_sec.is_multiple_of(5) || remaining_sec <= 10
                        }
                        GracePhase::ActivityHold => true,
                    };

                    if should_refresh_notice {
                        self.refresh_notice(
                            &mut active_notice_id,
                            notice_dismissed,
                            GraceNoticeSpec {
                                remaining_sec,
                                total_sec,
                                phase,
                                urgency,
                                dry_run: params.dry_run,
                            },
                        )
                        .await;
                    }
                }
            }
        }
    }

    async fn finish_early_exit(
        &self,
        fade: &mut GraceFadeState,
        active_notice_id: u32,
        params: &GraceRunParams,
        total_sec: u32,
        phase: GracePhase,
        outcome: GraceRunOutcome,
    ) -> GraceRunReport {
        fade.restore_now(self.action_executor.as_ref()).await;
        self.close_notice_if_active(active_notice_id).await;
        self.publish_tick(params, 0, total_sec, phase);
        GraceRunReport {
            outcome,
            restore_sink_volume: None,
        }
    }

    async fn refresh_notice(
        &self,
        active_notice_id: &mut u32,
        notice_dismissed: bool,
        spec: GraceNoticeSpec,
    ) {
        if !notice_dismissed
            && let Ok(new_id) = self
                .notifier
                .show_grace_notice(*active_notice_id, spec)
                .await
        {
            *active_notice_id = new_id;
        }
    }

    async fn close_notice_if_active(&self, id: u32) {
        if id != 0 {
            let _ = self.notifier.close_notice(id).await;
        }
    }

    fn publish_tick(
        &self,
        params: &GraceRunParams,
        remaining_sec: u32,
        total_sec: u32,
        phase: GracePhase,
    ) {
        let tick = GraceTickEvent {
            session_id: params.session_id.clone(),
            remaining_sec,
            total_sec,
            power_action: params.config.power_action,
            dry_run: params.dry_run || params.config.dry_run,
            planned_steps: params.config.planned_pipeline_steps(),
            phase,
        };
        if let Ok(v) = serde_json::to_value(tick) {
            self.broker.publish_control("GraceTick", v);
        }
    }
}
