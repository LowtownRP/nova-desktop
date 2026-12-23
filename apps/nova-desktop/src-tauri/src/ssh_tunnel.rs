use serde::{Deserialize, Serialize};
use std::{
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant, SystemTime},
};
use tauri::{AppHandle, Emitter};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::Mutex,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshTunnelConfig {
    pub host: String,
    pub user: String,
    pub ssh_port: u16,
    pub local_port: u16,
    pub remote_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelStatus {
    pub active: bool,
    pub state: String, // "stopped" | "connecting" | "connected" | "reconnecting" | "error"
    pub local_url: Option<String>,
    pub last_error: Option<String>,
    pub reconnect_attempts: u32,
}

fn validate_ssh_field(label: &str, value: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(format!("{label} SSH requis."));
    }
    if v.starts_with('-') || v.len() > 128 {
        return Err(format!("{label} SSH invalide."));
    }
    if !v
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    {
        return Err(format!("{label} SSH contient des caractères non autorisés."));
    }
    Ok(v.to_string())
}

fn format_ssh_error(exit: std::process::ExitStatus, stderr_raw: &str) -> String {
    let detail = stderr_raw.trim();
    let lower = detail.to_ascii_lowercase();
    let hint = if lower.contains("permission denied") || lower.contains("passphrase") {
        " — Vérifie que ta clé publique est inscrite dans /home/nova-tunnel/.ssh/authorized_keys, ou si elle a une passphrase, charge-la via `Start-Service ssh-agent; ssh-add`."
    } else if lower.contains("host key verification") {
        " — Empreinte SSH inconnue ou modifiée dans ~/.ssh/known_hosts."
    } else if lower.contains("port forwarding failed") || lower.contains("administratively prohibited") {
        " — Redirection de port refusée (vérifie PermitOpen 127.0.0.1:3000 ou port local déjà utilisé)."
    } else {
        ""
    };
    if detail.is_empty() {
        format!("Tunnel SSH interrompu ({exit}){hint}")
    } else {
        let short: String = detail.chars().take(240).collect();
        format!("Tunnel SSH interrompu ({exit}): {short}{hint}")
    }
}

fn emit_status(app: &Option<AppHandle>, st: &TunnelStatus) {
    if let Some(a) = app {
        let _ = a.emit("nova-tunnel-status", st);
    }
}

async fn probe_local_port(port: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

pub struct ManagedSshTunnel {
    child: Mutex<Option<Child>>,
    child_pid: StdMutex<Option<u32>>,
    status: Mutex<TunnelStatus>,
    stop_flag: AtomicBool,
}

impl ManagedSshTunnel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            child: Mutex::new(None),
            child_pid: StdMutex::new(None),
            status: Mutex::new(TunnelStatus {
                active: false,
                state: "stopped".into(),
                local_url: None,
                last_error: None,
                reconnect_attempts: 0,
            }),
            stop_flag: AtomicBool::new(false),
        })
    }

    pub async fn status(&self) -> TunnelStatus {
        self.status.lock().await.clone()
    }

    /// Synchronous teardown for window close / app exit so no orphan `ssh.exe` stays alive on Windows.
    pub fn stop_sync(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let pid = self.child_pid.lock().ok().and_then(|mut g| g.take());
        if let Some(pid) = pid {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x08000000;
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
            }
            #[cfg(not(windows))]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    pub async fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.child_pid.lock() {
            *g = None;
        }
        if let Some(mut c) = self.child.lock().await.take() {
            let _ = c.kill().await;
        }
        *self.status.lock().await = TunnelStatus {
            active: false,
            state: "stopped".into(),
            local_url: None,
            last_error: None,
            reconnect_attempts: 0,
        };
    }

    /// Starts an auto-reconnecting SSH local port forward resilient to Windows sleep/wake and Wi-Fi drops:
    /// - Fast keepalive (`ServerAliveInterval=15`, `ServerAliveCountMax=2`, `TCPKeepAlive=yes`, `ConnectTimeout=8`)
    /// - Detects Windows standby wall-clock jumps and dead local forward sockets to kill zombie `ssh.exe` cleanly
    /// - Bounded exponential backoff (`1s -> 2s -> 4s -> 8s -> 15s` cap) with live `nova-tunnel-status` UI events.
    pub async fn start(
        self: Arc<Self>,
        cfg: SshTunnelConfig,
        app: Option<AppHandle>,
    ) -> Result<String, String> {
        let host = validate_ssh_field("Hôte", &cfg.host)?;
        let user = validate_ssh_field("Utilisateur", &cfg.user)?;
        let validated = SshTunnelConfig {
            host,
            user,
            ..cfg
        };

        self.stop().await;
        self.stop_flag.store(false, Ordering::SeqCst);

        let local_url = format!("http://127.0.0.1:{}", validated.local_port);
        let mgr = self.clone();
        let cfg_clone = validated.clone();

        tokio::spawn(async move {
            let mut backoff_secs: u64 = 1;
            let mut attempts: u32 = 0;

            loop {
                if mgr.stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                {
                    let mut st = mgr.status.lock().await;
                    st.state = if attempts == 0 { "connecting" } else { "reconnecting" }.into();
                    st.local_url = Some(format!("http://127.0.0.1:{}", cfg_clone.local_port));
                    st.reconnect_attempts = attempts;
                    emit_status(&app, &st);
                }

                let mut cmd = Command::new("ssh");
                cmd.args([
                    "-N",
                    "-T",
                    "-o", "BatchMode=yes",
                    "-o", "ExitOnForwardFailure=yes",
                    "-o", "TCPKeepAlive=yes",
                    "-o", "ServerAliveInterval=15",
                    "-o", "ServerAliveCountMax=2",
                    "-o", "ConnectTimeout=8",
                    "-o", "StrictHostKeyChecking=accept-new",
                    "-p", &cfg_clone.ssh_port.to_string(),
                    "-L", &format!("127.0.0.1:{}:127.0.0.1:{}", cfg_clone.local_port, cfg_clone.remote_port),
                    &format!("{}@{}", cfg_clone.user, cfg_clone.host),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

                #[cfg(windows)]
                {
                    const CREATE_NO_WINDOW: u32 = 0x08000000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }

                let spawn_started = Instant::now();
                match cmd.spawn() {
                    Ok(mut child) => {
                        let mut stderr_pipe = child.stderr.take();
                        if let Ok(mut gp) = mgr.child_pid.lock() {
                            *gp = child.id();
                        }
                        *mgr.child.lock().await = Some(child);

                        // Wait briefly for port to bind before marking connected
                        let mut bound = false;
                        for _ in 0..32 {
                            if mgr.stop_flag.load(Ordering::SeqCst) {
                                break;
                            }
                            if probe_local_port(cfg_clone.local_port).await {
                                bound = true;
                                break;
                            }
                            let mut guard = mgr.child.lock().await;
                            if let Some(c) = guard.as_mut()
                                && let Ok(Some(exit)) = c.try_wait()
                            {
                                *guard = None;
                                drop(guard);
                                let mut err_txt = String::new();
                                if let Some(mut se) = stderr_pipe.take() {
                                    let _ = se.read_to_string(&mut err_txt).await;
                                }
                                let msg = format_ssh_error(exit, &err_txt);
                                attempts = attempts.saturating_add(1);
                                let mut st = mgr.status.lock().await;
                                st.active = false;
                                st.state = "reconnecting".into();
                                st.last_error = Some(msg);
                                st.reconnect_attempts = attempts;
                                emit_status(&app, &st);
                                break;
                            }
                            drop(guard);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }

                        if bound {
                            {
                                let mut st = mgr.status.lock().await;
                                st.active = true;
                                st.state = "connected".into();
                                st.last_error = None;
                                st.reconnect_attempts = 0;
                                emit_status(&app, &st);
                            }

                            let mut last_wall = SystemTime::now();
                            let mut last_mono = Instant::now();
                            let mut tick_count: u32 = 0;

                            loop {
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                if mgr.stop_flag.load(Ordering::SeqCst) {
                                    break;
                                }

                                // Reset backoff after stable connection (>15s)
                                if spawn_started.elapsed() > Duration::from_secs(15) {
                                    backoff_secs = 1;
                                    attempts = 0;
                                }

                                // Detect Windows sleep/hibernate wall-clock jump (>15s drift vs monotonic clock)
                                let now_wall = SystemTime::now();
                                let now_mono = Instant::now();
                                let wall_delta = now_wall
                                    .duration_since(last_wall)
                                    .unwrap_or(Duration::ZERO);
                                let mono_delta = now_mono.saturating_duration_since(last_mono);
                                last_wall = now_wall;
                                last_mono = now_mono;
                                let woke_from_sleep =
                                    wall_delta > mono_delta.saturating_add(Duration::from_secs(15));

                                // Check local forward liveness every 6s or immediately after wake from sleep
                                tick_count = tick_count.wrapping_add(1);
                                let socket_dead = if woke_from_sleep || tick_count.is_multiple_of(3) {
                                    !probe_local_port(cfg_clone.local_port).await
                                } else {
                                    false
                                };

                                if woke_from_sleep || socket_dead {
                                    if let Ok(mut gp) = mgr.child_pid.lock() {
                                        *gp = None;
                                    }
                                    if let Some(mut c) = mgr.child.lock().await.take() {
                                        let _ = c.kill().await;
                                    }
                                    attempts = attempts.saturating_add(1);
                                    backoff_secs = 1; // Fast reconnect immediately after wake/drop
                                    let mut st = mgr.status.lock().await;
                                    st.active = false;
                                    st.state = "reconnecting".into();
                                    st.last_error = Some(if woke_from_sleep {
                                        "Reprise après mise en veille Windows — reconnexion SSH automatique...".into()
                                    } else {
                                        "Socket tunnel SSH mort détecté (coupure réseau/Wi-Fi) — reconnexion...".into()
                                    });
                                    st.reconnect_attempts = attempts;
                                    emit_status(&app, &st);
                                    break;
                                }

                                let mut guard = mgr.child.lock().await;
                                let Some(c) = guard.as_mut() else {
                                    break;
                                };
                                if let Ok(Some(exit)) = c.try_wait() {
                                    *guard = None;
                                    drop(guard);
                                    let mut err_txt = String::new();
                                    if let Some(mut se) = stderr_pipe.take() {
                                        let _ = se.read_to_string(&mut err_txt).await;
                                    }
                                    let msg = format_ssh_error(exit, &err_txt);
                                    attempts = attempts.saturating_add(1);
                                    let mut st = mgr.status.lock().await;
                                    st.active = false;
                                    st.state = "reconnecting".into();
                                    st.last_error = Some(msg);
                                    st.reconnect_attempts = attempts;
                                    emit_status(&app, &st);
                                    break;
                                }
                            }
                        } else {
                            if let Ok(mut gp) = mgr.child_pid.lock() {
                                *gp = None;
                            }
                            if let Some(mut c) = mgr.child.lock().await.take() {
                                let _ = c.kill().await;
                            }
                        }
                    }
                    Err(e) => {
                        attempts = attempts.saturating_add(1);
                        let mut st = mgr.status.lock().await;
                        st.active = false;
                        st.state = "error".into();
                        st.last_error = Some(format!("Impossible de lancer ssh.exe: {e}"));
                        st.reconnect_attempts = attempts;
                        emit_status(&app, &st);
                    }
                }

                if mgr.stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(15);
            }
        });

        // Wait up to 10s for initial local port forward, surfacing immediate SSH stderr errors to the UI
        for _ in 0..40 {
            if probe_local_port(validated.local_port).await {
                return Ok(local_url);
            }
            let st = self.status().await;
            if let Some(err) = st.last_error {
                return Err(err);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err("Timeout (10s) ouverture du tunnel SSH : vérifie ta clé SSH, ssh-agent (si passphrase) et l'accès à nova-tunnel.".into())
    }
}
