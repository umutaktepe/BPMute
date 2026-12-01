---
status: accepted
---

# Live Desktop Activity Streaming, 15-Minute Rapid Wake Window, and Manual Post-Trigger Recovery

BPMute refines ADR-0004, ADR-0006, and ADR-0015 by wiring debounced live desktop user activity from `IdleProbe` into `MonitoringContext` (`EngineEvent::DesktopActivity`) across `Monitoring`, `Candidate`, and `Sleeping`; extending the `Rapid Wake Window` from `5 min` to a fixed `15 min` (`900 s`) for both desktop input and MPRIS playback resumption (reverting `Sleeping` to `Monitoring` via `PostTriggerRapidWake` with false-positive cooldown); preserving `DesktopWakeRebound` → `Standby` closure strictly after the `Rapid Wake Window` expires when paired with physiological wake rebound; and exposing both explicit `I'm Awake` (false-positive) and `Snooze` (zero-penalty) recovery actions in TUI and CLI while in `Sleeping`.

## Considered Options

- **Keeping `EngineEvent::DesktopActivity` replay-only and relying solely on the 5-minute watch and 20-minute `SustainedWakefulness`:** Leaves desktop users stuck in `Sleeping` after 5 minutes despite active mouse or keyboard input, requiring either 20 minutes of elevated heart rate or Wearable removal to recover.
- **Allowing MPRIS media resumption to revert `Sleeping` to `Monitoring` indefinitely throughout the entire session:** Risks false-positive calibration corruption and unwanted re-monitoring if the user resumes media in the same browser or player the next morning after genuine overnight sleep.
- **Exposing only a single false-positive `I'm Awake` action in `Sleeping` without `Snooze`:** Forces sleepy users who intentionally want to keep listening to either accept a false-positive calibration penalty or remain stuck in `Sleeping`, breaking consistency with the `Cancel` vs. `Snooze` distinction in `GLOSSARY.md` and ADR-0006.
- **Live `DesktopActivity` + fixed 15-minute `Rapid Wake Window` + dual `I'm Awake (FP)` and `Snooze` manual recovery (chosen):** Gives immediate desktop responsiveness across all active states, handles eyes-closed false triggers within 15 minutes cleanly, protects morning sleep sessions from late media-resume corruption, and keeps post-trigger recovery controls consistent with Grace Period semantics.

## Consequences

- Live `DesktopActivity` unfreezes `Quiet-Wake Baseline` in `Monitoring`, immediately cancels false `Candidate` dwell on desktop input, and drives post-window `DesktopWakeRebound` → `Standby` once the `Rapid Wake Window` has elapsed.
- Within the `15 min` `Rapid Wake Window` (when `power_action = "none"`), desktop input or MPRIS resumption emits `PostTriggerRapidWake`, clearing sleeping accumulators, applying the false-positive cooldown, and returning to `Monitoring`.
- Manual `I'm Awake (FP)` and `Snooze` commands in `Sleeping` clear sleeping accumulators and return to `Monitoring` (applying the false-positive cooldown vs. `snooze_duration_min` suppression respectively), preserving the 1:1 `Monitoring Session` to sleep-onset invariant.
