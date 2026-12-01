---
status: accepted
---

# Post-Sleep Standby, Warmup Discard-on-Close, and Overnight Sleep Continuity

BPMute refines ADR-0004 and ADR-0013 so that post-sleep closure (`SustainedWakefulness` or `DesktopWakeRebound`) always transitions the sleep engine into `DetectorState::Standby` regardless of whether `Active Hours` are enabled or currently active, re-arming only upon Wearable disconnection and reconnection or the next `Active Hours` window start; incomplete `Warmup` sessions with zero sleep onset are discarded on closure instead of polluting session history; and overnight sleep continuity is hardened by constraining post-warmup negative-slope baseline purging, preventing steep downward heart-rate recovery slopes from being classified as `ActiveWake`, and raising `SustainedWakefulness` to 20 continuous minutes of verified elevated wakefulness.

## Considered Options

- **Keep immediate post-sleep session auto-open in 24/7 mode (`active_hours_enabled = false`) and rely only on deferred DB inserts:** Still opens phantom daytime sessions whenever a user keeps a Wearable streaming past Warmup after waking up, and hides live `[ACTIVE]` Warmup status in History while risking data loss on daemon crash during Warmup.
- **Auto-rearm from post-sleep `Standby` after a fixed cooldown timer (e.g., 60–90 minutes):** Supports continuous 24/7 straps without `Active Hours`, but still generates unwanted daytime sessions for users who keep wearing a streaming Wearable after waking; continuous 24/7 wearers already have state-gated `Active Hours` (ADR-0013).
- **Add a separate `DetectorState::PostSleepStandby` enum variant and manual re-arm IPC command:** Duplicates `Standby` handling across IPC, CLI, TUI, and replay contracts for a marginal benefit when reconnecting the Wearable stream or starting `Active Hours` already provides a natural re-arm boundary.
- **Leave HMM emissions untouched and only guard the `SustainedWakefulness` counter:** Avoids re-validating HMM behavior, but leaves steep sleep-reentry HR drops (e.g., `75 → 60 bpm`) misclassified as `P(ActiveWake) ≈ 1.0` in stored `Epochs` and TUI charts.
- **Unified post-sleep `Standby` + `Warmup` discard-on-close + 20-minute tightened `SustainedWakefulness` + baseline/HMM continuity hardening (chosen):** Eliminates both mid-night REM/arousal splits and morning 4–8 minute phantom sessions while keeping the state-machine and IPC enum surface minimal and preserving post-workout recovery zero-FP guarantees.

## Consequences

- `SustainedWakefulness` and `DesktopWakeRebound` always close the active `Monitoring Session` and transition directly to `DetectorState::Standby`, whether `Active Hours` are disabled, active, or inactive. Re-arming occurs via Wearable disconnect (`Standby` → `Idle`) followed by reconnection, or via an `Active Hours` window start (`open_session_from_standby`).
- TUI Dashboard and CLI `bpmute status` keep the single `Standby` state and differentiate messaging by context: outside `Active Hours` (`active_hours_enabled = true` and outside the window) renders `[STANDBY - Arms at HH:MM]` and `active_hours_arms_at: HH:MM`; post-sleep `Standby` in 24/7 mode or inside `Active Hours` renders `[STANDBY - Session ended]` and omits `active_hours_arms_at`.
- `SessionSummary` explicitly tracks whether `Warmup` completed (independent of `warmup_mu_hr` fallback values). When a `Monitoring Session` closes before completing `Warmup` with no sleep onset, persistence deletes the active session row on close rather than retaining an empty history record or altering calibration.
- `QuietWakeBaseline::update_post_warmup` restricts destructive high-HR history purging to genuine elevated post-activity recovery so brief `Candidate` resets and N1 sleep descents cannot collapse `Pre-Candidate Baseline` down to sleeping heart rate.
- `HmmFilter` treats steep negative 4-minute heart-rate slopes as recovery/sleep re-entry rather than `ActiveWake` evidence, and `SustainedWakefulness` requires 20 continuous minutes (`1200 s`) where each `Epoch` satisfies `(P(ActiveWake) >= 0.50 && z_HR > 0.5)` or `(P(SleepNREM) < 0.30 && z_HR >= 3.0)` above the sleeping heart-rate band.
