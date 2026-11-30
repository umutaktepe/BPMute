use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc};

use crate::config::PowerAction;

use super::traits::{
    ActionError, ActionExecutor, BoxFuture, CommandOutput, GraceNoticeSpec, GracePhase,
    NotificationEvent, Notifier, PowerActionResult, SinkVolume, is_player_ignored,
};

struct FakeActionExecutorInner {
    available_players: Vec<String>,
    playing_players: Vec<String>,
    events: Vec<String>,
    command_override: Option<Result<CommandOutput, ActionError>>,
    power_action_override: Option<Result<PowerActionResult, ActionError>>,
    lock_screen_error: Option<String>,
    resume_tx: broadcast::Sender<()>,
    power_action_tx: Option<mpsc::UnboundedSender<PowerAction>>,
    sink_volume: Option<SinkVolume>,
}

#[derive(Clone)]
pub struct FakeActionExecutor {
    inner: Arc<Mutex<FakeActionExecutorInner>>,
}

impl Default for FakeActionExecutor {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(16);
        Self {
            inner: Arc::new(Mutex::new(FakeActionExecutorInner {
                available_players: Vec::new(),
                playing_players: Vec::new(),
                events: Vec::new(),
                command_override: None,
                power_action_override: None,
                lock_screen_error: None,
                resume_tx: tx,
                power_action_tx: None,
                sink_volume: None,
            })),
        }
    }
}

impl FakeActionExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger_mpris_resume(&self) {
        let guard = self.inner.lock().expect("mutex poisoned");
        let _ = guard.resume_tx.send(());
    }

    pub fn set_available_players(&self, players: &[&str]) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.available_players = players.iter().map(|s| s.to_string()).collect();
    }

    pub fn set_playing_players(&self, players: &[&str]) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.playing_players = players.iter().map(|s| s.to_string()).collect();
    }

    pub fn set_command_override(&self, res: Result<CommandOutput, ActionError>) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.command_override = Some(res);
    }

    pub fn set_power_action_override(&self, res: Result<PowerActionResult, ActionError>) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.power_action_override = Some(res);
    }

    pub fn subscribe_power_actions(&self) -> mpsc::UnboundedReceiver<PowerAction> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.power_action_tx = Some(tx);
        rx
    }

    pub fn set_lock_screen_error(&self, err: Option<String>) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.lock_screen_error = err;
    }

    pub fn events(&self) -> Vec<String> {
        let guard = self.inner.lock().expect("mutex poisoned");
        guard.events.clone()
    }

    pub fn clear_events(&self) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.events.clear();
    }

    pub fn set_sink_volume(&self, vol: Option<SinkVolume>) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.sink_volume = vol;
    }

    pub fn sink_volume(&self) -> Option<SinkVolume> {
        let guard = self.inner.lock().expect("mutex poisoned");
        guard.sink_volume
    }
}

impl ActionExecutor for FakeActionExecutor {
    fn pause_mpris_players<'a>(
        &'a self,
        ignore_players: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<String>, ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            let mut paused = Vec::new();
            for p in &guard.playing_players {
                if !is_player_ignored(p, ignore_players) {
                    paused.push(p.clone());
                }
            }
            guard
                .events
                .push(format!("pause_mpris:[{}]", paused.join(", ")));
            Ok(paused)
        })
    }

    fn has_playing_players<'a>(
        &'a self,
        ignore_players: &'a [String],
    ) -> BoxFuture<'a, Result<bool, ActionError>> {
        Box::pin(async move {
            let count = self.count_playing_players(ignore_players).await?;
            Ok(count > 0)
        })
    }

    fn count_playing_players<'a>(
        &'a self,
        ignore_players: &'a [String],
    ) -> BoxFuture<'a, Result<usize, ActionError>> {
        Box::pin(async move {
            let guard = self.inner.lock().expect("mutex poisoned");
            let count = guard
                .playing_players
                .iter()
                .filter(|p| !is_player_ignored(p, ignore_players))
                .count();
            Ok(count)
        })
    }

    fn run_custom_command<'a>(
        &'a self,
        command: &'a [String],
        _env: &'a [(&'a str, &'a str)],
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<CommandOutput, ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            let cmd_str = command.join(" ");
            guard.events.push(format!("custom_command:{cmd_str}"));
            if let Some(res) = guard.command_override.clone() {
                res
            } else {
                Ok(CommandOutput {
                    exit_code: Some(0),
                    success: true,
                    stdout_truncated: String::new(),
                    stderr_truncated: String::new(),
                })
            }
        })
    }

    fn lock_screen<'a>(&'a self) -> BoxFuture<'a, Result<(), ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            guard.events.push("lock_screen".to_string());
            if let Some(ref err) = guard.lock_screen_error {
                Err(ActionError::LockScreen(err.clone()))
            } else {
                Ok(())
            }
        })
    }

    fn execute_power_action<'a>(
        &'a self,
        action: PowerAction,
    ) -> BoxFuture<'a, Result<PowerActionResult, ActionError>> {
        Box::pin(async move {
            let (res, notify_tx) = {
                let mut guard = self.inner.lock().expect("mutex poisoned");
                guard.events.push(format!("power_action:{action}"));
                let res = if let Some(res) = guard.power_action_override.clone() {
                    res
                } else {
                    Ok(PowerActionResult::Executed)
                };
                (res, guard.power_action_tx.clone())
            };
            if let Some(tx) = notify_tx {
                let _ = tx.send(action);
                // Yield once to mirror an async D-Bus logind roundtrip while listeners react.
                tokio::task::yield_now().await;
            }
            res
        })
    }

    fn watch_mpris_resume<'a>(&'a self, _paused_players: &'a [String]) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let mut rx = {
                let mut guard = self.inner.lock().expect("mutex poisoned");
                guard.events.push("watch_mpris_resume".to_string());
                guard.resume_tx.subscribe()
            };
            tokio::select! {
                biased;
                res = rx.recv() => matches!(res, Ok(()) | Err(broadcast::error::RecvError::Lagged(_))),
                _ = tokio::time::sleep(Duration::from_secs(900)) => false,
            }
        })
    }

    fn get_default_sink_volume(&self) -> BoxFuture<'_, Option<SinkVolume>> {
        Box::pin(async move {
            let guard = self.inner.lock().expect("mutex poisoned");
            guard.sink_volume
        })
    }

    fn set_default_sink_volume(&self, level: f64) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            if let Some(ref mut vol) = guard.sink_volume {
                let clamped = level.max(0.0);
                vol.level = clamped;
                guard.events.push(format!("set_sink_volume:{clamped:.3}"));
                true
            } else {
                false
            }
        })
    }
}

#[derive(Default)]
struct FakeNotifierInner {
    events: Vec<String>,
    next_id: u32,
    active_notice_id: Option<u32>,
}

pub struct FakeNotifier {
    inner: Arc<Mutex<FakeNotifierInner>>,
    action_tx: mpsc::Sender<NotificationEvent>,
    action_rx: Mutex<Option<mpsc::Receiver<NotificationEvent>>>,
}

impl Default for FakeNotifier {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(32);
        Self {
            inner: Arc::new(Mutex::new(FakeNotifierInner {
                events: Vec::new(),
                next_id: 1,
                active_notice_id: None,
            })),
            action_tx: tx,
            action_rx: Mutex::new(Some(rx)),
        }
    }
}

impl FakeNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<String> {
        let guard = self.inner.lock().expect("mutex poisoned");
        guard.events.clone()
    }

    pub fn clear_events(&self) {
        let mut guard = self.inner.lock().expect("mutex poisoned");
        guard.events.clear();
    }

    pub fn active_notice_id(&self) -> Option<u32> {
        let guard = self.inner.lock().expect("mutex poisoned");
        guard.active_notice_id
    }

    pub fn emit_action(&self, id: u32, action_key: &str) {
        let _ = self.action_tx.try_send(NotificationEvent::ActionInvoked {
            id,
            action_key: action_key.to_string(),
        });
    }

    pub fn emit_closed(&self, id: u32, reason: u32) {
        let _ = self
            .action_tx
            .try_send(NotificationEvent::NotificationClosed { id, reason });
    }
}

impl Notifier for FakeNotifier {
    fn show_grace_notice<'a>(
        &'a self,
        replaces_id: u32,
        spec: GraceNoticeSpec,
    ) -> BoxFuture<'a, Result<u32, ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            let id = if replaces_id != 0 {
                replaces_id
            } else {
                let id = guard.next_id;
                guard.next_id = guard.next_id.saturating_add(1);
                id
            };
            guard.active_notice_id = Some(id);
            let phase_tag = match spec.phase {
                GracePhase::Countdown => "countdown",
                GracePhase::ActivityHold => "activity_hold",
            };
            guard.events.push(format!(
                "grace_notice: id={id}, rem={}/{}, urg={:?}, dry={}, phase={phase_tag}",
                spec.remaining_sec, spec.total_sec, spec.urgency, spec.dry_run
            ));
            Ok(id)
        })
    }

    fn close_notice<'a>(&'a self, id: u32) -> BoxFuture<'a, Result<(), ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            if guard.active_notice_id == Some(id) {
                guard.active_notice_id = None;
            }
            guard.events.push(format!("close_notice:{id}"));
            Ok(())
        })
    }

    fn show_warning<'a>(
        &'a self,
        summary: &'a str,
        body: &'a str,
        transient: bool,
    ) -> BoxFuture<'a, Result<u32, ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            let id = guard.next_id;
            guard.next_id = guard.next_id.saturating_add(1);
            guard.events.push(format!(
                "warning_notice: id={id}, sum={summary}, body={body}, transient={transient}"
            ));
            Ok(id)
        })
    }

    fn show_info<'a>(
        &'a self,
        summary: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<u32, ActionError>> {
        Box::pin(async move {
            let mut guard = self.inner.lock().expect("mutex poisoned");
            let id = guard.next_id;
            guard.next_id = guard.next_id.saturating_add(1);
            guard
                .events
                .push(format!("info_notice: id={id}, sum={summary}, body={body}"));
            Ok(id)
        })
    }

    fn subscribe_actions(&self) -> mpsc::Receiver<NotificationEvent> {
        let mut guard = self.action_rx.lock().expect("mutex poisoned");
        guard.take().unwrap_or_else(|| mpsc::channel(1).1)
    }
}
