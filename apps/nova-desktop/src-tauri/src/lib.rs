mod ssh_tunnel;
mod sync_guard;

use keyring::Entry;
use nova_client::{
    ChatAssistRequest, ChatStreamRequest, CreateMissionRequest, NovaClient, NovaClientConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ssh_tunnel::{ManagedSshTunnel, SshTunnelConfig, TunnelStatus};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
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
    preview_server_port: Mutex<Option<u16>>,
    preview_html_store: Arc<RwLock<HashMap<String, String>>>,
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

fn slugify_project_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let mapped = match ch {
            'à' | 'á' | 'â' | 'ä' | 'À' | 'Á' | 'Â' | 'Ä' => 'a',
            'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'i',
            'ò' | 'ó' | 'ô' | 'ö' | 'Ò' | 'Ó' | 'Ô' | 'Ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'u',
            'ç' | 'Ç' => 'c',
            'ñ' | 'Ñ' => 'n',
            c if c.is_ascii_alphanumeric() => c.to_ascii_lowercase(),
            '_' | '.' => ch,
            _ => '-',
        };
        if mapped == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(mapped);
            prev_dash = false;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches(['-', '.']).to_string();
    if trimmed.is_empty() || !trimmed.as_bytes()[0].is_ascii_alphanumeric() {
        "projet-nova".to_string()
    } else {
        trimmed
    }
}

fn is_ignored_local_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git" | "node_modules" | "target" | "vendor" | ".venv" | "__pycache__" | ".pytest_cache" | "dist" | "build" | ".next"
    )
}

fn is_sensitive_local_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    matches!(low.as_str(), ".npmrc"|".pypirc"|".netrc"|"id_ecdsa"|"id_dsa"|"connection_profile.json")
        || low.starts_with(".nova-tmp-")
        || low == ".env"
        || low.starts_with(".env.")
        || low.ends_with(".key")
        || low.ends_with(".pem")
        || low.ends_with(".p12")
        || low.ends_with(".pfx")
        || low == "id_rsa"
        || low == "id_ed25519"
        || low == "secrets.json"
        || low == "credentials.json"
}

fn is_allowed_image_ext(rel: &str) -> bool {
    let low = rel.to_ascii_lowercase();
    low.ends_with(".jpg")
        || low.ends_with(".jpeg")
        || low.ends_with(".png")
        || low.ends_with(".webp")
        || low.ends_with(".gif")
        || low.ends_with(".ico")
}

fn is_allowed_binary_ext(rel: &str) -> bool {
    if is_allowed_image_ext(rel) {
        return true;
    }
    let low = rel.to_ascii_lowercase();
    low.ends_with(".wasm")
        || low.ends_with(".mp3")
        || low.ends_with(".wav")
        || low.ends_with(".ogg")
        || low.ends_with(".glb")
        || low.ends_with(".gltf")
        || low.ends_with(".woff2")
        || low.ends_with(".ttf")
        || low.ends_with(".otf")
        || low.ends_with(".pdf")
}

fn base64_encode_bytes(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode_bytes(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return Err("Base64 invalide".into());
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    for idx in (0..clean.len()).step_by(4) {
        let chunk = &clean[idx..idx + 4];
        let is_last = idx + 4 == clean.len();
        let a = val(chunk[0]).ok_or_else(|| "Caractère base64 invalide".to_string())?;
        let b = val(chunk[1]).ok_or_else(|| "Caractère base64 invalide".to_string())?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("Padding base64 invalide".into());
            }
            break;
        }
        let c = val(chunk[2]).ok_or_else(|| "Caractère base64 invalide".to_string())?;
        out.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            if !is_last {
                return Err("Padding base64 invalide".into());
            }
            break;
        }
        let d = val(chunk[3]).ok_or_else(|| "Caractère base64 invalide".to_string())?;
        out.push((c << 6) | d);
    }
    Ok(out)
}

fn safe_local_subpath(canon_root: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let cleaned = rel.trim().replace('\\', "/");
    if cleaned.is_empty() || cleaned.starts_with('/') {
        return Err("Chemin relatif vide ou absolu refusé".into());
    }
    let mut dest = canon_root.to_path_buf();
    for comp in std::path::Path::new(&cleaned).components() {
        match comp {
            std::path::Component::Normal(seg) => {
                let part=seg.to_string_lossy();
                if part.contains(':') || part.ends_with(['.',' ']) || is_ignored_local_dir(&part) || is_sensitive_local_name(&part) {
                    return Err(format!("Chemin réservé · {rel}"));
                }
                dest.push(seg);
                if sync_guard::linked(&dest) {
                    return Err(format!("Lien de dossier ignoré · {rel}"));
                }
            }
            std::path::Component::CurDir => {}
            _ => return Err(format!("Chemin non autorisé: {rel}")),
        }
    }
    if dest == canon_root || !dest.starts_with(canon_root) {
        return Err(format!("Évasion de dossier bloquée: {rel}"));
    }
    Ok(dest)
}

struct LocalFolderScan {
    files: Vec<Value>,
    skipped: Vec<Value>,
    existing_paths: Vec<String>,
}

fn scan_local_folder(root: &std::path::Path, mirror_mode: bool) -> LocalFolderScan {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut existing_paths = Vec::new();
    let mut total_bytes = 0usize;
    const MAX_FILES: usize = 250;
    const MAX_FILE_BYTES: usize = 3_145_728;
    const MAX_TOTAL_BYTES: usize = 12_000_000;

    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() || sync_guard::linked(&path) {
                continue;
            }
            if ft.is_dir() {
                if !is_ignored_local_dir(&name) {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(rel_p) = path.strip_prefix(root) else { continue };
            let rel = rel_p.to_string_lossy().replace('\\', "/");
            if is_sensitive_local_name(&name) {
                skipped.push(json!({"path": rel, "reason": "fichier sensible bloqué"}));
                continue;
            }
            // Distinguish an empty directory from a directory with only unsupported files.
            existing_paths.push(rel.clone());
            let Ok(meta) = entry.metadata() else { continue };
            let sz = meta.len() as usize;
            if sz > MAX_FILE_BYTES || files.len() >= MAX_FILES || total_bytes + sz > MAX_TOTAL_BYTES {
                skipped.push(json!({"path": rel, "reason": "plafond taille/nombre atteint"}));
                continue;
            }
            let Ok(raw) = std::fs::read(&path) else { continue };
            if let Ok(txt) = std::str::from_utf8(&raw)
                && !raw.contains(&0)
            {
                total_bytes += raw.len();
                files.push(json!({"path": rel, "content": txt, "encoding": "utf8"}));
            } else if is_allowed_binary_ext(&rel) {
                total_bytes += raw.len();
                let target_rel = if mirror_mode || !is_allowed_image_ext(&rel) || rel.starts_with("assets/") {
                    rel
                } else {
                    format!("assets/{rel}")
                };
                files.push(json!({
                    "path": target_rel,
                    "content": base64_encode_bytes(&raw),
                    "encoding": "base64"
                }));
            } else {
                skipped.push(json!({"path": rel, "reason": "binaire non pris en charge"}));
            }
        }
    }
    LocalFolderScan { files, skipped, existing_paths }
}

fn sanitize_local_folder_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("Nom de dossier invalide ou vide.".into());
    }
    if trimmed.len() > 80 {
        return Err("Nom de dossier trop long (max 80 caractères).".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Err("Caractère interdit dans le nom de dossier Windows (< > : \" / \\ | ? *).".into());
    }
    Ok(trimmed.to_string())
}

#[tauri::command]
fn get_default_desktop_dir() -> Value {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return json!({ "path": "", "exists": false });
    }
    let desktop = std::path::PathBuf::from(&home).join("Desktop");
    if desktop.is_dir() {
        return json!({ "path": desktop.to_string_lossy().to_string(), "exists": true });
    }
    let bureau = std::path::PathBuf::from(&home).join("Bureau");
    if bureau.is_dir() {
        return json!({ "path": bureau.to_string_lossy().to_string(), "exists": true });
    }
    json!({ "path": home, "exists": std::path::Path::new(&home).is_dir() })
}

#[tauri::command]
async fn create_local_project_folder(
    parent_dir: Option<String>,
    folder_name: String,
) -> Result<Value, String> {
    let clean_name = sanitize_local_folder_name(&folder_name)?;
    let parent_str = parent_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            get_default_desktop_dir()
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });
    if parent_str.is_empty() {
        return Err("Choisis d'abord un emplacement parent sur ton PC.".into());
    }
    let parent_path = std::path::PathBuf::from(&parent_str);
    if !parent_path.is_dir() {
        return Err(format!("L'emplacement parent n'existe pas : {parent_str}"));
    }
    let canon_parent = std::fs::canonicalize(&parent_path).map_err(|e| e.to_string())?;
    let target = canon_parent.join(&clean_name);
    if !target.starts_with(&canon_parent) {
        return Err("Chemin de dossier non autorisé.".into());
    }
    std::fs::create_dir_all(&target)
        .map_err(|e| format!("Création du dossier local impossible : {e}"))?;
    // Return a clean display path without Windows \\?\ verbatim prefix
    let display_path = parent_path.join(&clean_name);
    let suggested = slugify_project_name(&clean_name);
    Ok(json!({
        "ok": true,
        "path": display_path.to_string_lossy().to_string(),
        "name": clean_name,
        "suggested_name": suggested
    }))
}

#[tauri::command]
async fn pick_local_folder() -> Result<Value, String> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Choisir un dossier sur ton PC")
        .pick_folder()
        .await;
    let Some(handle) = picked else {
        return Ok(json!({ "cancelled": true }));
    };
    let path = handle.path().to_path_buf();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "projet-nova".to_string());
    let suggested = slugify_project_name(&name);
    let to_read=path.clone();
    let scan=tokio::task::spawn_blocking(move||scan_local_folder(&to_read,true)).await.map_err(|e|e.to_string())?;
    let files = scan.files;
    let skipped = scan.skipped;
    Ok(json!({
        "cancelled": false,
        "path": path.to_string_lossy().to_string(),
        "name": name,
        "suggested_name": suggested,
        "file_count": files.len(),
        "skipped_count": skipped.len()
    }))
}

#[tauri::command]
async fn fingerprint_local_folder(folder_path: String) -> Result<Value, String> {
    tokio::task::spawn_blocking(move || local_stamp(folder_path)).await.map_err(|e| e.to_string())?
}

fn local_stamp(folder_path: String) -> Result<Value, String> {
    let root = std::path::PathBuf::from(folder_path.trim());
    if !root.is_dir() {
        return Ok(json!({"exists": false, "file_count": 0, "fingerprint": "DELETED"}));
    }
    let Ok(canon_root) = std::fs::canonicalize(&root) else {
        return Ok(json!({"exists": false, "file_count": 0, "fingerprint": "DELETED"}));
    };
    let mut entries: Vec<String> = Vec::new();
    let mut stack = vec![(canon_root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() || sync_guard::linked(&p) {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            if is_sensitive_local_name(&name) { continue; }
            if ft.is_dir() && !is_ignored_local_dir(&name) {
                stack.push((p, depth + 1));
            } else if ft.is_file() {
                let rel = p
                    .strip_prefix(&canon_root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let meta = ent.metadata().ok();
                let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
                let mtime = meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                entries.push(format!("{rel}|{len}|{mtime}"));
            }
        }
    }
    entries.sort();
    let count = entries.len();
    // FNV-1a 64-bit fast fingerprint (zero extra crate needed!)
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for item in &entries {
        for &b in item.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Ok(json!({
        "exists": true,
        "file_count": count,
        "fingerprint": format!("{count}:{h:016x}")
    }))
}

static SYNC_LOCK: Mutex<()> = Mutex::const_new(());

fn transfer_bytes(item:&Value)->Result<Vec<u8>,String>{
    let data=item["content"].as_str().ok_or("Contenu manquant")?;
    match item["encoding"].as_str(){
        Some("base64")=>base64_decode_bytes(data),
        Some("utf8")=>Ok(data.as_bytes().to_vec()),
        _=>Err("Format de transfert inconnu".into())
    }
}

async fn sync_versions(app:&AppHandle,state:&State<'_,DesktopState>,project:&str,root:&std::path::Path)
    ->Result<sync_guard::Versions,String>{
    let dir=app.path().app_local_data_dir().map_err(|e|e.to_string())?.join("file-versions");
    let profile=state.profile.lock().await;
    sync_guard::Versions::load(dir,&format!("{}\n{}\n{}\n{}\n{}\n{}",profile.mode,profile.base_url,profile.ssh_host,profile.ssh_port,project,root.display()))
}

async fn resolve_conflicts(conflicts:&[String],interactive:bool,direction:&str)->Result<(),String>{
    if conflicts.is_empty(){return Ok(());}
    let sample=conflicts.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
    let error=format!("Conflit · {} fichier(s) · {sample}. Ouvre Projets et choisis le sens de copie.",conflicts.len());
    if interactive {
        let message=format!("{direction}\nDeux versions différentes ou un fichier retiré.\n{}\nRemplacer ces fichiers dans la destination ? Les autres fichiers sont conservés.",conflicts.join("\n"));
        let answer=rfd::AsyncMessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Nova · Résoudre les conflits")
            .set_description(message)
            .set_buttons(rfd::MessageButtons::OkCancelCustom("Remplacer".into(),"Annuler".into()))
            .show().await;
        if answer==rfd::MessageDialogResult::Custom("Remplacer".into()) || answer==rfd::MessageDialogResult::Ok {
            return Ok(());
        }
    }
    Err(error)
}

#[tauri::command]
async fn import_local_folder(
    app:AppHandle,
    state: State<'_, DesktopState>,
    folder_path: String,
    project_id: String,
    create_if_missing: Option<bool>,
    interactive: Option<bool>,
    sync_deletes: Option<bool>,
) -> Result<Value, String> {
    use sync_guard::{Change,DeleteAction,digest};
    let _guard=SYNC_LOCK.lock().await;
    let root=std::fs::canonicalize(folder_path.trim()).map_err(|_|"Dossier PC inaccessible. Projet VPS préservé.")?;
    if !root.is_dir() {return Err("Dossier PC indisponible.".into());}
    let creating=create_if_missing.unwrap_or(false);
    let project=if creating {slugify_project_name(&project_id)} else {project_id};
    let c=current_client(&state).await?;
    let mut versions=sync_versions(&app,&state,&project,&root).await?;
    let scan_root=root.clone();
    let scan=tokio::task::spawn_blocking(move||scan_local_folder(&scan_root,true)).await.map_err(|e|e.to_string())?;
    if creating {
        c.create_project(&project,true).await.map_err(|e|e.to_string())?;
    }
    if scan.files.is_empty() && !scan.existing_paths.is_empty(){
        return Err("Aucun fichier compatible avec les limites de transfert. Projet VPS préservé.".into());
    }
    let propagate_deletes=sync_deletes==Some(true) && !creating;
    if scan.files.is_empty() && (!propagate_deletes || !versions.has_baseline()) {
        return Ok(json!({"ok":true,"project_id":project,"empty_folder":true,"local_skipped_count":scan.skipped.len(),"imported_count":0,"deleted_count":0,"wiped_clean":false}));
    }
    let exported=c.export_project_files(&project).await.map_err(|e|e.to_string())?;
    let files=exported["files"].as_array().ok_or("Inventaire VPS absent. Transfert annulé.")?;
    let partial=exported["skipped_count"].as_u64().unwrap_or(1)>0;
    let mut remote=HashMap::new();
    for item in files {
        let rel=item["path"].as_str().ok_or("Chemin VPS absent")?;
        if remote.insert(rel.to_lowercase(),(rel.to_owned(),digest(&transfer_bytes(item)?))).is_some(){
            return Err(format!("Deux noms incompatibles avec Windows · {rel}"));
        }
    }
    let local_lower:std::collections::HashSet<String>=scan.existing_paths.iter().map(|p|p.to_lowercase()).collect();
    let mut conflicts=vec![];
    let mut delta=vec![];
    let mut recorded=vec![];
    for item in scan.files {
        let rel=item["path"].as_str().ok_or("Chemin PC absent")?;
        safe_local_subpath(&root,rel)?;
        let src=digest(&transfer_bytes(&item)?);
        let target=remote.get(&rel.to_lowercase());
        if target.is_some_and(|(path,_)|path.as_str()!=rel){return Err(format!("Majuscules différentes sur le VPS · {rel}"));}
        if target.is_none() && partial {return Err(format!("Export VPS incomplet. Impossible de comparer {rel}."));}
        let action=versions.compare(rel,&src,target.map(|(_,v)|v.as_str()));
        if action==Change::KeepDest {continue;}
        recorded.push((rel.to_owned(),src));
        if action==Change::Conflict {conflicts.push(rel.to_owned());}
        if action!=Change::Same {delta.push(item);}
    }
    let mut keep_paths:Vec<String>=scan.existing_paths.clone();
    let mut to_delete:Vec<String>=vec![];
    if propagate_deletes && !partial && versions.has_baseline() {
        for (lower,(orig_rel,remote_hash)) in &remote {
            if local_lower.contains(lower) {continue;}
            match versions.compare_delete(orig_rel,remote_hash) {
                DeleteAction::Keep => keep_paths.push(orig_rel.clone()),
                DeleteAction::Delete => to_delete.push(orig_rel.clone()),
                DeleteAction::Conflict => {
                    conflicts.push(format!("{orig_rel} (supprimé PC / modifié VPS)"));
                    to_delete.push(orig_rel.clone());
                }
            }
        }
    }
    resolve_conflicts(&conflicts,interactive==Some(true),&format!("PC → VPS · {project}")).await?;
    let count=delta.len();
    let prune=!to_delete.is_empty();
    let mut deleted_count=0u64;
    let mut wiped_clean=false;
    let mut vps_backups_purged=false;
    let mut threads_purged=0u64;
    if count>0 || prune {
        if !conflicts.is_empty() && c.export_project_files(&project).await.map_err(|e|e.to_string())?!=exported {
            return Err("Le projet a changé pendant la confirmation. Relance la comparaison.".into());
        }
        let res=c.import_project_files_with_sync(&project,json!(delta),prune,&keep_paths).await.map_err(|e|e.to_string())?;
        if res["imported_count"].as_u64()!=Some(count as u64) {
            return Err("Transfert partiel. Vérifie les fichiers écartés dans le projet et relance la synchronisation.".into());
        }
        deleted_count=res["deleted_count"].as_u64().unwrap_or(to_delete.len() as u64);
        wiped_clean=res["wiped_clean"].as_bool().unwrap_or(false);
        vps_backups_purged=res["vps_backups_purged"].as_bool().unwrap_or(false);
        threads_purged=res["threads_purged"].as_u64().unwrap_or(0);
    } else if scan.existing_paths.is_empty() && remote.is_empty() && versions.has_baseline() {
        versions.clear();
        versions.save()?;
        return Ok(json!({"ok":true,"project_id":project,"empty_folder":true,"local_skipped_count":scan.skipped.len(),"imported_count":0,"deleted_count":0,"wiped_clean":false}));
    }
    for (rel,src) in recorded {versions.record(&rel,src);}
    for rel in &to_delete {versions.forget(rel);}
    if wiped_clean {versions.clear();}
    versions.save()?;
    Ok(json!({"ok":true,"project_id":project,"local_skipped_count":scan.skipped.len(),"imported_count":count,"deleted_count":deleted_count,"wiped_clean":wiped_clean,"vps_backups_purged":vps_backups_purged,"threads_purged":threads_purged}))
}

#[tauri::command]
async fn sync_project_to_local_folder(
    app:AppHandle,
    state: State<'_, DesktopState>,
    project_id: String,
    folder_path: String,
    interactive: Option<bool>,
    sync_deletes: Option<bool>,
) -> Result<Value, String> {
    use sync_guard::{Change,DeleteAction,digest};
    let _guard=SYNC_LOCK.lock().await;
    let root=std::fs::canonicalize(folder_path.trim()).map_err(|_|"Dossier PC inaccessible. Transfert suspendu.")?;
    if !root.is_dir(){return Err("Le dossier local cible n’existe pas.".into());}
    let mut versions=sync_versions(&app,&state,&project_id,&root).await?;
    let c=current_client(&state).await?;
    let exported=c.export_project_files(&project_id).await.map_err(|e|e.to_string())?;
    let files=exported["files"].as_array().ok_or("Export VPS incomplet.")?;
    let mut skipped=exported["skipped_count"].as_u64().unwrap_or(0);
    let mut conflicts=vec![];
    let mut delta=vec![];
    let mut recorded=vec![];
    let mut seen=std::collections::HashSet::new();
    for item in files {
        let rel=item["path"].as_str().ok_or("Chemin VPS absent")?;
        if !seen.insert(rel.to_lowercase()){return Err(format!("Deux noms incompatibles avec Windows · {rel}"));}
        let Ok(dest)=safe_local_subpath(&root,rel) else {skipped+=1; continue;};
        let raw=transfer_bytes(item)?;
        let src=digest(&raw);
        let old=sync_guard::current(&dest).map_err(|e|format!("{rel} · {e}"))?;
        let action=versions.compare(rel,&src,old.as_deref());
        if action==Change::KeepDest {continue;}
        recorded.push((rel.to_owned(),src));
        if action==Change::Conflict {conflicts.push(rel.to_owned());}
        if action!=Change::Same {delta.push((rel,old,raw));}
    }
    let mut local_deletes:Vec<(String,String)>=vec![];
    if sync_deletes==Some(true) && skipped==0 && versions.has_baseline() {
        let scan_root=root.clone();
        let local_scan=tokio::task::spawn_blocking(move||scan_local_folder(&scan_root,false)).await.map_err(|e|e.to_string())?;
        for rel in local_scan.existing_paths {
            if seen.contains(&rel.to_lowercase()) {continue;}
            let Ok(dest)=safe_local_subpath(&root,&rel) else {continue;};
            let Ok(Some(local_hash))=sync_guard::current(&dest) else {continue;};
            match versions.compare_delete(&rel,&local_hash) {
                DeleteAction::Keep => {}
                DeleteAction::Delete => local_deletes.push((rel,local_hash)),
                DeleteAction::Conflict => {
                    conflicts.push(format!("{rel} (supprimé VPS / modifié PC)"));
                    local_deletes.push((rel,local_hash));
                }
            }
        }
    }
    resolve_conflicts(&conflicts,interactive==Some(true),&format!("VPS → PC · {project_id}")).await?;
    for (rel,old,raw) in &delta {
        let dest=safe_local_subpath(&root,rel)?;
        sync_guard::replace(&dest,raw,old.as_deref(),true).map_err(|e|format!("{rel} · {e}"))?;
    }
    let mut deleted_count=0usize;
    for (rel,expected) in &local_deletes {
        let dest=safe_local_subpath(&root,rel)?;
        if sync_guard::remove_if_unchanged(&root,&dest,expected).map_err(|e|format!("{rel} · {e}"))? {
            deleted_count+=1;
        }
    }
    for (rel,src) in recorded {versions.record(&rel,src);}
    for (rel,_) in &local_deletes {versions.forget(rel);}
    versions.save()?;
    Ok(json!({"ok":true,"project_id":project_id,"folder_path":folder_path,
        "written_count":delta.len(),"deleted_count":deleted_count,"skipped_count":skipped}))
}

#[tauri::command]
fn open_local_folder(folder_path: String) -> Result<Value, String> {
    let root = std::path::PathBuf::from(folder_path.trim());
    if !root.is_dir() {
        return Err("Le dossier local n'existe pas.".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        std::process::Command::new("explorer.exe")
            .arg(&root)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&root).spawn();
    }
    Ok(json!({ "ok": true, "path": root.to_string_lossy().to_string() }))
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
async fn api_get_mission(state: State<'_, DesktopState>, job_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.get_mission(&job_id).await.map_err(|e| e.to_string())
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
async fn api_delete_mission(state: State<'_, DesktopState>, job_id: String) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.delete_mission(&job_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn api_clear_missions(
    state: State<'_, DesktopState>,
    project_id: Option<String>,
    only_failed: Option<bool>,
) -> Result<Value, String> {
    let c = current_client(&state).await?;
    c.clear_missions(project_id.as_deref(), only_failed.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())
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

async fn ensure_local_preview_server(state: &State<'_, DesktopState>) -> Result<u16, String> {
    let mut guard = state.preview_server_port.lock().await;
    if let Some(p) = *guard {
        return Ok(p);
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Serveur HTTP local impossible : {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let store = Arc::clone(&state.preview_html_store);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else { return; };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let raw_path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let clean_path = raw_path.split('?').next().unwrap_or("/");
                if clean_path == "/favicon.ico" {
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let key = clean_path.trim_start_matches("/preview/");
                let html_opt = store.read().ok().and_then(|m| m.get(key).cloned());
                if let Some(html) = html_opt {
                    let body = html.as_bytes();
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else {
                    let msg = b"<!doctype html><html><body style='background:#0d0e11;color:#9aa2b2;font-family:sans-serif;padding:24px'>Page Nova introuvable.</body></html>";
                    let hdr = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        msg.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(msg).await;
                }
            });
        }
    });
    *guard = Some(port);
    Ok(port)
}

#[tauri::command]
async fn serve_nova_preview(
    state: State<'_, DesktopState>,
    project_id: String,
    entry: String,
    bundled_html: String,
) -> Result<Value, String> {
    if bundled_html.len() > 6 * 1024 * 1024 {
        return Err("Preview trop volumineuse (> 6 Mo).".into());
    }
    let clean = |s: &str| -> String {
        let out: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .take(64)
            .collect();
        if out.is_empty() { "index.html".into() } else { out }
    };
    let port = ensure_local_preview_server(&state).await?;
    let key = format!("{}/{}", clean(&project_id), clean(&entry));
    if let Ok(mut map) = state.preview_html_store.write() {
        if map.len() > 24 {
            map.clear();
        }
        map.insert(key.clone(), bundled_html);
    }
    let url = format!("http://127.0.0.1:{port}/preview/{key}");
    Ok(json!({ "ok": true, "url": url, "port": port }))
}

#[tauri::command]
async fn open_nova_browser(
    app: AppHandle,
    url: String,
    title: Option<String>,
) -> Result<Value, String> {
    let trimmed = url.trim();
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("URL invalide : {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("Schéma URL non autorisé : {}", parsed.scheme()));
    }
    let win_title = title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("Nova Browser — {}", parsed.host_str().unwrap_or("Preview")));
    if let Some(existing) = app.get_webview_window("nova-browser") {
        let _ = existing.set_title(&win_title);
        let _ = existing.navigate(parsed);
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(json!({ "ok": true, "reused": true, "url": trimmed }));
    }
    WebviewWindowBuilder::new(&app, "nova-browser", WebviewUrl::External(parsed))
        .title(&win_title)
        .inner_size(1280.0, 860.0)
        .min_inner_size(720.0, 520.0)
        .resizable(true)
        .build()
        .map_err(|e| format!("Impossible d'ouvrir la fenêtre Nova Browser : {e}"))?;
    Ok(json!({ "ok": true, "reused": false, "url": trimmed }))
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
        preview_server_port: Mutex::new(None),
        preview_html_store: Arc::new(RwLock::new(HashMap::new())),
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
            if win.label() == "main" && matches!(ev, tauri::WindowEvent::Destroyed) {
                let st = win.state::<DesktopState>();
                st.tunnel.stop_sync();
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
            get_default_desktop_dir,
            create_local_project_folder,
            pick_local_folder,
            import_local_folder,
            fingerprint_local_folder,
            sync_project_to_local_folder,
            open_local_folder,
            api_export_audit_md,
            run_one_click_diagnostic,
            get_app_version,
            api_list_missions,
            api_get_mission,
            api_start_mission,
            api_cancel_mission,
            api_delete_mission,
            api_clear_missions,
            api_approve_mission,
            api_rollback_mission,
            api_stop_chat,
            api_stream_chat,
            api_stream_chat_assist,
            api_web_search,
            api_project_preview,
            open_preview_in_browser,
            serve_nova_preview,
            open_nova_browser,
            check_signed_update,
            install_signed_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running Nova Desktop");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify_and_local_folder_guards() {
        assert_eq!(slugify_project_name("Nouveau dossier"), "nouveau-dossier");
        assert_eq!(slugify_project_name("  Mon Site Été 2026! "), "mon-site-ete-2026");
        assert_eq!(slugify_project_name("..."), "projet-nova");
        assert!(is_sensitive_local_name(".env"));
        assert!(is_sensitive_local_name("server.pem"));
        assert!(!is_sensitive_local_name("index.html"));
        let sample = b"\xFF\xD8\xFF\xE0hello";
        let enc = base64_encode_bytes(sample);
        assert_eq!(base64_decode_bytes(&enc).unwrap(), sample);
        let tmp = std::env::temp_dir();
        let canon = std::fs::canonicalize(&tmp).unwrap();
        assert!(safe_local_subpath(&canon, "assets/ref-1.jpg").is_ok());
        assert!(safe_local_subpath(&canon, "../escape.txt").is_err());
        assert_eq!(sanitize_local_folder_name("  Mon Site Web  ").unwrap(), "Mon Site Web");
        assert!(sanitize_local_folder_name("bad/name").is_err());
        assert!(sanitize_local_folder_name("..").is_err());
    }

    #[test]
    fn test_scan_local_folder_preserves_wasm_and_keep_paths() {
        let dir = std::env::temp_dir().join(format!("nova_sync_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("index.html"), "<html>ok</html>").unwrap();
        std::fs::write(dir.join("game.wasm"), b"\x00asm\x01\x00\x00\x00").unwrap();
        std::fs::write(dir.join("blob.bin"), b"\x00\x01\x02\x03").unwrap();
        let scan = scan_local_folder(&dir, true);
        let (files, skipped, existing) = (scan.files, scan.skipped, scan.existing_paths);
        assert!(existing.contains(&"index.html".to_string()));
        assert!(existing.contains(&"game.wasm".to_string()));
        assert!(existing.contains(&"blob.bin".to_string()));
        assert!(files.iter().any(|f| f["path"] == "game.wasm" && f["encoding"] == "base64"));
        assert!(skipped.iter().any(|f| f["path"] == "blob.bin"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
