//! SSH local port forwarding (Phase 8: SSH feature enhancements).
//! Listens on a local port and forwards each connection through the SSH session
//! to a remote host:port via direct-tcpip channels.

use log::{error, info};
use russh::client::Handle;
use russh::Disconnect;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tauri::AppHandle;
use tokio::io;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::ssh::Client;
use crate::ssh_auth;
use crate::validation;

/// Active tunnel: local bind and remote target.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TunnelInfo {
    pub id: String,
    pub ssh_host: String,
    pub ssh_port: u16,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

#[derive(Clone)]
pub struct TunnelState {
    /// tunnel_id -> (registration token, cancel_tx to stop the tunnel task, info)
    tunnels: Arc<Mutex<HashMap<String, (u64, mpsc::Sender<()>, TunnelInfo)>>>,
    next_token: Arc<AtomicU64>,
}

impl TunnelState {
    pub fn new() -> Self {
        Self {
            tunnels: Arc::new(Mutex::new(HashMap::new())),
            next_token: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn list(&self) -> Vec<TunnelInfo> {
        let guard = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        guard.values().map(|(_, _, info)| info.clone()).collect()
    }

    fn in_use(&self, id: &str) -> bool {
        self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).contains_key(id)
    }

    /// Registers a tunnel under `id` unless the id is taken, returning a unique token
    /// so the task's cleanup only removes its own registration and never a newer tunnel
    /// that reused `id` after `remove()`.
    fn register(&self, id: &str, cancel_tx: mpsc::Sender<()>, info: TunnelInfo) -> Result<u64, String> {
        let mut guard = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(id) {
            return Err(format!("Tunnel id {} is already in use", id));
        }
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        guard.insert(id.to_string(), (token, cancel_tx, info));
        Ok(token)
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut guard = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, tx, _)) = guard.remove(id) {
            let _ = tx.try_send(());
            true
        } else {
            false
        }
    }

    fn remove_if_token(&self, id: &str, token: u64) {
        let mut guard = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(id).map(|(t, _, _)| *t) == Some(token) {
            guard.remove(id);
        }
    }
}

/// Copy data both ways between a TCP stream and an SSH channel stream.
async fn copy_bidirectional<A, B>(mut a: A, mut b: B) -> std::io::Result<()>
where
    A: io::AsyncRead + io::AsyncWrite + Unpin,
    B: io::AsyncRead + io::AsyncWrite + Unpin,
{
    tokio::io::copy_bidirectional(&mut a, &mut b).await?;
    Ok(())
}

/// How often an idle tunnel checks whether its SSH session is still alive.
const SESSION_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// SSH keepalives, so a dead network path is noticed even when no data flows
/// (russh closes the session after `keepalive_max` unanswered keepalives).
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const KEEPALIVE_MAX: usize = 3;

/// Maximum number of concurrent in-flight direct-tcpip channel opens per tunnel.
const MAX_CONCURRENT_CHANNEL_OPENS: usize = 64;

/// Maximum time to wait for a remote direct-tcpip channel open before shedding the connection.
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Run the tunnel loop: accept local connections and forward each via SSH direct-tcpip.
/// Ends when the user stops the tunnel or the SSH session dies; either way the local
/// port is released and the tunnel leaves the active list. It used to run forever on a
/// dead session, still listed as active, failing every connection (audit RUST-008).
async fn run_tunnel_loop<H: russh::client::Handler + 'static>(
    tunnel_id: String,
    mut cancel_rx: mpsc::Receiver<()>,
    listener: TcpListener,
    handle: Handle<H>,
    remote_host: String,
    remote_port: u16,
) {
    let handle = Arc::new(handle);
    let open_slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CHANNEL_OPENS));
    let mut session_check = tokio::time::interval(SESSION_CHECK_INTERVAL);
    loop {
        tokio::select! {
            _ = cancel_rx.recv() => {
                info!("Tunnel {} stopped by user", tunnel_id);
                break;
            }
            _ = session_check.tick() => {
                if handle.is_closed() {
                    error!("Tunnel {} closed: SSH session ended", tunnel_id);
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(x) => x,
                    Err(e) => {
                        error!("Tunnel {} accept error: {}", tunnel_id, e);
                        continue;
                    }
                };
                if handle.is_closed() {
                    error!("Tunnel {} closed: SSH session ended", tunnel_id);
                    break;
                }
                let Ok(permit) = Arc::clone(&open_slots).try_acquire_owned() else {
                    error!("Tunnel {} too many concurrent channel opens; dropping connection", tunnel_id);
                    continue;
                };
                let originator_addr = peer.ip().to_string();
                let originator_port = peer.port() as u32;
                let handle_clone = Arc::clone(&handle);
                let remote_host_clone = remote_host.clone();
                let tunnel_id_clone = tunnel_id.clone();

                // Open the direct-tcpip channel in a bounded, timed spawned task so a slow or
                // firewalled remote target never stalls the accept loop or exhausts resources.
                tokio::spawn(async move {
                    let channel = match tokio::time::timeout(
                        CHANNEL_OPEN_TIMEOUT,
                        handle_clone.channel_open_direct_tcpip(
                            remote_host_clone,
                            remote_port as u32,
                            originator_addr,
                            originator_port,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(ch)) => ch,
                        Ok(Err(e)) => {
                            error!("Tunnel {} channel_open_direct_tcpip error: {}", tunnel_id_clone, e);
                            return;
                        }
                        Err(_) => {
                            error!("Tunnel {} channel_open_direct_tcpip timed out", tunnel_id_clone);
                            return;
                        }
                    };
                    drop(permit);
                    let ssh_stream = channel.into_stream();
                    if let Err(e) = copy_bidirectional(stream, ssh_stream).await {
                        error!("Tunnel copy_bidirectional error: {}", e);
                    }
                });
            }
        }
    }

    // Explicitly disconnect SSH session when tunnel loop exits (user stop or error)
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
}

/// Start a local port forward: bind to local_port and forward to remote_host:remote_port via SSH.
pub async fn start_tunnel(
    app_handle: AppHandle,
    tunnel_state: &TunnelState,
    tunnel_id: String,
    ssh_host: String,
    ssh_port: u16,
    ssh_user: String,
    password: Option<String>,
    key_path: Option<String>,
    private_key: Option<String>,
    key_passphrase: Option<String>,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
) -> Result<TunnelInfo, String> {
    if tunnel_state.in_use(&tunnel_id) {
        return Err(format!("Tunnel id {} is already in use", tunnel_id));
    }
    validation::validate_port(ssh_port)?;
    validation::validate_port(local_port)?;
    validation::validate_port(remote_port)?;
    validation::validate_username(&ssh_user)?;
    if validation::validate_ip(&ssh_host).is_err()
        && validation::validate_hostname(&ssh_host).is_err()
    {
        return Err(format!("Invalid SSH host: {}", ssh_host));
    }

    let mut config = russh::client::Config::default();
    config.window_size = 4 * 1024 * 1024;
    config.maximum_packet_size = 32 * 1024;
    config.keepalive_interval = Some(KEEPALIVE_INTERVAL);
    config.keepalive_max = KEEPALIVE_MAX;
    let config = Arc::new(config);

    let client = Client {
        app_handle: app_handle.clone(),
        host: ssh_host.clone(),
        port: ssh_port,
    };

    let mut handle = crate::ssh_connect::connect_with_timeouts(
        config,
        &ssh_host,
        ssh_port,
        client,
        Duration::from_secs(10),
        crate::ssh::INTERACTIVE_HANDSHAKE_TIMEOUT,
    )
    .await?;

    ssh_auth::authenticate(
        &mut handle,
        &ssh_user,
        password.as_deref(),
        key_path.as_deref(),
        private_key.as_deref(),
        key_passphrase.as_deref(),
    )
    .await?;

    let bind_addr = format!("127.0.0.1:{}", local_port);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
            return Err(format!("Failed to bind {}: {}", bind_addr, e));
        }
    };

    let (cancel_tx, cancel_rx) = mpsc::channel(1);
    let info = TunnelInfo {
        id: tunnel_id.clone(),
        ssh_host: ssh_host.clone(),
        ssh_port,
        local_port,
        remote_host: remote_host.clone(),
        remote_port,
    };

    let token = match tunnel_state.register(&tunnel_id, cancel_tx, info.clone()) {
        Ok(token) => token,
        Err(e) => {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
            return Err(e);
        }
    };

    let state_for_cleanup = (*tunnel_state).clone();
    spawn_tunnel_cleanup(
        state_for_cleanup,
        tunnel_id,
        token,
        run_tunnel_loop(
            info.id.clone(),
            cancel_rx,
            listener,
            handle,
            remote_host,
            remote_port,
        ),
    );

    Ok(info)
}

fn spawn_tunnel_cleanup<F>(
    state: TunnelState,
    tunnel_id: String,
    token: u64,
    loop_fut: F,
) -> tokio::task::JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop_fut.await;
        // Remove from state only if this registration is still the active one.
        state.remove_if_token(&tunnel_id, token);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AcceptAnyKey;

    impl russh::client::Handler for AcceptAnyKey {
        type Error = russh::Error;
        async fn check_server_key(
            &mut self,
            _key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    #[test]
    fn a_tunnel_id_can_not_be_reused_while_active() {
        let state = TunnelState::new();
        let info = |id: &str| TunnelInfo {
            id: id.to_string(),
            ssh_host: "h".into(),
            ssh_port: 22,
            local_port: 1080,
            remote_host: "r".into(),
            remote_port: 80,
        };
        let (tx1, _rx1) = mpsc::channel(1);
        state.register("t1", tx1, info("t1")).unwrap();
        let (tx2, mut rx2) = mpsc::channel(1);
        assert!(state.register("t1", tx2, info("t1")).is_err());
        // The rejected tunnel's sender was dropped, not stored under the old id.
        assert!(rx2.try_recv().is_err());
        assert!(state.in_use("t1"));
        assert!(state.remove("t1"));
        assert!(!state.in_use("t1"));
    }

    fn tunnel_info(id: &str, local_port: u16) -> TunnelInfo {
        TunnelInfo {
            id: id.to_string(),
            ssh_host: "h".into(),
            ssh_port: 22,
            local_port,
            remote_host: "r".into(),
            remote_port: 80,
        }
    }

    #[test]
    fn removing_a_tunnel_signals_its_loop_to_stop() {
        let state = TunnelState::new();
        let (tx, mut rx) = mpsc::channel(1);
        state.register("t1", tx, tunnel_info("t1", 1080)).unwrap();
        assert!(state.remove("t1"));
        assert!(rx.try_recv().is_ok(), "the tunnel loop must get a stop signal");
        // Removing it again, or an id that never existed, reports false.
        assert!(!state.remove("t1"));
        assert!(!state.remove("nope"));
    }

    #[test]
    fn list_reports_every_active_tunnel() {
        let state = TunnelState::new();
        assert!(state.list().is_empty());
        let (tx1, _rx1) = mpsc::channel(1);
        let (tx2, _rx2) = mpsc::channel(1);
        state.register("a", tx1, tunnel_info("a", 1080)).unwrap();
        state.register("b", tx2, tunnel_info("b", 1081)).unwrap();
        let mut ports: Vec<u16> = state.list().iter().map(|t| t.local_port).collect();
        ports.sort_unstable();
        assert_eq!(ports, vec![1080, 1081]);
        state.remove("a");
        let listed = state.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "b");
    }

    #[test]
    fn clones_share_the_same_tunnel_table() {
        let state = TunnelState::new();
        let clone = state.clone();
        let (tx, _rx) = mpsc::channel(1);
        state.register("t", tx, tunnel_info("t", 2000)).unwrap();
        assert!(clone.in_use("t"));
        assert!(clone.remove("t"));
        assert!(!state.in_use("t"));
    }

    #[test]
    fn remove_does_not_block_when_the_stop_signal_is_already_queued() {
        let state = TunnelState::new();
        let (tx, _rx) = mpsc::channel(1);
        // Fill the channel so try_send has nowhere to put the signal.
        tx.try_send(()).unwrap();
        state.register("t", tx, tunnel_info("t", 3000)).unwrap();
        assert!(state.remove("t"));
        assert!(!state.in_use("t"));
    }

    #[tokio::test]
    async fn copy_bidirectional_forwards_both_ways_until_both_sides_close() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (local, mut local_peer) = tokio::io::duplex(64);
        let (remote, mut remote_peer) = tokio::io::duplex(64);
        let pump = tokio::spawn(copy_bidirectional(local, remote));

        local_peer.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        remote_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        remote_peer.write_all(b"pong").await.unwrap();
        local_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        drop(local_peer);
        drop(remote_peer);
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("the copy must end once both sides close")
            .unwrap()
            .unwrap();
    }

    /// RUST-008: when the SSH session dies, the loop ends and frees the local port.
    #[tokio::test]
    async fn tunnel_loop_ends_when_the_session_dies() {
        let policy = crate::ssh_test_server::Policy { accept_none: true, ..Default::default() };
        let (port, _, killer) = crate::ssh_test_server::spawn_killable(policy).await;
        let mut handle = crate::ssh_connect::connect_with_diagnostics(
            Arc::new(russh::client::Config::default()),
            "127.0.0.1",
            port,
            AcceptAnyKey,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        ssh_auth::authenticate(&mut handle, "u", None, None, None, None).await.unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let (_cancel_tx, cancel_rx) = mpsc::channel(1);
        let tunnel = tokio::spawn(run_tunnel_loop(
            "t".to_string(),
            cancel_rx,
            listener,
            handle,
            "127.0.0.1".to_string(),
            9,
        ));

        killer.kill_connections().await;
        tokio::time::timeout(SESSION_CHECK_INTERVAL * 3, tunnel)
            .await
            .expect("tunnel loop must end after the session dies")
            .unwrap();
        // The listener was dropped with the loop, so the port can be bound again.
        assert!(TcpListener::bind(local).await.is_ok());
    }

    #[tokio::test]
    async fn stale_token_cleanup_does_not_remove_reused_tunnel_id() {
        let state = TunnelState::new();
        let info = TunnelInfo {
            id: "tun-1".to_string(),
            ssh_host: "127.0.0.1".to_string(),
            ssh_port: 22,
            local_port: 8080,
            remote_host: "127.0.0.1".to_string(),
            remote_port: 80,
        };
        let (tx1, mut rx1) = mpsc::channel(1);
        let token1 = state.register("tun-1", tx1, info.clone()).unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let old_task = spawn_tunnel_cleanup(state.clone(), "tun-1".to_string(), token1, async move {
            let _ = rx1.recv().await;
            let _ = release_rx.await;
        });

        // Remove the old tunnel and immediately reuse the same ID before old_task finishes cleanup.
        assert!(state.remove("tun-1"));
        let (tx2, mut rx2) = mpsc::channel(1);
        let token2 = state.register("tun-1", tx2, info).unwrap();
        assert_ne!(token1, token2);
        let new_task = spawn_tunnel_cleanup(state.clone(), "tun-1".to_string(), token2, async move {
            let _ = rx2.recv().await;
        });

        // Let old_task finish its cleanup; it must NOT remove the new tunnel.
        let _ = release_tx.send(());
        old_task.await.unwrap();
        assert_eq!(state.list().len(), 1);

        // Now stop the new tunnel; its cleanup removes it cleanly.
        assert!(state.remove("tun-1"));
        new_task.await.unwrap();
        assert!(state.list().is_empty());
    }
}
