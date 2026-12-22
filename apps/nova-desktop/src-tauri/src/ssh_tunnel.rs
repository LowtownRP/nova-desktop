use serde::{Deserialize, Serialize};
use std::{
    process::Stdio,
    sync::Arc,
    time::Duration,
};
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
    pub state: String,
    pub local_url: Option<String>,
    pub last_error: Option<String>,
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

pub struct ManagedSshTunnel {
    child: Mutex<Option<Child>>,
    status: Mutex<TunnelStatus>,
    stop_flag: Mutex<bool>,
}

impl ManagedSshTunnel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            child: Mutex::new(None),
            status: Mutex::new(TunnelStatus {
                active: false,
                state: "stopped".into(),
                local_url: None,
                last_error: None,
            }),
            stop_flag: Mutex::new(false),
        })
    }

    pub async fn status(&self) -> TunnelStatus {
        self.status.lock().await.clone()
    }

    pub async fn stop(&self) {
        *self.stop_flag.lock().await = true;
        if let Some(mut c) = self.child.lock().await.take() {
            let _ = c.kill().await;
        }
        *self.status.lock().await = TunnelStatus {
            active: false,
            state: "stopped".into(),
            local_url: None,
            last_error: None,
        };
    }

    /// Starts an auto-reconnecting SSH local port forward using the dedicated restricted user (`nova-tunnel` by default)
    /// and the user's Windows SSH key / ssh-agent (no console window via CREATE_NO_WINDOW, no shell/PTY via `-N -T`).
    pub async fn start(self: Arc<Self>, cfg: SshTunnelConfig) -> Result<String, String> {
        let host = validate_ssh_field("Hôte", &cfg.host)?;
        let user = validate_ssh_field("Utilisateur", &cfg.user)?;
        let validated = SshTunnelConfig {
            host,
            user,
            ..cfg
        };

        self.stop().await;
        *self.stop_flag.lock().await = false;

        let local_url = format!("http://127.0.0.1:{}", validated.local_port);
        let mgr = self.clone();
        let cfg_clone = validated.clone();

        tokio::spawn(async move {
            loop {
                if *mgr.stop_flag.lock().await {
                    break;
                }
                {
                    let mut st = mgr.status.lock().await;
                    st.state = "connecting".into();
                    st.local_url = Some(format!("http://127.0.0.1:{}", cfg_clone.local_port));
                }

                let mut cmd = Command::new("ssh");
                cmd.args([
                    "-N",
                    "-T",
                    "-o", "BatchMode=yes",
                    "-o", "ExitOnForwardFailure=yes",
                    "-o", "ServerAliveInterval=30",
                    "-o", "ServerAliveCountMax=3",
                    "-o", "ConnectTimeout=10",
                    "-o", "StrictHostKeyChecking=accept-new",
                    "-p", &cfg_clone.ssh_port.to_string(),
                    "-L", &format!("127.0.0.1:{}:127.0.0.1:{}", cfg_clone.local_port, cfg_clone.remote_port),
                    &format!("{}@{}", cfg_clone.user, cfg_clone.host),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

                // tokio::process::Command exposes inherent creation_flags on Windows (no CommandExt import needed)
                #[cfg(windows)]
                {
                    const CREATE_NO_WINDOW: u32 = 0x08000000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }

                match cmd.spawn() {
                    Ok(mut child) => {
                        let mut stderr_pipe = child.stderr.take();
                        *mgr.child.lock().await = Some(child);
                        {
                            let mut st = mgr.status.lock().await;
                            st.active = true;
                            st.state = "connected".into();
                            st.last_error = None;
                        }
                        loop {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            if *mgr.stop_flag.lock().await {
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
                                let mut st = mgr.status.lock().await;
                                st.active = false;
                                st.state = "reconnecting".into();
                                st.last_error = Some(msg);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let mut st = mgr.status.lock().await;
                        st.active = false;
                        st.state = "error".into();
                        st.last_error = Some(format!("Impossible de lancer ssh.exe: {e}"));
                    }
                }

                if *mgr.stop_flag.lock().await {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });

        // Wait up to 10s for local port forward to open, surfacing immediate SSH stderr errors to the UI
        for _ in 0..40 {
            if tokio::net::TcpStream::connect(("127.0.0.1", validated.local_port))
                .await
                .is_ok()
            {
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
