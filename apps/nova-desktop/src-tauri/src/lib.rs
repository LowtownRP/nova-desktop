mod ssh_tunnel;

use keyring::Entry;
use nova_client::{
    ChatAssistRequest, ChatStreamRequest, CreateMissionRequest, NovaClient, NovaClientConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ssh_tunnel::{ManagedSshTunnel, SshTunnelConfig, TunnelStatus};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::{watch, Mutex};

const KEYRING_SERVICE: &str = "dev.nova.desktop";
const KEYRING_TOKEN_USER: &str = "ui_access_token";
const KEYRING_CFG_USER: &str = "connection_profile";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub mode: String, // "ssh_tunnel" | "tailscale"
    pub base_url: String,
    pub ssh_host: String,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub local_port: u16,
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            mode: "ssh_tunnel".into(),
            base_url: String::new(),
            ssh_host: String::new(),
            ssh_user: "nova-tunnel".into(),
            ssh_port: 22,
            local_port: 13000,
        }
    }
}

struct DesktopState {
    client: Mutex<Option<NovaClient>>,
    profile: Mutex<ConnectionProfile>,
    tunnel: Arc<ManagedSshTunnel>,
    chat_cancel: Mutex<Option<watch::Sender<bool>>>,
}

fn save_keyring(user: &str, value: &str) -> Result<(), String> {
    let entry = Entry::new(KEYRING_SERVICE, user).map_err(|e| e.to_string())?;
    entry.set_password(value).map_err(|e| e.to_string())
}

fn read_keyring(user: &str) -> Option<String> {
    let entry = Entry::new(KEYRING_SERVICE, user).ok()?;
    entry.get_password().ok()
}

async fn current_client(state: &State<'_, DesktopState>) -> Result<NovaClient, String> {
    state
        .client
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Non connecté — configure la connexion Nova d'abord.".to_string())
}

fn is_updater_configured(app: &AppHandle) -> bool {
    let cfg = app.config();
    let Some(upd) = cfg.plugins.0.get("updater") else {
        return false;
    };
    let pubkey = upd.get("pubkey").and_then(|v| v.as_str()).unwrap_or("").trim();
    if pubkey.is_empty() || pubkey.contains("REPLACE_WITH_") {
        return false;
    }
    let Some(endpoints) = upd.get("endpoints").and_then(|v| v.as_array()) else {
        return false;
    };
    endpoints.iter().any(|e| {
        e.as_str().is_some_and(|u| {
            u.starts_with("https://") && !u.contains("GITHUB_USER") && !u.contains("GITHUB_REPO")
        })
    })
}

fn check_updater_configured(app: &AppHandle) -> Result<(), String> {
    if !is_updater_configured(app) {
        return Err(
            "Auto-update signé désactivé sur ce build (ajoute les secrets TAURI_SIGNING_PRIVATE_KEY + NOVA_UPDATER_PUBKEY dans GitHub pour l'activer — voir INSTALL_WINDOWS.md)."
                .into(),
        );
    }
    Ok(())
}

fn profile_backup_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    let dir = app.path().app_data_dir().ok()?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join("connection_profile.json"))
}

fn save_profile_backup(app: &AppHandle, prof: &ConnectionProfile) {
    // Non-secret connection profile only (token is NEVER written to disk — Windows Credential Manager only)
    if let Some(p) = profile_backup_path(app)
        && let Ok(raw) = serde_json::to_string_pretty(prof)
    {
        let _ = std::fs::write(p, raw);
    }
}

fn read_profile_backup(app: &AppHandle) -> Option<ConnectionProfile> {
    let p = profile_backup_path(app)?;
    let raw = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&raw).ok()
}

fn is_profile_ready(prof: &ConnectionProfile) -> bool {
    if prof.mode == "tailscale" {
        !prof.base_url.trim().is_empty()
    } else {
        !prof.ssh_host.trim().is_empty()
    }
}

#[tauri::command]
async fn load_saved_connection(app: AppHandle, state: State<'_, DesktopState>) -> Result<Value, String> {
    let prof: ConnectionProfile = read_keyring(KEYRING_CFG_USER)
        .and_then(|s| serde_json::from_str(&s).ok())
        .or_else(|| read_profile_backup(&app))
        .unwrap_or_default();
    let has_token = read_keyring(KEYRING_TOKEN_USER).is_some_and(|t| !t.is_empty());
    let auto_connect_ready = has_token && is_profile_ready(&prof);
    *state.profile.lock().await = prof.clone();
    Ok(json!({
        "profile": prof,
        "has_token": has_token,
        "auto_connect_ready": auto_connect_ready
    }))
}

#[tauri::command]
async fn connect_and_save(
    app: AppHandle,
    state: State<'_, DesktopState>,
    profile: ConnectionProfile,
    token: Option<String>,
) -> Result<Value, String> {
    let effective_token = match token {
        Some(t) if !t.trim().is_empty() => {
            save_keyring(KEYRING_TOKEN_USER, t.trim())?;
            t.trim().to_string()
        }
        _ => read_keyring(KEYRING_TOKEN_USER).ok_or_else(|| "UI_ACCESS_TOKEN requis.".to_string())?,
    };

    let effective_url = if profile.mode == "ssh_tunnel" {
        state
            .tunnel
            .clone()
            .start(
                SshTunnelConfig {
                    host: profile.ssh_host.clone(),
                    user: if profile.ssh_user.trim().is_empty() {
                        "nova-tunnel".into()
                    } else {
                        profile.ssh_user.clone()
                    },
                    ssh_port: profile.ssh_port,
                    local_port: profile.local_port,
                    remote_port: 3000,
                },
                Some(app.clone()),
            )
            .await?
    } else {
        state.tunnel.stop().await;
        let parsed = url::Url::parse(profile.base_url.trim())
            .map_err(|e| format!("URL VPS invalide: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("L'URL VPS doit commencer par http:// ou https://".into());
        }
        profile.base_url.trim().trim_end_matches('/').to_string()
    };

    let _ = save_keyring(KEYRING_CFG_USER, &serde_json::to_string(&profile).map_err(|e| e.to_string())?);
    save_profile_backup(&app, &profile);
    *state.profile.lock().await = profile;

    let client = NovaClient::new(NovaClientConfig {
        base_url: effective_url.clone(),
        token: effective_token,
        max_retries: 2,
    })
    .map_err(|e| e.to_string())?;

    let (health, latency_ms) = client.health().await.map_err(|e| e.to_string())?;
    let obs = client.observability().await.map_err(|e| e.to_string())?;
    *state.client.lock().await = Some(client);

    Ok(json!({
        "ok": health.ok,
        "base_url": effective_url,
        "latency_ms": latency_ms,
        "observability": obs
    }))
}

#[tauri::command]
async fn tunnel_status(state: State<'_, DesktopState>) -> Result<TunnelStatus, String> {
    Ok(state.tunnel.status().await)
}

#[tauri::command]
async fn api_get_models(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let m = c.models().await.map_err(|e| e.to_string())?;
    serde_json::to_value(m).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_models_status(
    state: State<'_, DesktopState>,
    refresh: Option<bool>,
    probe_all: Option<bool>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let st = c
        .models_status(refresh.unwrap_or(false), probe_all.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(st).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_get_projects(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let p = c.projects().await.map_err(|e| e.to_string())?;
    serde_json::to_value(p).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_create_project(state: State<'_, DesktopState>, name: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.create_project(&name, true).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_list_threads(
    state: State<'_, DesktopState>,
    project_id: Option<String>,
    mode: Option<String>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let list = c
        .list_threads(project_id.as_deref(), mode.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(list).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_create_thread(
    state: State<'_, DesktopState>,
    project_id: String,
    title: String,
    model: String,
    mode: Option<String>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let eff_mode = mode.as_deref().unwrap_or("dev");
    c.create_thread(&project_id, &title, &model, eff_mode)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_get_thread(state: State<'_, DesktopState>, thread_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let detail = c.get_thread(&thread_id).await.map_err(|e| e.to_string())?;
    serde_json::to_value(detail).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_delete_thread(state: State<'_, DesktopState>, thread_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.delete_thread(&thread_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_add_thread_message(
    state: State<'_, DesktopState>,
    thread_id: String,
    role: String,
    content: String,
    model_used: Option<String>,
    fallback_used: Option<bool>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.add_thread_message(
        &thread_id,
        &role,
        &content,
        model_used.as_deref(),
        fallback_used.unwrap_or(false),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_workspace_tree(state: State<'_, DesktopState>, project_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c
        .workspace_tree(&format!("projects/{project_id}"))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_workspace_repo_map(state: State<'_, DesktopState>, project_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c
        .workspace_repo_map(&format!("projects/{project_id}"))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_workspace_file(state: State<'_, DesktopState>, path: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c.workspace_file(&path).await.map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_workspace_search(state: State<'_, DesktopState>, project_id: String, query: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c
        .workspace_search(json!({"query": query, "path": format!("projects/{project_id}")}))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_workspace_exec(state: State<'_, DesktopState>, project_id: String, program: String, args: Vec<String>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c
        .workspace_exec(json!({"program": program, "args": args, "cwd": format!("projects/{project_id}")}))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_activity(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.activity(60).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_plugins(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.plugins().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_run_plugin(state: State<'_, DesktopState>, name: String, project_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let out = c
        .run_plugin(&name, &format!("projects/{project_id}"))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(out).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_observability(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.observability().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_observability_projects(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.observability_projects().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_get_nova_md(state: State<'_, DesktopState>, project_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.get_nova_md(&project_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_save_nova_md(
    state: State<'_, DesktopState>,
    project_id: String,
    content: String,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.save_nova_md(&project_id, &content)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_generate_nova_md(
    state: State<'_, DesktopState>,
    project_id: String,
    save: Option<bool>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.generate_nova_md(&project_id, save.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_git_status(state: State<'_, DesktopState>, project_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.git_status(&project_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_git_commit(
    state: State<'_, DesktopState>,
    project_id: String,
    message: String,
    files: Vec<String>,
    confirm: bool,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.git_commit(&project_id, &message, &files, confirm)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_import_project_files(
    state: State<'_, DesktopState>,
    project_id: String,
    files: Value,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.import_project_files(&project_id, files)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_export_audit_md(
    state: State<'_, DesktopState>,
    project_id: String,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let md = c
        .export_audit_markdown(&project_id)
        .await
        .map_err(|e| e.to_string())?;
    let safe_proj: String = project_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .collect();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    let dl_dir = std::path::PathBuf::from(home).join("Downloads");
    let _ = std::fs::create_dir_all(&dl_dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let out_path = dl_dir.join(format!("nova-audit-{}-{ts}.md", if safe_proj.is_empty() { "project" } else { &safe_proj }));
    std::fs::write(&out_path, md.as_bytes()).map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "path": out_path.to_string_lossy().to_string(),
        "bytes": md.len()
    }))
}

#[tauri::command]
async fn run_one_click_diagnostic(state: State<'_, DesktopState>) -> Result<Value, String> {
    let tunnel = state.tunnel.status().await;
    let c = current_client(&state).await?;
    let (health, latency_ms) = c.health().await.map_err(|e| e.to_string())?;
    let mut diag = c.diagnostic().await.map_err(|e| e.to_string())?;
    if let Some(obj) = diag.as_object_mut() {
        obj.insert("tunnel".into(), serde_json::to_value(tunnel).unwrap_or_default());
        obj.insert("latency_ms".into(), json!(latency_ms));
        obj.insert("ui_health_ok".into(), json!(health.ok));
        obj.insert("desktop_version".into(), json!(env!("CARGO_PKG_VERSION")));
    }
    Ok(diag)
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
async fn api_list_missions(state: State<'_, DesktopState>) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let list = c.list_missions().await.map_err(|e| e.to_string())?;
    serde_json::to_value(list).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_start_mission(
    app: AppHandle,
    state: State<'_, DesktopState>,
    req: CreateMissionRequest,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let created = c.create_mission(&req).await.map_err(|e| e.to_string())?;
    let job_id = created.job_id.clone();

    // Mission cancellation goes through the server. Keep listening for its final event.
    let app_clone = app.clone();
    let jid_clone = job_id.clone();
    tokio::spawn(async move {
        let mut finished = false;
        let result = c
            .stream_mission_events(&jid_clone, None, |ev| {
                finished |= matches!(ev.status.as_str(), "completed" | "failed" | "cancelled");
                let _ = app_clone.emit("nova-mission-event", json!({"job_id": jid_clone, "event": ev}));
                if ev.ev_type == "approval_required" {
                    let _ = app_clone
                        .notification()
                        .builder()
                        .title("Nova — Approbation requise")
                        .body(&ev.message)
                        .show();
                } else if matches!(ev.status.as_str(), "completed" | "failed") {
                    let _ = app_clone
                        .notification()
                        .builder()
                        .title(format!("Nova — Mission {}", ev.status))
                        .body(format!("Job {} terminé.", &jid_clone[..8.min(jid_clone.len())]))
                        .show();
                }
            })
            .await;
        if !finished || result.is_err() {
            let _ = app_clone.emit("nova-mission-disconnected", json!({"job_id": jid_clone}));
        }
    });

    serde_json::to_value(created).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_cancel_mission(state: State<'_, DesktopState>, job_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.cancel_mission(&job_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_approve_mission(
    state: State<'_, DesktopState>,
    job_id: String,
    approval_id: String,
    approved: bool,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.approve_mission(&job_id, &approval_id, approved)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_rollback_mission(state: State<'_, DesktopState>, job_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.rollback_mission(&job_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_stop_chat(state: State<'_, DesktopState>) -> Result<(), String> {
    if let Some(tx) = state.chat_cancel.lock().await.take() {
        let _ = tx.send(true);
    }
    Ok(())
}

#[tauri::command]
async fn api_stream_chat(
    app: AppHandle,
    state: State<'_, DesktopState>,
    req: ChatStreamRequest,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let (tx, rx) = watch::channel(false);
    *state.chat_cancel.lock().await = Some(tx);
    let app_meta = app.clone();
    let app_delta = app.clone();
    let res = c
        .stream_chat_with_meta(
            &req,
            Some(rx),
            move |meta| {
                let _ = app_meta.emit("nova-chat-meta", meta);
            },
            move |delta| {
                let _ = app_delta.emit("nova-chat-delta", delta);
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_stream_chat_assist(
    app: AppHandle,
    state: State<'_, DesktopState>,
    req: ChatAssistRequest,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    let (tx, rx) = watch::channel(false);
    *state.chat_cancel.lock().await = Some(tx);
    let app_status = app.clone();
    let app_meta = app.clone();
    let app_delta = app.clone();
    let res = c
        .stream_chat_assist(
            &req,
            Some(rx),
            move |st| {
                let _ = app_status.emit("nova-chat-status", st);
            },
            move |meta| {
                let _ = app_meta.emit("nova-chat-meta", meta);
            },
            move |delta| {
                let _ = app_delta.emit("nova-chat-delta", delta);
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_web_search(
    state: State<'_, DesktopState>,
    query: String,
    max_results: Option<usize>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.web_search(&query, max_results.unwrap_or(5))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_project_preview(
    state: State<'_, DesktopState>,
    project_id: String,
    entry: Option<String>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.project_preview(&project_id, entry.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_preview_in_browser(
    project_id: String,
    entry: String,
    bundled_html: String,
) -> Result<Value, String> {
    if bundled_html.len() > 2 * 1024 * 1024 {
        return Err("Preview trop volumineuse (> 2 Mo).".into());
    }
    let clean = |s: &str| -> String {
        let out: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(40)
            .collect();
        if out.is_empty() { "preview".into() } else { out }
    };
    let dir = std::env::temp_dir().join("nova-preview");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file_path = dir.join(format!("{}_{}.html", clean(&project_id), clean(&entry)));
    std::fs::write(&file_path, bundled_html.as_bytes()).map_err(|e| e.to_string())?;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let path_str = file_path.to_string_lossy().to_string();
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path_str])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&file_path).spawn();
    }

    Ok(json!({
        "ok": true,
        "path": file_path.to_string_lossy().to_string()
    }))
}

/// Checks for a signed .exe update directly on public GitHub Releases (`latest.json` configured in tauri.conf.json).
#[tauri::command]
async fn check_signed_update(app: AppHandle) -> Result<Value, String> {
    check_updater_configured(&app)?;
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await.map_err(|e| e.to_string())? {
        Some(update) => Ok(json!({
            "available": true,
            "version": update.version,
            "current_version": update.current_version,
            "notes": update.body.unwrap_or_default()
        })),
        None => Ok(json!({ "available": false })),
    }
}

#[tauri::command]
async fn install_signed_update(app: AppHandle) -> Result<(), String> {
    check_updater_configured(&app)?;
    let updater = app.updater().map_err(|e| e.to_string())?;
    if let Some(update) = updater.check().await.map_err(|e| e.to_string())? {
        let app_ev = app.clone();
        update
            .download_and_install(
                move |chunk, total| {
                    let _ = app_ev.emit("nova-update-progress", json!({"chunk": chunk, "total": total}));
                },
                || {},
            )
            .await
            .map_err(|e| e.to_string())?;
        app.restart();
    }
    Ok(())
}

pub fn run() {
    let state = DesktopState {
        client: Mutex::new(None),
        profile: Mutex::new(ConnectionProfile::default()),
        tunnel: ManagedSshTunnel::new(),
        chat_cancel: Mutex::new(None),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            if is_updater_configured(app.handle()) {
                app.handle().plugin(tauri_plugin_updater::Builder::new().build())?;
            }
            Ok(())
        })
        .manage(state)
        .on_window_event(|win, ev| {
            if matches!(ev, tauri::WindowEvent::Destroyed) {
                let st = win.state::<DesktopState>();
                let tunnel = st.tunnel.clone();
                tauri::async_runtime::spawn(async move {
                    tunnel.stop().await;
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            load_saved_connection,
            connect_and_save,
            tunnel_status,
            api_get_models,
            api_models_status,
            api_get_projects,
            api_create_project,
            api_list_threads,
            api_create_thread,
            api_get_thread,
            api_delete_thread,
            api_add_thread_message,
            api_workspace_tree,
            api_workspace_repo_map,
            api_workspace_file,
            api_workspace_search,
            api_workspace_exec,
            api_activity,
            api_plugins,
            api_run_plugin,
            api_observability,
            api_observability_projects,
            api_get_nova_md,
            api_save_nova_md,
            api_generate_nova_md,
            api_git_status,
            api_git_commit,
            api_import_project_files,
            api_export_audit_md,
            run_one_click_diagnostic,
            get_app_version,
            api_list_missions,
            api_start_mission,
            api_cancel_mission,
            api_approve_mission,
            api_rollback_mission,
            api_stop_chat,
            api_stream_chat,
            api_stream_chat_assist,
            api_web_search,
            api_project_preview,
            open_preview_in_browser,
            check_signed_update,
            install_signed_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running Nova Desktop");
}
