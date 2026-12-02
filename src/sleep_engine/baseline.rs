//! Adaptive `Quiet-Wake Baseline` tracker with spike exclusion and freeze hysteresis.

use std::collections::VecDeque;

use crate::sleep_engine::ppg::{RawEpochMetrics, SIGMA_MIN_BPM, quantile};
use crate::sleep_engine::types::{CalibrationMaturity, CalibrationPriors};

const MAX_BASELINE_EPOCHS: usize = 72; // 18 min at 15 s cadence
const MAX_BASELINE_AGE_MS: i64 = 900_000; // 15 min trailing calm-wake window
const WARMUP_RECOVERY_AGE_MS: i64 = 120_000; // 2 min trailing window during steep post-workout recovery
const WARMUP_RECOVERY_SLOPE_THRESHOLD: f64 = -0.75; // bpm/min
const MIN_RETAINED_EPOCHS: usize = 4;
const SPIKE_MULTIPLIER: f64 = 1.15; // Exclude > +15% ActiveWake spikes
const MAX_REANCHOR_NEG_SLOPE: f64 = -0.15; // bpm/min: block N1 deceleration descent
const MAX_REANCHOR_POS_SLOPE: f64 = 0.75; // bpm/min: exclude rising edges of ActiveWake spikes
const FLAT_REANCHOR_DEEP_DROP_SIGMA: f64 = 2.5; // z_HR < -2.5 guard on flat/positive slopes
const SLEEP_BAND_MARGIN_BPM: f64 = 2.0; // calibrated mu_sleep band margin on flat/positive slopes
const WARMUP_RECOVERY_MIN_EPOCHS: u32 = 2; // require >= 30 s steep recovery in Warmup
const CALM_RECOVERY_CLEAR_EPOCHS: u32 = 8; // 2 min calm non-descending wake ends post-activity recovery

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
    sigma_hr: f64,
    mu_ln_rmssd: Option<f64>,
    frozen: bool,
    warmup_recovery_streak: u32,
    calm_recovery_clear_streak: u32,
    post_activity_recovery_active: bool,
    candidate_seen: bool,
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
            sigma_hr: SIGMA_MIN_BPM,
            mu_ln_rmssd: None,
            frozen: false,
            warmup_recovery_streak: 0,
            calm_recovery_clear_streak: 0,
            post_activity_recovery_active: false,
            candidate_seen: false,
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

    /// Marks that the session crossed into `Candidate`, freezing adaptation and locking out
    /// destructive post-activity recovery purges across any subsequent `Candidate` reset.
    pub fn on_candidate_entered(&mut self) {
        self.frozen = true;
        self.candidate_seen = true;
        self.post_activity_recovery_active = false;
    }

    /// Unfreezes and trims stale pre-cancel `Epochs` so baseline re-anchors during cooldown.
    pub fn on_cancel_cooldown_start(
        &mut self,
        ts_ms: i64,
        recent_hr: Option<f64>,
        recent_mad: Option<f64>,
        recent_ln_rmssd: Option<f64>,
    ) {
        self.frozen = false;
        self.post_activity_recovery_active = false;
        self.candidate_seen = false;
        self.warmup_recovery_streak = 0;
        self.calm_recovery_clear_streak = 0;
        self.epochs.clear();
        if let Some(hr) = recent_hr {
            self.push_epoch(
                ts_ms,
                BaselineEpoch {
                    ts_ms,
                    hr_bpm_60s: hr,
                    local_mad_120s: recent_mad.unwrap_or(SIGMA_MIN_BPM),
                    ln_rmssd_60s: recent_ln_rmssd,
                },
            );
            self.recompute();
        } else {
            self.mu_hr = None;
            self.sigma_hr = SIGMA_MIN_BPM;
            self.mu_ln_rmssd = None;
        }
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
        p_sleep: f64,
        in_candidate_or_later: bool,
        priors: &CalibrationPriors,
        anomalous: bool,
    ) {
        if in_candidate_or_later || p_sleep >= 0.30 {
            self.frozen = true;
            self.post_activity_recovery_active = false;
            return;
        }

        let Some(local_var_ratio) = self.local_var_ratio_if_calm(raw) else {
            return;
        };

        let calibrated_wake_hr = priors.wake_median.or(priors.mu_wake);
        if raw.hr_slope_4m < MAX_REANCHOR_NEG_SLOPE {
            self.calm_recovery_clear_streak = 0;
            if self.candidate_seen {
                return;
            }
            let below_current_baseline = self.mu_hr.is_none_or(|mu| raw.hr_bpm_60s <= mu);
            if !below_current_baseline || local_var_ratio < 0.80 {
                return;
            }
            let in_calibrated_wake_or_sleep_band =
                calibrated_wake_hr.is_some_and(|wake_hr| raw.hr_bpm_60s <= wake_hr);
            if in_calibrated_wake_or_sleep_band {
                self.post_activity_recovery_active = false;
            }

            if self.post_activity_recovery_active && !in_calibrated_wake_or_sleep_band {
                // Waking post-activity recovery: purge only stale elevated epochs above current calm HR,
                // preserving any older low-HR quiet-wake baseline history.
                self.evict_elevated_above(raw.hr_bpm_60s);
            } else {
                // Outside elevated post-activity recovery, never purge calm waking history; only
                // allow unbiased calm-wake recording within normal waking oscillation around mu_hr.
                let within_wake_band = self
                    .mu_hr
                    .is_some_and(|mu| raw.hr_bpm_60s >= mu - 2.0 * self.sigma_hr());
                if !within_wake_band {
                    return;
                }
            }
        } else if self.post_activity_recovery_active {
            self.advance_calm_recovery_clear();
        } else if self.should_block_flat_reanchor(
            raw.hr_bpm_60s,
            priors,
            calibrated_wake_hr,
            anomalous,
        ) {
            return;
        }

        self.try_record_epoch(raw);
    }

    fn should_block_flat_reanchor(
        &self,
        hr_bpm_60s: f64,
        priors: &CalibrationPriors,
        calibrated_wake_hr: Option<f64>,
        anomalous: bool,
    ) -> bool {
        let sigma = self.sigma_hr();
        if self
            .mu_hr
            .is_some_and(|mu| hr_bpm_60s < mu - FLAT_REANCHOR_DEEP_DROP_SIGMA * sigma)
        {
            return true;
        }
        if anomalous
            || !matches!(
                priors.maturity,
                CalibrationMaturity::Learning | CalibrationMaturity::Calibrated
            )
        {
            return false;
        }
        let Some(mu_sleep) = priors.mu_sleep else {
            return false;
        };
        let raw_ceiling = mu_sleep + SLEEP_BAND_MARGIN_BPM;
        let sleep_band_ceiling = match calibrated_wake_hr {
            Some(wake_hr) => raw_ceiling.min(wake_hr - 2.0 * sigma),
            None => raw_ceiling,
        };
        hr_bpm_60s <= sleep_band_ceiling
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
        self.frozen = false;
        if raw.accumulators_frozen {
            return None;
        }
        let local_var_ratio = raw.local_mad_120s / self.sigma_hr();
        // Exclude rising edges and step-edge MAD bursts of transient ActiveWake spikes.
        if raw.hr_slope_4m > MAX_REANCHOR_POS_SLOPE || local_var_ratio > 1.80 {
            return None;
        }
        Some(local_var_ratio)
    }

    fn evict_elevated_above(&mut self, hr_bpm_60s: f64) {
        let upper_bound = hr_bpm_60s + 1.5 * self.sigma_hr();
        self.epochs.retain(|ep| ep.hr_bpm_60s <= upper_bound);
    }

    fn advance_calm_recovery_clear(&mut self) {
        self.calm_recovery_clear_streak = self.calm_recovery_clear_streak.saturating_add(1);
        if self.calm_recovery_clear_streak >= CALM_RECOVERY_CLEAR_EPOCHS {
            self.post_activity_recovery_active = false;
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
