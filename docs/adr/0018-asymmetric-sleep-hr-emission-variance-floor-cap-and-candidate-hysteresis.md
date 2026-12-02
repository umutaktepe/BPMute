---
status: accepted
---

# Asymmetric Sleep HR Emission, Variance Floor Cap, Deep-Band Baseline Guard, and Candidate Reset Hysteresis

BPMute refines ADR-0004, ADR-0005, and ADR-0015 to eliminate nocturnal sleep-onset blind spots on wrist-PPG Wearables while preserving specificity-first wake rejection: (1) `HmmFilter` removes the Student-$t$ left-tail penalty on `SleepNREM` when `z_HR < expected_z_sleep` and widens the `SleepNREM` `R_var` emission scale (`μ = 0.40`, `σ` widened from `0.14` to `0.24`, locked against Monte Carlo specificity/recall gates and real `Monitoring Session` replay) so natural nocturnal HR oscillations (`R_var ≈ 0.7–1.2`) cannot mathematically veto `-3σ` to `-5σ` HR drops; (2) per-Wearable `hr_var_floor` is capped to `[0.05, 0.40]` so firmware-smoothing floors never push quiet sleep `Epochs` above the `SleepNREM` `R_var` center, accompanied by bumping `CALIBRATION_ALGORITHM_VERSION` from `1` to `2` and automatic recompute-and-persist on version mismatch in `LedgerStore`; (3) `QuietWakeBaseline::update_post_warmup` adds a dual-layer deep-band guard on flat/positive slopes (`hr_slope_4m >= -0.15`) outside post-activity recovery, blocking absorption when `z_HR < -2.5` or when `Calibration Maturity` is `Learning`/`Calibrated` (non-`Anomalous Session`) and HR falls within the personal `mu_sleep` band; and (4) `Candidate` state requires `2` consecutive `Epochs` (`30 s`) with `P(SleepNREM) < reset_threshold` (`0.50`) before resetting to `Monitoring`, pausing confirmation dwell accumulation (`+0 s`) on the first sub-threshold `Epoch` while preserving immediate cancellation on desktop activity.

## Considered Options

- **Global `R_var` down-weighting (`0.5×`) or one-sided arousal-only `R_var` veto:** Halving the `R_var` log-likelihood weight or making `R_var` purely a high-variance veto reduces or removes `R_var`'s secondary contribution to distinguishing `QuietWake` from `SleepNREM` on small HR drops and delayed onset by ~7 minutes on real-session replay.
- **Shifting `SleepNREM` `R_var` `μ` per Wearable or removing `hr_var_floor` calibration entirely:** Raising `SleepNREM` `R_var` `μ` to match a Wearable's median sleeping `R_var` (`~0.70`) collapses separation against `QuietWake` (`μ = 0.85`), while dropping `hr_var_floor` discards ADR-0005's flatline/firmware-smoothing floor isolation across Wearables.
- **Tighter flat-slope `Quiet-Wake Baseline` guard (`z_HR < -1.8`) or leaving `baseline.rs` unchanged:** Blocking flat-slope updates at `z_HR < -1.8` prevented legitimate calm-wake re-anchoring (`78 → 73 bpm`) and triggered a false positive during quiet waking rest in real-session replay, whereas leaving `update_post_warmup` unchanged leaves ADR-0015's flat-slope sleep-absorption hole open whenever `P(SleepNREM) < 0.30`.
- **Keeping single-epoch `Candidate` reset or advancing dwell during a sub-threshold `Epoch`:** Single-epoch reset aborts 285 s `Candidate` runs 15 seconds short of confirmation on a single noisy `Epoch`, while advancing dwell on a sub-threshold `Epoch` could confirm sleep during deteriorating wakefulness; pausing dwell (`+0 s`) on the first dip matches `Confirmed`'s 2-epoch `Grace Period` arousal tolerance without rushing confirmation.

## Consequences

- Existing SQLite schemas and `GLOSSARY.md` remain unchanged (no database schema migration or new domain terms required).
- Existing calibration ledgers automatically upgrade from `algorithm_version = 1` to `2` on read/load in `LedgerStore`, recomputing `calibration_state` and clamping drifted `wearables.hr_var_floor` values (e.g., `0.47 → 0.40`).
- `Quiet-Wake Baseline` preserves calm-wake re-anchoring during pre-sleep rest (`Pre-Candidate Baseline` stays accurate) while remaining immune to slow horizontal HR drift into sleep.
- Finalized constants locked against `tests/monte_carlo.rs` specificity/recall/latency gates and real `Monitoring Session` replay: `SleepNREM` `R_var` `σ = 0.24` (`μ = 0.40`) and calibrated `mu_sleep` band margin `+2.0 bpm` (capped below `calibrated_wake_hr - 2.0 * sigma_hr`).
