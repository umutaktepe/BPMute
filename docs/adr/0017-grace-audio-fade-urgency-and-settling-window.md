---
status: accepted
---

# Opt-In Grace Audio Fade, Configurable Grace Notification Urgency, and Session Settling Window

BPMute refines ADR-0001, ADR-0004, ADR-0006, and ADR-0011 for eyes-closed and fullscreen media listening by introducing: (1) an opt-in `Grace Audio Fade` (`actions.grace_fade_audio`, default `false`) that gradually attenuates `@DEFAULT_AUDIO_SINK@` via optional `wpctl` with `pactl` fallback across the `Grace Period` (capped at the final `60 s`) when `pause_media = true` and media is actively playing, immediately restoring original volume on `Activity Hold`, cancellation, `Snooze`, arousal/signal-loss abort, or immediately after `Pause()` execution (strictly disabled during `dry_run` / `test-trigger`); (2) configurable `notifications.grace_urgency` (`auto` | `normal` | `critical`, default `auto`) so `Grace Period` notices can optionally bypass fullscreen Do Not Disturb; and (3) an optional `Settling Window` (`detection.settling_window_min`, `0..=60`, default `0`, measured from session start and controllable via TUI/CLI start, extend, and skip) that suppresses `Candidate` entry while keeping `Quiet-Wake Baseline` unfrozen for calm reclining adaptation and resetting `HmmFilter` to waking priors upon completion.

## Considered Options

- **Linking `libpipewire` / `libpulse` C libraries or relying solely on MPRIS `Volume`:** Linking system audio C libraries breaks ADR-0001's static `musl` zero-`.so` portability guarantee, while browser MPRIS `Volume` properties are frequently read-only or unsupported for live streams.
- **Enabling `Grace Audio Fade` or `Urgency::Critical` by default, or previewing live volume attenuation during `test-trigger`:** Surprises existing users with unrequested system volume changes or fullscreen Do Not Disturb interruptions, and breaks `dry_run` / `test-trigger` side-effect-free semantics.
- **Reusing `bpmute pause` for bedtime settling or adding a new `DetectorState::Settling` enum variant:** `bpmute pause` only suppresses actions while still allowing silent transitions into `Sleeping`, and adding a new `DetectorState` breaks SQLite, IPC, and replay schema compatibility.
- **Measuring `Settling Window` after `Warmup` rather than from session start:** Pushes the effective ready time beyond the user's configured bedtime duration (`Warmup + Settling Window`) instead of matching elapsed bedtime delay (`session_start + settling_window_min`).
- **Opt-in `wpctl`/`pactl` default-sink `Grace Audio Fade` + `auto`-default `grace_urgency` + session-start `Settling Window` tracked inside `Monitoring` (chosen):** Preserves static `musl` portability and backward-compatible defaults while giving eyes-closed and fullscreen listeners audible warnings, optional fullscreen notifications, and accurate reclining-wake baseline adaptation.

## Consequences

- Preserves ADR-0001 static `musl` portability: `wpctl`/`pactl` are optional runtime subprocesses with graceful no-op fallback if unavailable, already muted, or at `<= 5%` volume, plus manual-override detection so user volume adjustments during fade are not overwritten on restore.
- Entering `Activity Hold` immediately restores volume, giving eyes-closed listeners instant auditory confirmation that their movement cancelled the countdown.
- `SleepEngine` tracks `settling_until_ms` within `Monitoring` without altering persisted `DetectorState` schemas, preserves `Warmup` incomplete-session discard behavior, accepts calm reclining epochs into `Quiet-Wake Baseline` during settling (retaining spike exclusion), and resets `HmmFilter` to waking priors when the `Settling Window` ends or is skipped.
