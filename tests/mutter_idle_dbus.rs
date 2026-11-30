mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bpmute::idle::SystemIdleProbe;
use bpmute::idle::traits::{IdleBackendKind, IdleProbe};
use bpmute::paths::MapEnv;
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use zbus::interface;

const MUTTER_PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";

struct MockMutterState {
    next_watch_id: AtomicU32,
    armed_tx: watch::Sender<u32>,
    removed_tx: watch::Sender<u32>,
}

impl MockMutterState {
    fn new() -> Arc<Self> {
        let (armed_tx, _) = watch::channel(0_u32);
        let (removed_tx, _) = watch::channel(0_u32);
        Arc::new(Self {
            next_watch_id: AtomicU32::new(0),
            armed_tx,
            removed_tx,
        })
    }
}

struct MockMutterIdleMonitor {
    state: Arc<MockMutterState>,
}

#[interface(name = "org.gnome.Mutter.IdleMonitor")]
impl MockMutterIdleMonitor {
    async fn get_idletime(&self) -> u64 {
        300_000
    }

    async fn add_user_active_watch(&self) -> u32 {
        let id = self.state.next_watch_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.armed_tx.send_replace(id);
        id
    }

    async fn remove_watch(&self, id: u32) {
        self.state.removed_tx.send_replace(id);
    }

    #[zbus(signal)]
    async fn watch_fired(
        ctxt: &zbus::object_server::SignalContext<'_>,
        id: u32,
    ) -> zbus::Result<()>;
}

async fn wait_for_armed_watch(state: &MockMutterState, target_id: u32) {
    let mut rx = state.armed_tx.subscribe();
    tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|&id| id >= target_id))
        .await
        .expect("timed out waiting for AddUserActiveWatch")
        .expect("armed watch channel closed");
}

async fn wait_for_removed_watch(state: &MockMutterState, target_id: u32) {
    let mut rx = state.removed_tx.subscribe();
    tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|&id| id >= target_id))
        .await
        .expect("timed out waiting for RemoveWatch")
        .expect("removed watch channel closed");
}

async fn recv_activity_bounded(rx: &mut mpsc::Receiver<()>) -> Option<()> {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for Mutter activity")
}

async fn emit_watch_fired(conn: &zbus::Connection, watch_id: u32) {
    let iface_ref = conn
        .object_server()
        .interface::<_, MockMutterIdleMonitor>(MUTTER_PATH)
        .await
        .expect("mock Mutter interface must exist");
    MockMutterIdleMonitor::watch_fired(iface_ref.signal_context(), watch_id)
        .await
        .expect("emit WatchFired signal");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_gnome_mutter_continuous_subscribe_rearms_across_cycles_and_removes_on_drop() {
    let temp = TempDir::new().unwrap();
    let (_bus_guard, bus_addr) = common::dbus::spawn_private_session_dbus(&temp);

    let state = MockMutterState::new();
    let conn = zbus::connection::Builder::address(bus_addr.as_str())
        .unwrap()
        .name("org.gnome.Mutter.IdleMonitor")
        .unwrap()
        .serve_at(
            MUTTER_PATH,
            MockMutterIdleMonitor {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let env = Arc::new(MapEnv::new().with("DBUS_SESSION_BUS_ADDRESS", &bus_addr));
    let probe = SystemIdleProbe::new(env);
    assert_eq!(probe.resolve_backend().await, IdleBackendKind::GnomeMutter);

    let mut rx = probe.subscribe_activity().await.unwrap();
    wait_for_armed_watch(&state, 1).await;

    // Cycle 1: WatchFired(1) -> delivers () and re-arms watch 2
    emit_watch_fired(&conn, 1).await;
    assert_eq!(recv_activity_bounded(&mut rx).await, Some(()));
    wait_for_armed_watch(&state, 2).await;

    // Cycle 2: WatchFired(2) -> delivers () and re-arms watch 3
    emit_watch_fired(&conn, 2).await;
    assert_eq!(recv_activity_bounded(&mut rx).await, Some(()));
    wait_for_armed_watch(&state, 3).await;

    // Dropping the subscription cleans up the pending watch via RemoveWatch(3)
    drop(rx);
    wait_for_removed_watch(&state, 3).await;
}
