use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use tokio::process::Command;

use crate::paths::{EnvSource, resolve_program_in_env};

use super::traits::SinkVolume;

const AUDIO_PROPAGATED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "PULSE_SERVER",
    "PULSE_COOKIE",
    "PIPEWIRE_RUNTIME_DIR",
    "PIPEWIRE_REMOTE",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioBackend {
    Wpctl,
    Pactl,
}

impl AudioBackend {
    fn other(self) -> Self {
        match self {
            Self::Wpctl => Self::Pactl,
            Self::Pactl => Self::Wpctl,
        }
    }
}

/// Reads default sink volume using `wpctl` (`@DEFAULT_AUDIO_SINK@`) with `pactl` (`@DEFAULT_SINK@`) fallback.
pub(crate) async fn read_default_sink_volume(
    env: &dyn EnvSource,
    timeout: Duration,
    preferred: &Mutex<Option<AudioBackend>>,
) -> Option<SinkVolume> {
    let order = backend_order(preferred);
    for backend in order {
        let res = match backend {
            AudioBackend::Wpctl => read_wpctl_volume(env, timeout).await,
            AudioBackend::Pactl => read_pactl_volume(env, timeout).await,
        };
        if let Some(vol) = res {
            *preferred.lock().expect("audio backend mutex poisoned") = Some(backend);
            return Some(vol);
        }
    }
    *preferred.lock().expect("audio backend mutex poisoned") = None;
    None
}

/// Writes default sink volume using `wpctl` (`@DEFAULT_AUDIO_SINK@`) with `pactl` (`@DEFAULT_SINK@`) fallback.
pub(crate) async fn write_default_sink_volume(
    level: f64,
    env: &dyn EnvSource,
    timeout: Duration,
    preferred: &Mutex<Option<AudioBackend>>,
) -> bool {
    let clamped = if level.is_finite() {
        level.max(0.0)
    } else {
        return false;
    };
    let order = backend_order(preferred);
    for backend in order {
        let ok = match backend {
            AudioBackend::Wpctl => write_wpctl_volume(clamped, env, timeout).await,
            AudioBackend::Pactl => write_pactl_volume(clamped, env, timeout).await,
        };
        if ok {
            *preferred.lock().expect("audio backend mutex poisoned") = Some(backend);
            return true;
        }
    }
    *preferred.lock().expect("audio backend mutex poisoned") = None;
    false
}

fn backend_order(preferred: &Mutex<Option<AudioBackend>>) -> [AudioBackend; 2] {
    let cached = *preferred.lock().expect("audio backend mutex poisoned");
    match cached {
        Some(first) => [first, first.other()],
        None => [AudioBackend::Wpctl, AudioBackend::Pactl],
    }
}

async fn read_wpctl_volume(env: &dyn EnvSource, timeout: Duration) -> Option<SinkVolume> {
    let out = run_audio_cmd(
        "wpctl",
        &["get-volume", "@DEFAULT_AUDIO_SINK@"],
        env,
        timeout,
    )
    .await?;
    parse_wpctl_volume(&out)
}

async fn write_wpctl_volume(level: f64, env: &dyn EnvSource, timeout: Duration) -> bool {
    let arg = format!("{level:.2}");
    run_audio_cmd(
        "wpctl",
        &["set-volume", "@DEFAULT_AUDIO_SINK@", &arg],
        env,
        timeout,
    )
    .await
    .is_some()
}

async fn read_pactl_volume(env: &dyn EnvSource, timeout: Duration) -> Option<SinkVolume> {
    let vol_out = run_audio_cmd(
        "pactl",
        &["get-sink-volume", "@DEFAULT_SINK@"],
        env,
        timeout,
    )
    .await?;
    let level = parse_pactl_volume_pct(&vol_out)?;
    let mute_out =
        run_audio_cmd("pactl", &["get-sink-mute", "@DEFAULT_SINK@"], env, timeout).await?;
    let muted = parse_pactl_mute(&mute_out)?;
    Some(SinkVolume { level, muted })
}

async fn write_pactl_volume(level: f64, env: &dyn EnvSource, timeout: Duration) -> bool {
    let pct = (level * 100.0).round() as u32;
    let arg = format!("{pct}%");
    run_audio_cmd(
        "pactl",
        &["set-sink-volume", "@DEFAULT_SINK@", &arg],
        env,
        timeout,
    )
    .await
    .is_some()
}

async fn run_audio_cmd(
    program: &str,
    args: &[&str],
    env: &dyn EnvSource,
    timeout: Duration,
) -> Option<String> {
    let resolved = resolve_program_in_env(program, env)?;
    let mut cmd = Command::new(resolved);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);
    for &key in AUDIO_PROPAGATED_ENV_KEYS {
        if let Some(val) = env.get(key) {
            cmd.env(key, val);
        } else {
            cmd.env_remove(key);
        }
    }
    cmd.env("LC_ALL", "C");

    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        Ok(Ok(out)) => {
            tracing::debug!(
                program,
                code = ?out.status.code(),
                "audio sink command exited with non-zero status"
            );
            None
        }
        Ok(Err(err)) => {
            tracing::debug!(program, error = %err, "audio sink command failed to spawn");
            None
        }
        Err(_) => {
            tracing::debug!(program, ?timeout, "audio sink command timed out");
            None
        }
    }
}

fn parse_wpctl_volume(stdout: &str) -> Option<SinkVolume> {
    let after = stdout.split("Volume:").nth(1)?;
    let level_token = after.split_whitespace().next()?;
    let level: f64 = level_token.parse().ok()?;
    if !level.is_finite() || level < 0.0 {
        return None;
    }
    let muted = stdout.contains("[MUTED]");
    Some(SinkVolume { level, muted })
}

fn parse_pactl_volume_pct(stdout: &str) -> Option<f64> {
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    for token in stdout.split_whitespace() {
        if let Some(pct_str) = token.strip_suffix('%')
            && let Ok(pct) = pct_str.parse::<f64>()
            && pct.is_finite()
            && pct >= 0.0
        {
            sum += pct / 100.0;
            count += 1;
        }
    }
    (count > 0).then(|| sum / count as f64)
}

fn parse_pactl_mute(stdout: &str) -> Option<bool> {
    let after = stdout.split("Mute:").nth(1)?;
    let token = after.split_whitespace().next()?.to_ascii_lowercase();
    match token.as_str() {
        "yes" | "true" | "1" => Some(true),
        "no" | "false" | "0" => Some(false),
        _ => None,
    }
}
