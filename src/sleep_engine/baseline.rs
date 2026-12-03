//! Adaptive `Quiet-Wake Baseline` tracker with spike exclusion and freeze hysteresis.

use std::collections::VecDeque;

use crate::sleep_engine::ppg::{RawEpochMetrics, SIGMA_MIN_BPM, quantile};
use crate::sleep_engine::types::CalibrationPriors;

const MAX_BASELINE_EPOCHS: usize = 180; // 45 min at 15 s cadence
const MAX_BASELINE_AGE_MS: i64 = 2_700_000; // 45 min trailing calm-wake window
const WARMUP_RECOVERY_AGE_MS: i64 = 120_000; // 2 min trailing window during steep post-workout recovery
const WARMUP_RECOVERY_SLOPE_THRESHOLD: f64 = -0.75; // bpm/min
const MIN_RETAINED_EPOCHS: usize = 4;
const SPIKE_MULTIPLIER: f64 = 1.15; // Exclude > +15% ActiveWake spikes
const MAX_REANCHOR_NEG_SLOPE: f64 = -0.15; // bpm/min: block N1 deceleration descent
const MAX_REANCHOR_POS_SLOPE: f64 = 0.75; // bpm/min: exclude rising edges of ActiveWake spikes
const FLAT_REANCHOR_DEEP_DROP_SIGMA: f64 = 2.5; // z_HR < -2.5 guard on flat/positive slopes
const FLAT_REANCHOR_UPWARD_DRIFT_SIGMA: f64 = 1.5; // block mildly elevated animated watching drift in Monitoring
const MONITORING_FLAT_RECOVERY_MIN_DROP_SIGMA: f64 = 1.0; // min baseline elevation/drop for Monitoring flat recovery purge
const SLEEP_BAND_MARGIN_BPM: f64 = 2.0; // calibrated mu_sleep band margin on flat/positive slopes
const WARMUP_RECOVERY_MIN_EPOCHS: u32 = 2; // require >= 30 s steep recovery in Warmup
const CALM_RECOVERY_CLEAR_EPOCHS: u32 = 8; // 2 min calm non-descending wake ends post-activity recovery
const ACTIVE_WAKE_BURST_THRESHOLD: f64 = 0.50; // HMM P(ActiveWake) threshold for Monitoring burst detection
const ACTIVE_WAKE_BURST_MIN_EPOCHS: u32 = 3; // 45 s sustained ActiveWake arms Monitoring recovery

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
/// Post-warmup `Quiet-Wake Baseline` update outcome returned to [`SleepEngine`].
pub struct PostWarmupOutcome {
    /// Evicted transient movement `Epochs`, lowering `mu_hr` by `> 2 * sigma_hr`.
    pub reset_hmm: bool,
    /// Sustained `Monitoring` `ActiveWake` burst just subsided; arm post-activity stabilization.
    pub arm_stabilization: bool,
}

#[derive(Debug, Clone, Copy)]
struct PostWarmupContext<'a> {
    priors: &'a CalibrationPriors,
    calibrated_wake_hr: Option<f64>,
    anomalous: bool,
    in_sleep_band: bool,
    in_cancel_cooldown: bool,
}

#[derive(Debug, Clone, Copy)]
struct BaselineEpoch {
    ts_ms: i64,
    hr_bpm_60s: f64,
    local_mad_120s: f64,
    ln_rmssd_60s: Option<f64>,
}

/// Adaptive trailing `Quiet-Wake Baseline` over calm wake `Epochs`.
#[derive(Debug, Clone)]
pub struct QuietWakeBaseline {
    epochs: VecDeque<BaselineEpoch>,
    mu_hr: Option<f64>,
    calm_anchor_hr: Option<f64>,
    sigma_hr: f64,
    mu_ln_rmssd: Option<f64>,
    frozen: bool,
    warmup_recovery_streak: u32,
    calm_recovery_clear_streak: u32,
    post_activity_recovery_active: bool,
    candidate_seen: bool,
    cancel_cooldown_until_ms: Option<i64>,
    post_cancel_movement_seen: bool,
    monitoring_active_wake_streak: u32,
    monitoring_recovery_armed: bool,
    monitoring_pre_burst_mu_hr: Option<f64>,
}

impl Default for QuietWakeBaseline {
    fn default() -> Self {
        Self::new()
    }
}

impl QuietWakeBaseline {
    /// Creates an empty, unfrozen `Quiet-Wake Baseline`.
    pub fn new() -> Self {
        Self {
            epochs: VecDeque::with_capacity(MAX_BASELINE_EPOCHS),
            mu_hr: None,
            calm_anchor_hr: None,
            sigma_hr: SIGMA_MIN_BPM,
            mu_ln_rmssd: None,
            frozen: false,
            warmup_recovery_streak: 0,
            calm_recovery_clear_streak: 0,
            post_activity_recovery_active: false,
            candidate_seen: false,
            cancel_cooldown_until_ms: None,
            post_cancel_movement_seen: false,
            monitoring_active_wake_streak: 0,
            monitoring_recovery_armed: false,
            monitoring_pre_burst_mu_hr: None,
        }
    }

    /// Returns whether baseline adaptation is currently frozen.
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Sets the freeze state directly (e.g., entering `Candidate`/`Confirmed`/`Sleeping`).
    pub fn set_frozen(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    /// Returns the current baseline HR mean, falling back to `fallback_hr` before first `Epoch`.
    pub fn mu_hr_or(&self, fallback_hr: f64) -> f64 {
        self.mu_hr.unwrap_or(fallback_hr)
    }

    /// Returns the current baseline HR scale, floored at `SIGMA_MIN_BPM` (`2.0 bpm`).
    pub fn sigma_hr(&self) -> f64 {
        self.sigma_hr.max(SIGMA_MIN_BPM)
    }

    /// Returns the baseline median `ln(RMSSD)` if calm-wake HRV `Epochs` have been observed.
    pub fn mu_ln_rmssd(&self) -> Option<f64> {
        self.mu_ln_rmssd
    }

    /// Returns `Some(mu_hr)` if at least one calm-wake `Epoch` has been accepted.
    pub fn mu_hr(&self) -> Option<f64> {
        self.mu_hr
    }

    /// Unfreezes on desktop-activity wake hints so calm waking `Epochs` can re-anchor baseline.
    pub fn on_desktop_wake_hint(&mut self) {
        self.frozen = false;
    }

    /// Unfreezes `Quiet-Wake Baseline` on `PostTriggerRapidWake` while retaining pre-sleep `Epochs`.
    pub fn on_rapid_wake_cooldown_start(&mut self) {
        self.frozen = false;
        self.warmup_recovery_streak = 0;
        self.calm_recovery_clear_streak = 0;
        self.clear_cancel_cooldown_tracking();
        self.clear_recovery_tracking();
    }

    /// Marks that the session crossed into `Candidate`, freezing adaptation and locking out
    /// destructive post-activity recovery purges across any subsequent `Candidate` reset.
    pub fn on_candidate_entered(&mut self) {
        self.frozen = true;
        self.candidate_seen = true;
        self.clear_cancel_cooldown_tracking();
        self.clear_recovery_tracking();
    }

    /// Unfreezes and clears stale pre-cancel `Epochs` without pinning a single seed `Epoch`
    /// so calm waking `Epochs` during cooldown rebuild an unbiased `Quiet-Wake Baseline`.
    pub fn on_cancel_cooldown_start(&mut self, cooldown_until_ms: i64) {
        self.frozen = false;
        self.candidate_seen = false;
        self.warmup_recovery_streak = 0;
        self.calm_recovery_clear_streak = 0;
        self.cancel_cooldown_until_ms = Some(cooldown_until_ms);
        self.clear_recovery_tracking();
        self.epochs.clear();
        self.clear_estimates();
    }

    fn clear_cancel_cooldown_tracking(&mut self) {
        self.cancel_cooldown_until_ms = None;
        self.post_cancel_movement_seen = false;
    }

    fn clear_recovery_tracking(&mut self) {
        self.post_activity_recovery_active = false;
        self.post_cancel_movement_seen = false;
        self.monitoring_active_wake_streak = 0;
        self.monitoring_recovery_armed = false;
        self.monitoring_pre_burst_mu_hr = None;
    }

    fn clear_estimates(&mut self) {
        self.mu_hr = None;
        self.calm_anchor_hr = None;
        self.sigma_hr = SIGMA_MIN_BPM;
        self.mu_ln_rmssd = None;
    }

    /// Seeds or updates the baseline during `Warmup` from a non-frozen `Epoch`.
    pub fn accept_warmup(&mut self, raw: &RawEpochMetrics) {
        if raw.accumulators_frozen {
            return;
        }
        self.frozen = false;
        if raw.hr_slope_4m < WARMUP_RECOVERY_SLOPE_THRESHOLD {
            self.evict_older_than(raw.ts_ms, WARMUP_RECOVERY_AGE_MS);
            self.warmup_recovery_streak = self.warmup_recovery_streak.saturating_add(1);
            self.calm_recovery_clear_streak = 0;
            if self.warmup_recovery_streak >= WARMUP_RECOVERY_MIN_EPOCHS {
                self.post_activity_recovery_active = true;
            }
        } else {
            self.warmup_recovery_streak = 0;
            if raw.hr_slope_4m >= MAX_REANCHOR_NEG_SLOPE {
                self.advance_calm_recovery_clear();
            } else {
                self.calm_recovery_clear_streak = 0;
            }
        }
        self.try_record_epoch(raw);
    }

    /// Applies post-warmup adaptive re-anchoring and freeze hysteresis rules (ADR-0004, ADR-0018).
    pub fn update_post_warmup(
        &mut self,
        raw: &RawEpochMetrics,
        p_active_wake: f64,
        p_sleep: f64,
        in_candidate_or_later: bool,
        priors: &CalibrationPriors,
        anomalous: bool,
    ) -> PostWarmupOutcome {
        if self
            .cancel_cooldown_until_ms
            .is_some_and(|until| raw.ts_ms >= until)
        {
            self.clear_cancel_cooldown_tracking();
        }
        let in_cancel_cooldown = self.cancel_cooldown_until_ms.is_some();

        if in_candidate_or_later {
            self.frozen = true;
            self.clear_recovery_tracking();
            return PostWarmupOutcome::default();
        }

        if !raw.accumulators_frozen && p_active_wake >= ACTIVE_WAKE_BURST_THRESHOLD {
            if p_sleep < 0.30 {
                self.frozen = false;
            }
            if self.monitoring_active_wake_streak == 0 && !self.monitoring_recovery_armed {
                self.monitoring_pre_burst_mu_hr = self.mu_hr;
            }
            self.monitoring_active_wake_streak =
                self.monitoring_active_wake_streak.saturating_add(1);
            if self.monitoring_active_wake_streak >= ACTIVE_WAKE_BURST_MIN_EPOCHS {
                self.monitoring_recovery_armed = true;
            }
            if in_cancel_cooldown {
                self.post_cancel_movement_seen = true;
            }
            return PostWarmupOutcome::default();
        }
        let arm_stabilization = self.monitoring_active_wake_streak >= ACTIVE_WAKE_BURST_MIN_EPOCHS;
        self.monitoring_active_wake_streak = 0;

        let calibrated_wake_hr = priors.wake_median.or(priors.mu_wake);
        let in_sleep_band =
            self.is_in_sleep_band(raw.hr_bpm_60s, priors, calibrated_wake_hr, anomalous);
        let allow_cancel_recovery_unfreeze = in_cancel_cooldown
            && self.post_cancel_movement_seen
            && !in_sleep_band
            && self.is_elevated_recovery_drop(raw.hr_bpm_60s, calibrated_wake_hr, true);
        let allow_monitoring_recovery_unfreeze = !in_cancel_cooldown
            && (self.post_activity_recovery_active || self.monitoring_recovery_armed)
            && !in_sleep_band
            && !anomalous
            && calibrated_wake_hr.is_some_and(|w| {
                raw.hr_bpm_60s >= w
                    && self.is_elevated_recovery_drop(raw.hr_bpm_60s, Some(w), false)
            });

        if p_sleep >= 0.30 && !allow_cancel_recovery_unfreeze && !allow_monitoring_recovery_unfreeze
        {
            self.frozen = true;
            self.post_activity_recovery_active = false;
            return PostWarmupOutcome {
                reset_hmm: false,
                arm_stabilization,
            };
        }

        let Some(local_var_ratio) = self.local_var_ratio_if_calm_inner(raw, in_cancel_cooldown)
        else {
            return PostWarmupOutcome {
                reset_hmm: false,
                arm_stabilization,
            };
        };

        let ctx = PostWarmupContext {
            priors,
            calibrated_wake_hr,
            anomalous,
            in_sleep_band,
            in_cancel_cooldown,
        };
        let (record_epoch, mut outcome) = if raw.hr_slope_4m < MAX_REANCHOR_NEG_SLOPE {
            self.update_post_warmup_descending(raw, local_var_ratio, ctx)
        } else {
            self.update_post_warmup_flat(raw, ctx)
        };

        if record_epoch {
            self.try_record_epoch(raw);
        }
        outcome.arm_stabilization = arm_stabilization;
        outcome
    }

    fn is_elevated_recovery_drop(
        &self,
        raw_hr: f64,
        calibrated_wake_hr: Option<f64>,
        allow_uncalibrated: bool,
    ) -> bool {
        self.mu_hr.is_some_and(|mu| {
            let elevated_above_wake = match calibrated_wake_hr {
                Some(w) => mu > w + 1.5 * self.sigma_hr(),
                None => allow_uncalibrated,
            };
            elevated_above_wake && raw_hr < mu - 1.5 * self.sigma_hr()
        })
    }

    fn update_post_warmup_descending(
        &mut self,
        raw: &RawEpochMetrics,
        local_var_ratio: f64,
        ctx: PostWarmupContext<'_>,
    ) -> (bool, PostWarmupOutcome) {
        self.calm_recovery_clear_streak = 0;
        if self.candidate_seen && !self.monitoring_recovery_armed {
            return (false, PostWarmupOutcome::default());
        }
        if (ctx.in_cancel_cooldown || self.monitoring_recovery_armed)
            && raw.hr_slope_4m < WARMUP_RECOVERY_SLOPE_THRESHOLD
        {
            self.warmup_recovery_streak = self.warmup_recovery_streak.saturating_add(1);
            if self.warmup_recovery_streak >= WARMUP_RECOVERY_MIN_EPOCHS {
                self.post_activity_recovery_active = true;
                if ctx.in_cancel_cooldown {
                    self.post_cancel_movement_seen = true;
                }
            }
        } else {
            self.warmup_recovery_streak = 0;
        }

        let below_current_baseline = self.mu_hr.is_none_or(|mu| raw.hr_bpm_60s <= mu);
        let ignore_low_var = ctx.in_cancel_cooldown && self.post_activity_recovery_active;
        if !below_current_baseline || (!ignore_low_var && local_var_ratio < 0.80) {
            return (false, PostWarmupOutcome::default());
        }

        if ctx.in_sleep_band {
            self.clear_recovery_tracking();
            return (false, PostWarmupOutcome::default());
        }

        let elevated_above_calibrated = self
            .mu_hr
            .is_some_and(|mu| ctx.calibrated_wake_hr.is_some_and(|w| mu > w));
        let in_calibrated_wake_band = !elevated_above_calibrated
            && ctx
                .calibrated_wake_hr
                .is_some_and(|wake_hr| raw.hr_bpm_60s <= wake_hr);
        if in_calibrated_wake_band {
            self.clear_recovery_tracking();
        }

        if self.post_activity_recovery_active && !in_calibrated_wake_band {
            // Bounded waking post-activity recovery: purge elevated epochs back down toward calm
            // wake while keeping the purge target strictly floored above the personal sleep band.
            let purge_hr = self.bounded_recovery_target(raw.hr_bpm_60s, ctx);
            if self.mu_hr.is_none_or(|mu| purge_hr < mu) {
                let outcome = self.evict_movement_peak_for_outcome(
                    purge_hr,
                    ctx.in_cancel_cooldown || self.monitoring_recovery_armed,
                );
                let record = ctx.in_cancel_cooldown
                    || self.epochs.is_empty()
                    || raw.hr_bpm_60s >= purge_hr - self.sigma_hr();
                return (record, outcome);
            }
            if raw.hr_bpm_60s < purge_hr {
                self.clear_recovery_tracking();
            }
            return (false, PostWarmupOutcome::default());
        }

        // Outside elevated post-activity recovery, never purge calm waking history; only
        // allow unbiased calm-wake recording within normal waking oscillation around mu_hr.
        let within_wake_band = self
            .mu_hr
            .is_some_and(|mu| raw.hr_bpm_60s >= mu - 2.0 * self.sigma_hr());
        (within_wake_band, PostWarmupOutcome::default())
    }

    fn update_post_warmup_flat(
        &mut self,
        raw: &RawEpochMetrics,
        ctx: PostWarmupContext<'_>,
    ) -> (bool, PostWarmupOutcome) {
        self.warmup_recovery_streak = 0;
        let blocked_flat = self.should_block_flat_reanchor(raw.hr_bpm_60s, ctx.in_sleep_band);
        let recovery_armed = self.post_activity_recovery_active
            || (ctx.in_cancel_cooldown && self.post_cancel_movement_seen)
            || self.monitoring_recovery_armed;
        let purge_hr = self.bounded_recovery_target(raw.hr_bpm_60s, ctx);
        let elevated_threshold = if ctx.in_cancel_cooldown {
            1.5 * self.sigma_hr()
        } else {
            MONITORING_FLAT_RECOVERY_MIN_DROP_SIGMA * self.sigma_hr()
        };
        let elevated_movement_peak = self.mu_hr.is_some_and(|mu| {
            (ctx.in_cancel_cooldown
                || ctx.calibrated_wake_hr.is_none_or(|w| {
                    mu > w + MONITORING_FLAT_RECOVERY_MIN_DROP_SIGMA * self.sigma_hr()
                }))
                && purge_hr < mu - elevated_threshold
        });
        if recovery_armed
            && !ctx.in_sleep_band
            && (ctx.in_cancel_cooldown || ctx.calibrated_wake_hr.is_some() || !blocked_flat)
            && elevated_movement_peak
        {
            self.post_activity_recovery_active = true;
            let outcome = self.evict_movement_peak_for_outcome(
                purge_hr,
                ctx.in_cancel_cooldown || self.monitoring_recovery_armed,
            );
            self.advance_calm_recovery_clear();
            return (true, outcome);
        }
        if self.post_activity_recovery_active {
            if ctx.in_sleep_band {
                self.clear_recovery_tracking();
                return (false, PostWarmupOutcome::default());
            }
            self.advance_calm_recovery_clear();
            return (true, PostWarmupOutcome::default());
        }
        if blocked_flat {
            return (false, PostWarmupOutcome::default());
        }
        if !ctx.in_cancel_cooldown
            && self.epochs.len() >= MIN_RETAINED_EPOCHS
            && self.calm_anchor_hr.or(self.mu_hr).is_some_and(|anchor| {
                raw.hr_bpm_60s > anchor + FLAT_REANCHOR_UPWARD_DRIFT_SIGMA * self.sigma_hr()
            })
        {
            return (false, PostWarmupOutcome::default());
        }
        if (ctx.in_cancel_cooldown && self.post_cancel_movement_seen)
            || self.monitoring_recovery_armed
        {
            // Clear transient post-movement flags once calm flat epochs sustain for 2 min.
            self.advance_calm_recovery_clear();
        }
        (true, PostWarmupOutcome::default())
    }

    fn bounded_recovery_target(&self, raw_hr: f64, ctx: PostWarmupContext<'_>) -> f64 {
        if ctx.in_cancel_cooldown {
            return raw_hr;
        }
        let mut floor = raw_hr;
        if !ctx.anomalous {
            if let Some(wake_hr) = ctx.calibrated_wake_hr {
                floor = floor.max(wake_hr);
            }
            if let Some(sleep_ceil) =
                self.sleep_band_ceiling(ctx.priors, ctx.calibrated_wake_hr, ctx.anomalous)
            {
                floor = floor.max(sleep_ceil + 0.5);
            }
        }
        if (ctx.calibrated_wake_hr.is_none() || ctx.anomalous)
            && self.monitoring_recovery_armed
            && let Some(pre_mu) = self.monitoring_pre_burst_mu_hr
        {
            floor = floor.max(pre_mu - 1.5 * self.sigma_hr());
        }
        floor
    }

    fn evict_movement_peak_for_outcome(
        &mut self,
        hr_bpm_60s: f64,
        allow_hmm_reset: bool,
    ) -> PostWarmupOutcome {
        let prev_mu = self.mu_hr;
        self.evict_elevated_above(hr_bpm_60s);
        PostWarmupOutcome {
            reset_hmm: allow_hmm_reset
                && prev_mu.is_some_and(|old| old - hr_bpm_60s > 2.0 * self.sigma_hr()),
            arm_stabilization: false,
        }
    }

    fn sleep_band_ceiling(
        &self,
        priors: &CalibrationPriors,
        calibrated_wake_hr: Option<f64>,
        anomalous: bool,
    ) -> Option<f64> {
        if anomalous {
            return None;
        }
        let mu_sleep = priors.mu_sleep?;
        let sigma = self.sigma_hr();
        let raw_ceiling = mu_sleep + SLEEP_BAND_MARGIN_BPM;
        let sleep_band_ceiling = match calibrated_wake_hr.or(self.mu_hr) {
            Some(wake_hr) => raw_ceiling.min(wake_hr - 2.0 * sigma),
            None => raw_ceiling,
        };
        Some(sleep_band_ceiling)
    }

    fn is_in_sleep_band(
        &self,
        hr_bpm_60s: f64,
        priors: &CalibrationPriors,
        calibrated_wake_hr: Option<f64>,
        anomalous: bool,
    ) -> bool {
        self.sleep_band_ceiling(priors, calibrated_wake_hr, anomalous)
            .is_some_and(|ceiling| hr_bpm_60s <= ceiling)
    }

    fn should_block_flat_reanchor(&self, hr_bpm_60s: f64, in_sleep_band: bool) -> bool {
        let sigma = self.sigma_hr();
        self.mu_hr
            .is_some_and(|mu| hr_bpm_60s < mu - FLAT_REANCHOR_DEEP_DROP_SIGMA * sigma)
            || in_sleep_band
    }

    /// Adapts `Quiet-Wake Baseline` to calm reclining `Epochs` during an active `Settling Window`.
    ///
    /// Keeps the baseline unfrozen even when `P(SleepNREM) >= 0.30` or gentle negative HR slopes
    /// occur, while continuing to reject frozen epochs, rising-edge/MAD bursts, and `> +15%`
    /// `ActiveWake` spikes.
    pub fn update_settling(&mut self, raw: &RawEpochMetrics) {
        if self.local_var_ratio_if_calm(raw).is_none() {
            return;
        }
        if raw.hr_slope_4m < MAX_REANCHOR_NEG_SLOPE
            && self.mu_hr.is_some_and(|mu| raw.hr_bpm_60s < mu)
        {
            self.calm_recovery_clear_streak = 0;
            // Evict stale elevated pre-recline epochs above current calm HR while settling.
            self.evict_elevated_above(raw.hr_bpm_60s);
        } else if raw.hr_slope_4m >= MAX_REANCHOR_NEG_SLOPE && self.post_activity_recovery_active {
            self.advance_calm_recovery_clear();
        } else {
            self.calm_recovery_clear_streak = 0;
        }
        self.try_record_epoch(raw);
    }

    fn local_var_ratio_if_calm(&mut self, raw: &RawEpochMetrics) -> Option<f64> {
        self.local_var_ratio_if_calm_inner(raw, false)
    }

    fn local_var_ratio_if_calm_inner(
        &mut self,
        raw: &RawEpochMetrics,
        track_cancel_movement: bool,
    ) -> Option<f64> {
        self.frozen = false;
        if raw.accumulators_frozen {
            return None;
        }
        let local_var_ratio = raw.local_mad_120s / self.sigma_hr();
        // Exclude rising edges and step-edge MAD bursts of transient ActiveWake spikes.
        if raw.hr_slope_4m > MAX_REANCHOR_POS_SLOPE || local_var_ratio > 1.80 {
            if track_cancel_movement {
                self.post_cancel_movement_seen = true;
            }
            return None;
        }
        Some(local_var_ratio)
    }

    fn evict_elevated_above(&mut self, hr_bpm_60s: f64) {
        let upper_bound = hr_bpm_60s + 1.5 * self.sigma_hr();
        self.epochs.retain(|ep| ep.hr_bpm_60s <= upper_bound);
        if self.epochs.is_empty() {
            self.clear_estimates();
        } else {
            self.recompute();
        }
    }

    fn advance_calm_recovery_clear(&mut self) {
        self.calm_recovery_clear_streak = self.calm_recovery_clear_streak.saturating_add(1);
        if self.calm_recovery_clear_streak >= CALM_RECOVERY_CLEAR_EPOCHS {
            self.clear_recovery_tracking();
        }
    }

    fn try_record_epoch(&mut self, raw: &RawEpochMetrics) {
        if self.epochs.len() >= MIN_RETAINED_EPOCHS
            && let Some(mu) = self.mu_hr
            && raw.hr_bpm_60s > SPIKE_MULTIPLIER * mu
        {
            return;
        }
        self.push_epoch(
            raw.ts_ms,
            BaselineEpoch {
                ts_ms: raw.ts_ms,
                hr_bpm_60s: raw.hr_bpm_60s,
                local_mad_120s: raw.local_mad_120s,
                ln_rmssd_60s: raw.ln_rmssd_60s,
            },
        );
        self.recompute();
    }

    fn evict_older_than(&mut self, now_ms: i64, max_age_ms: i64) {
        while self.epochs.len() > MIN_RETAINED_EPOCHS {
            let expired = self
                .epochs
                .front()
                .is_some_and(|ep| now_ms - ep.ts_ms > max_age_ms);
            if expired {
                self.epochs.pop_front();
            } else {
                break;
            }
        }
    }

    fn push_epoch(&mut self, now_ms: i64, epoch: BaselineEpoch) {
        self.evict_older_than(now_ms, MAX_BASELINE_AGE_MS);
        if self.epochs.len() == MAX_BASELINE_EPOCHS {
            self.epochs.pop_front();
        }
        self.epochs.push_back(epoch);
    }

    fn recompute(&mut self) {
        if self.epochs.is_empty() {
            return;
        }
        let hrs: Vec<f64> = self.epochs.iter().map(|ep| ep.hr_bpm_60s).collect();
        let prelim_med = quantile(&hrs, 0.5).unwrap_or(65.0);

        // Exclude > +15% spikes above preliminary quiet median when >= 4 epochs exist.
        let filtered: Vec<&BaselineEpoch> = if self.epochs.len() >= MIN_RETAINED_EPOCHS {
            let kept: Vec<&BaselineEpoch> = self
                .epochs
                .iter()
                .filter(|ep| ep.hr_bpm_60s <= SPIKE_MULTIPLIER * prelim_med)
                .collect();
            if kept.is_empty() {
                self.epochs.iter().collect()
            } else {
                kept
            }
        } else {
            self.epochs.iter().collect()
        };

        let kept_hrs: Vec<f64> = filtered.iter().map(|ep| ep.hr_bpm_60s).collect();
        let kept_hrvs: Vec<f64> = filtered.iter().filter_map(|ep| ep.ln_rmssd_60s).collect();

        self.mu_hr = quantile(&kept_hrs, 0.5);
        self.calm_anchor_hr = quantile(&kept_hrs, 0.25);
        // Median of detrended local 120 s MAD values prevents transient step-edge MAD spikes
        // from inflating baseline sigma_hr.
        let kept_mads: Vec<f64> = filtered.iter().map(|ep| ep.local_mad_120s).collect();
        let median_mad = quantile(&kept_mads, 0.5).unwrap_or(SIGMA_MIN_BPM);
        self.sigma_hr = median_mad.max(SIGMA_MIN_BPM);
        if !kept_hrvs.is_empty() {
            self.mu_ln_rmssd = quantile(&kept_hrvs, 0.5);
        }
    }
}
