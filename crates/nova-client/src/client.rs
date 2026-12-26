use crate::types::*;
use futures_util::StreamExt;
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::watch;


/// Preserve UTF-8 bytes split between HTTP chunks, especially in French text.
#[derive(Default)]
struct EventLines(Vec<u8>);

impl EventLines {
    fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }
    fn next_line(&mut self) -> Option<String> {
        let newline = self.0.iter().position(|&b| b == b'\n')?;
        let text = String::from_utf8_lossy(&self.0[..newline]).trim().to_owned();
        self.0.drain(..=newline);
        Some(text)
    }
}

#[derive(Debug, Error)]
pub enum NovaError {
    #[error("Erreur réseau HTTP: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Authentification refusée (HTTP 401/403)")]
    Unauthorized,
    #[error("Erreur API HTTP {status}: {body}")]
    Api { status: u16, body: String },
    #[error("JSON invalide: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Opération annulée")]
    Cancelled,
    #[error("Non supporté: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct NovaClientConfig {
    pub base_url: String,
    pub token: String,
    pub max_retries: u32,
}

#[derive(Clone)]
pub struct NovaClient {
    base_url: String,
    token: String,
    max_retries: u32,
    http: reqwest::Client,
    stream_http: reqwest::Client,
}

impl NovaClient {
    pub fn new(cfg: NovaClientConfig) -> Result<Self, NovaError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .user_agent("Nova-Client/1.4.0")
            .build()?;
        let stream_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent("Nova-Client/1.4.0")
            .build()?;
        Ok(Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            token: cfg.token,
            max_retries: cfg.max_retries.min(5),
            http,
            stream_http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn send_with_retry<F, Fut>(&self, mut make_req: F) -> Result<reqwest::Response, NovaError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
    {
        let mut attempt = 0u32;
        loop {
            match make_req().await {
                Ok(resp) => {
                    let st = resp.status();
                    if st == StatusCode::UNAUTHORIZED || st == StatusCode::FORBIDDEN {
                        return Err(NovaError::Unauthorized);
                    }
                    if (st.is_server_error() || st == StatusCode::TOO_MANY_REQUESTS) && attempt < self.max_retries {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(300 * u64::from(attempt))).await;
                        continue;
                    }
                    if !st.is_success() {
                        let body = resp.text().await.unwrap_or_default();
                        return Err(NovaError::Api {
                            status: st.as_u16(),
                            body,
                        });
                    }
                    return Ok(resp);
                }
                Err(e) if attempt < self.max_retries && (e.is_connect() || e.is_timeout()) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(300 * u64::from(attempt))).await;
                }
                Err(e) => return Err(NovaError::Http(e)),
            }
        }
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, NovaError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .send_with_retry(|| self.http.get(&url).bearer_auth(&self.token).send())
            .await?;
        let text = resp.text().await?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn post_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, NovaError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .send_with_retry(|| self.http.post(&url).bearer_auth(&self.token).json(body).send())
            .await?;
        let text = resp.text().await?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn put_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, NovaError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .send_with_retry(|| self.http.put(&url).bearer_auth(&self.token).json(body).send())
            .await?;
        let text = resp.text().await?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, NovaError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .send_with_retry(|| self.http.delete(&url).bearer_auth(&self.token).send())
            .await?;
        let text = resp.text().await?;
        Ok(serde_json::from_str(&text)?)
    }

    pub async fn health(&self) -> Result<(HealthResponse, u64), NovaError> {
        let start = Instant::now();
        let url = format!("{}/health", self.base_url);
        let resp = self.send_with_retry(|| self.http.get(&url).send()).await?;
        let data: HealthResponse = serde_json::from_str(&resp.text().await?)?;
        Ok((data, start.elapsed().as_millis() as u64))
    }

    pub async fn models(&self) -> Result<ModelsResponse, NovaError> {
        self.get_json("/api/models").await
    }

    pub async fn models_status(&self, refresh: bool, probe_all: bool) -> Result<ModelsStatusResponse, NovaError> {
        let mut qs = Vec::new();
        if refresh {
            qs.push("refresh=1");
        }
        if probe_all {
            qs.push("probe=free");
        }
        let path = if qs.is_empty() {
            "/api/models/status".to_string()
        } else {
            format!("/api/models/status?{}", qs.join("&"))
        };
        self.get_json(&path).await
    }

    pub async fn projects(&self) -> Result<ProjectsResponse, NovaError> {
        self.get_json("/api/projects").await
    }

    pub async fn create_project(&self, name: &str, init_git: bool) -> Result<Value, NovaError> {
        self.post_json("/api/projects", &json!({"name": name, "init_git": init_git}))
            .await
    }

    // --- Persistent Threads (PostgreSQL) ---

    pub async fn list_threads(
        &self,
        project_id: Option<&str>,
        mode: Option<&str>,
    ) -> Result<ThreadsListResponse, NovaError> {
        let mut qs = Vec::new();
        if let Some(p) = project_id.filter(|s| !s.trim().is_empty()) {
            qs.push(format!("project_id={}", encode_q(p)));
        }
        if let Some(m) = mode.filter(|s| !s.trim().is_empty()) {
            qs.push(format!("mode={}", encode_q(m)));
        }
        let path = if qs.is_empty() {
            "/api/threads".to_string()
        } else {
            format!("/api/threads?{}", qs.join("&"))
        };
        self.get_json(&path).await
    }

    pub async fn create_thread(
        &self,
        project_id: &str,
        title: &str,
        model: &str,
        mode: &str,
    ) -> Result<Value, NovaError> {
        self.post_json(
            "/api/threads",
            &json!({"project_id": project_id, "title": title, "model": model, "mode": mode}),
        )
        .await
    }

    pub async fn get_thread(&self, thread_id: &str) -> Result<ThreadDetailResponse, NovaError> {
        self.get_json(&format!("/api/threads/{thread_id}")).await
    }

    pub async fn delete_thread(&self, thread_id: &str) -> Result<Value, NovaError> {
        self.delete_json(&format!("/api/threads/{thread_id}")).await
    }

    pub async fn add_thread_message(
        &self,
        thread_id: &str,
        role: &str,
        content: &str,
        model_used: Option<&str>,
        fallback_used: bool,
    ) -> Result<Value, NovaError> {
        self.post_json(
            &format!("/api/threads/{thread_id}/messages"),
            &json!({
                "role": role,
                "content": content,
                "model_used": model_used,
                "fallback_used": fallback_used
            }),
        )
        .await
    }

    // --- Missions & Workspace ---

    pub async fn list_missions(&self) -> Result<MissionsListResponse, NovaError> {
        self.get_json("/api/missions").await
    }

    pub async fn create_mission(&self, req: &CreateMissionRequest) -> Result<CreateMissionResponse, NovaError> {
        let body = serde_json::to_value(req)?;
        self.post_json("/api/missions", &body).await
    }

    pub async fn get_mission(&self, job_id: &str) -> Result<Value, NovaError> {
        self.get_json(&format!("/api/missions/{job_id}")).await
    }

    pub async fn cancel_mission(&self, job_id: &str) -> Result<Value, NovaError> {
        self.post_json(&format!("/api/missions/{job_id}/cancel"), &json!({}))
            .await
    }

    pub async fn approve_mission(&self, job_id: &str, approval_id: &str, approved: bool) -> Result<Value, NovaError> {
        self.post_json(
            &format!("/api/missions/{job_id}/approve"),
            &json!({"approval_id": approval_id, "approved": approved}),
        )
        .await
    }

    pub async fn rollback_mission(&self, job_id: &str) -> Result<Value, NovaError> {
        self.post_json(&format!("/api/missions/{job_id}/rollback"), &json!({}))
            .await
    }

    pub async fn delete_mission(&self, job_id: &str) -> Result<Value, NovaError> {
        self.delete_json(&format!("/api/missions/{job_id}")).await
    }

    pub async fn clear_missions(
        &self,
        project_id: Option<&str>,
        only_failed: bool,
    ) -> Result<Value, NovaError> {
        self.post_json(
            "/api/missions/clear",
            &json!({"project_id": project_id, "only_failed": only_failed}),
        )
        .await
    }

    pub async fn workspace_tree(&self, path: &str) -> Result<ToolOutput, NovaError> {
        self.get_json(&format!("/api/workspace/tree?path={}", encode_q(path)))
            .await
    }

    pub async fn workspace_repo_map(&self, path: &str) -> Result<ToolOutput, NovaError> {
        self.get_json(&format!("/api/workspace/repo_map?path={}", encode_q(path)))
            .await
    }

    pub async fn workspace_file(&self, path: &str) -> Result<ToolOutput, NovaError> {
        self.get_json(&format!("/api/workspace/file?path={}", encode_q(path)))
            .await
    }

    pub async fn workspace_search(&self, payload: Value) -> Result<ToolOutput, NovaError> {
        self.post_json("/api/workspace/search", &payload).await
    }

    pub async fn workspace_exec(&self, payload: Value) -> Result<ToolOutput, NovaError> {
        self.post_json("/api/workspace/exec", &payload).await
    }

    pub async fn activity(&self, limit: usize) -> Result<Value, NovaError> {
        self.get_json(&format!("/api/activity?limit={limit}")).await
    }

    pub async fn plugins(&self) -> Result<Value, NovaError> {
        self.get_json("/api/plugins").await
    }

    pub async fn run_plugin(&self, name: &str, path: &str) -> Result<ToolOutput, NovaError> {
        self.post_json(&format!("/api/plugins/{name}"), &json!({"path": path}))
            .await
    }

    pub async fn observability(&self) -> Result<Value, NovaError> {
        self.get_json("/api/observability").await
    }

    pub async fn observability_projects(&self) -> Result<Value, NovaError> {
        self.get_json("/api/observability/projects").await
    }

    pub async fn diagnostic(&self) -> Result<Value, NovaError> {
        self.get_json("/api/diagnostic").await
    }

    // --- NOVA.md, Git Commit, Import & Audit Export ---

    pub async fn get_nova_md(&self, project: &str) -> Result<Value, NovaError> {
        self.get_json(&format!("/api/projects/{}/nova-md", encode_q(project)))
            .await
    }

    pub async fn save_nova_md(&self, project: &str, content: &str) -> Result<Value, NovaError> {
        self.put_json(
            &format!("/api/projects/{}/nova-md", encode_q(project)),
            &json!({"content": content}),
        )
        .await
    }

    pub async fn generate_nova_md(&self, project: &str, save: bool) -> Result<Value, NovaError> {
        self.post_json(
            &format!("/api/projects/{}/nova-md/generate", encode_q(project)),
            &json!({"save": save}),
        )
        .await
    }

    pub async fn git_status(&self, project: &str) -> Result<Value, NovaError> {
        self.get_json(&format!("/api/projects/{}/git/status", encode_q(project)))
            .await
    }

    pub async fn git_commit(
        &self,
        project: &str,
        message: &str,
        files: &[String],
        confirm: bool,
    ) -> Result<Value, NovaError> {
        self.post_json(
            &format!("/api/projects/{}/git/commit", encode_q(project)),
            &json!({"message": message, "files": files, "confirm": confirm}),
        )
        .await
    }

    pub async fn import_project_files(&self, project: &str, files: Value) -> Result<Value, NovaError> {
        self.import_project_files_with_prune(project, files, false)
            .await
    }

    pub async fn delete_project(&self, project: &str) -> Result<Value, NovaError> {
        self.delete_json(&format!("/api/projects/{}", encode_q(project)))
            .await
    }

    pub async fn import_project_files_with_prune(
        &self,
        project: &str,
        files: Value,
        prune: bool,
    ) -> Result<Value, NovaError> {
        self.import_project_files_with_sync(project, files, prune, &[])
            .await
    }

    pub async fn import_project_files_with_sync(
        &self,
        project: &str,
        files: Value,
        prune: bool,
        keep_paths: &[String],
    ) -> Result<Value, NovaError> {
        self.post_json(
            &format!("/api/projects/{}/import", encode_q(project)),
            &json!({
                "files": files,
                "prune": prune,
                "keep_nova_md": !prune,
                "keep_paths": keep_paths
            }),
        )
        .await
    }

    pub async fn export_project_files(&self, project: &str) -> Result<Value, NovaError> {
        self.get_json(&format!("/api/projects/{}/export", encode_q(project)))
            .await
    }

    pub async fn export_audit_markdown(&self, project: &str) -> Result<String, NovaError> {
        let url = format!("{}/api/projects/{}/audit/export", self.base_url, encode_q(project));
        let resp = self
            .send_with_retry(|| self.http.get(&url).bearer_auth(&self.token).send())
            .await?;
        Ok(resp.text().await?)
    }

    // --- Free Web Search, Sandboxed Preview & Nova Chat Assist (v0.8.0) ---

    pub async fn web_search(&self, query: &str, max_results: usize) -> Result<Value, NovaError> {
        self.post_json(
            "/api/web/search",
            &json!({"query": query, "max_results": max_results.clamp(1, 8), "lang": "fr"}),
        )
        .await
    }

    pub async fn project_preview(&self, project: &str, entry: Option<&str>) -> Result<Value, NovaError> {
        let path = match entry.map(str::trim).filter(|s| !s.is_empty()) {
            Some(e) => format!("/api/projects/{}/preview?entry={}", encode_q(project), encode_q(e)),
            None => format!("/api/projects/{}/preview", encode_q(project)),
        };
        self.get_json(&path).await
    }

    /// Streams SSE from `/api/chat/assist` (Nova Chat read-only conversational mode with free web search & web_fetch).
    pub async fn stream_chat_assist<F, M, S>(
        &self,
        req: &ChatAssistRequest,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut on_status: S,
        mut on_meta: M,
        mut on_delta: F,
    ) -> Result<ChatAssistResult, NovaError>
    where
        F: FnMut(&str) + Send,
        M: FnMut(&ChatAssistMeta) + Send,
        S: FnMut(&str) + Send,
    {
        let url = format!("{}/api/chat/assist", self.base_url);
        let resp = self
            .stream_http
            .post(&url)
            .bearer_auth(&self.token)
            .json(req)
            .send()
            .await?;
        if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
            return Err(NovaError::Unauthorized);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(NovaError::Api { status, body });
        }

        let mut meta = ChatAssistMeta {
            agent: "Nova Chat".into(),
            mode: "chat".into(),
            requested_model: req.model.clone().unwrap_or_else(|| "fast-free".into()),
            actual_model: String::new(),
            write_tools_enabled: false,
            exec_enabled: false,
            ..Default::default()
        };

        let mut stream = resp.bytes_stream();
        let mut buf = EventLines::default();
        let mut full = String::new();

        loop {
            let next_chunk = if let Some(rx) = cancel_rx.as_mut() {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            return Err(NovaError::Cancelled);
                        }
                        continue;
                    }
                    c = stream.next() => c
                }
            } else {
                stream.next().await
            };

            let Some(item) = next_chunk else { break };
            let bytes = item?;
            buf.push(&bytes);
            while let Some(line) = buf.next_line() {
                let Some(payload) = line.strip_prefix("data: ") else { continue };
                if payload == "[DONE]" {
                    return Ok(ChatAssistResult { content: full, meta });
                }
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    if let Some(st) = v.get("nova_status").and_then(|s| s.as_str()) {
                        on_status(st);
                        continue;
                    }
                    if let Some(nm) = v.get("nova_meta")
                        && let Ok(parsed) = serde_json::from_value::<ChatAssistMeta>(nm.clone())
                    {
                        meta = parsed;
                        on_meta(&meta);
                        continue;
                    }
                    if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                        full.push_str(delta);
                        on_delta(delta);
                    }
                }
            }
        }
        Ok(ChatAssistResult { content: full, meta })
    }

    /// Streams SSE chunks from `/api/chat/stream`, returning content + real responding model / fallback metadata.
    pub async fn stream_chat_with_meta<F, M>(
        &self,
        req: &ChatStreamRequest,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut on_meta: M,
        mut on_delta: F,
    ) -> Result<ChatStreamResult, NovaError>
    where
        F: FnMut(&str) + Send,
        M: FnMut(&ChatStreamMeta) + Send,
    {
        let url = format!("{}/api/chat/stream", self.base_url);
        let resp = self
            .stream_http
            .post(&url)
            .bearer_auth(&self.token)
            .json(req)
            .send()
            .await?;
        if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
            return Err(NovaError::Unauthorized);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(NovaError::Api { status, body });
        }

        let mut meta = ChatStreamMeta {
            requested_model: resp
                .headers()
                .get("x-nova-requested-model")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(&req.model)
                .to_string(),
            actual_model: resp
                .headers()
                .get("x-nova-actual-model")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(&req.model)
                .to_string(),
            actual_group: String::new(),
            fallback_used: resp
                .headers()
                .get("x-nova-fallback-used")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == "true"),
            fallback_reason: resp
                .headers()
                .get("x-nova-fallback-reason")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
            cost_tier: resp
                .headers()
                .get("x-nova-cost-tier")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
            privacy_tier: resp
                .headers()
                .get("x-nova-privacy-tier")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
            secrets_redacted: resp
                .headers()
                .get("x-nova-secrets-redacted")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            nova_md_loaded: resp
                .headers()
                .get("x-nova-md-loaded")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == "true"),
            context_files_attached: Vec::new(),
            context_files_blocked: Vec::new(),
        };

        let mut stream = resp.bytes_stream();
        let mut buf = EventLines::default();
        let mut full = String::new();

        loop {
            let next_chunk = if let Some(rx) = cancel_rx.as_mut() {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            return Err(NovaError::Cancelled);
                        }
                        continue;
                    }
                    c = stream.next() => c
                }
            } else {
                stream.next().await
            };

            let Some(item) = next_chunk else { break };
            let bytes = item?;
            buf.push(&bytes);
            while let Some(line) = buf.next_line() {
                let Some(payload) = line.strip_prefix("data: ") else { continue };
                if payload == "[DONE]" {
                    return Ok(ChatStreamResult { content: full, meta });
                }
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    if let Some(nm) = v.get("nova_meta")
                        && let Ok(parsed) = serde_json::from_value::<ChatStreamMeta>(nm.clone())
                    {
                        meta = parsed;
                        on_meta(&meta);
                        continue;
                    }
                    if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
                        full.push_str(delta);
                        on_delta(delta);
                    }
                }
            }
        }
        Ok(ChatStreamResult { content: full, meta })
    }

    pub async fn stream_chat<F>(
        &self,
        req: &ChatStreamRequest,
        cancel_rx: Option<watch::Receiver<bool>>,
        on_delta: F,
    ) -> Result<String, NovaError>
    where
        F: FnMut(&str) + Send,
    {
        let res = self.stream_chat_with_meta(req, cancel_rx, |_| {}, on_delta).await?;
        Ok(res.content)
    }

    /// Streams mission SSE events with automatic reconnect until a terminal status or cancellation.
    pub async fn stream_mission_events<F>(
        &self,
        job_id: &str,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut on_event: F,
    ) -> Result<(), NovaError>
    where
        F: FnMut(MissionEvent) + Send,
    {
        let url = format!("{}/api/missions/{job_id}/events", self.base_url);
        let mut reconnects = 0u32;

        loop {
            let resp = match self.stream_http.get(&url).bearer_auth(&self.token).send().await {
                Ok(r) => r,
                Err(e) if reconnects < self.max_retries => {
                    reconnects += 1;
                    tokio::time::sleep(Duration::from_millis(500 * u64::from(reconnects))).await;
                    let _ = e;
                    continue;
                }
                Err(e) => return Err(NovaError::Http(e)),
            };

            if resp.status() == StatusCode::UNAUTHORIZED {
                return Err(NovaError::Unauthorized);
            }
            if !resp.status().is_success() {
                return Err(NovaError::Api {
                    status: resp.status().as_u16(),
                    body: resp.text().await.unwrap_or_default(),
                });
            }

            let mut stream = resp.bytes_stream();
            let mut buf = EventLines::default();
            let mut finished = false;

            loop {
                let next_chunk = if let Some(rx) = cancel_rx.as_mut() {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                return Err(NovaError::Cancelled);
                            }
                            continue;
                        }
                        c = stream.next() => c
                    }
                } else {
                    stream.next().await
                };
                let Some(item) = next_chunk else {
                    break;
                };
                let Ok(bytes) = item else {
                    break;
                };
                buf.push(&bytes);
                while let Some(line) = buf.next_line() {
                    let Some(data) = line.strip_prefix("data: ") else { continue };
                    if let Ok(ev) = serde_json::from_str::<MissionEvent>(data) {
                        let done = matches!(ev.status.as_str(), "completed" | "failed" | "cancelled");
                        on_event(ev);
                        if done {
                            finished = true;
                        }
                    }
                }
                if finished {
                    return Ok(());
                }
            }

            if finished || reconnects >= self.max_retries {
                return Ok(());
            }
            reconnects += 1;
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }
}

fn encode_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspaceBackend;

    #[test]
    fn french_stream_keeps_split_utf8() {
        let mut lines = EventLines::default();
        for b in "data: cœur animé 🐱\r\ndata: [DONE]\n".bytes() {
            lines.push(&[b]);
        }
        assert_eq!(lines.next_line().as_deref(), Some("data: cœur animé 🐱"));
        assert_eq!(lines.next_line().as_deref(), Some("data: [DONE]"));
        assert!(lines.next_line().is_none());
    }

    #[test]
    fn test_query_encoding_and_local_v1_guard() {
        assert_eq!(encode_q("projects/demo/a b.py"), "projects/demo/a%20b.py");
        let local = crate::LocalWorkspaceBackend::new_disabled_v1("C:\\dev");
        assert_eq!(local.mode(), crate::WorkspaceMode::LocalPcReadOnlyPreview);
        assert!(local.require_explicit_approval);
    }

    #[tokio::test]
    async fn test_live_vps_integration_if_configured() {
        let Ok(base_url) = std::env::var("NOVA_LIVE_TEST_URL") else {
            return;
        };
        let token = std::env::var("NOVA_LIVE_TEST_TOKEN").expect("NOVA_LIVE_TEST_TOKEN required");
        let client = NovaClient::new(NovaClientConfig {
            base_url,
            token,
            max_retries: 2,
        })
        .unwrap();

        let (health, ms) = client.health().await.unwrap();
        assert!(health.ok, "health ok (latency={}ms)", ms);

        let models = client.models().await.unwrap();
        assert!(models.data.iter().any(|m| m.id == "fast-local"));
        assert!(models.data.iter().any(|m| m.id == "coder-free"));
        assert!(models.data.iter().any(|m| m.id == "audit-free"));
        assert!(models.data.iter().any(|m| m.id == "fast-free"));

        let st = client.models_status(false, false).await.unwrap();
        assert!(st.ok && !st.models.is_empty());
        assert!(st.models.iter().any(|m| m.id == "coder-free" && m.cost_tier == "free"));

        let proj_obs = client.observability_projects().await.unwrap();
        assert_eq!(proj_obs["ok"], true);

        let diag = client.diagnostic().await.unwrap();
        assert!(diag["version"].as_str().is_some_and(|v| !v.is_empty()));
        let nmd = client.get_nova_md("default").await.unwrap();
        assert_eq!(nmd["ok"], true);

        let projects = client.projects().await.unwrap();
        assert!(projects.ok);

        // Live repo_map check
        let rmap = client.workspace_repo_map("projects").await.unwrap();
        assert!(rmap.ok && rmap.output.contains("Repo Map"));

        // Live persistent PostgreSQL threads CRUD + chat/dev isolation check
        let created_dev = client
            .create_thread("default", "Test Persistance Dev v0.8", "fast-local", "dev")
            .await
            .unwrap();
        let tid_dev = created_dev["thread"]["id"].as_str().unwrap().to_string();
        assert_eq!(created_dev["thread"]["mode"], "dev");
        let created_chat = client
            .create_thread("general", "Test Persistance Chat v0.8", "fast-free", "chat")
            .await
            .unwrap();
        let tid_chat = created_chat["thread"]["id"].as_str().unwrap().to_string();
        assert_eq!(created_chat["thread"]["mode"], "chat");
        client
            .add_thread_message(&tid_dev, "user", "Bonjour Nova", None, false)
            .await
            .unwrap();
        client
            .add_thread_message(&tid_dev, "assistant", "Bonjour !", Some("ollama_chat/qwen2.5-3b-lxc"), false)
            .await
            .unwrap();
        let detail = client.get_thread(&tid_dev).await.unwrap();
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(detail.thread.mode, "dev");
        let list_chat = client.list_threads(None, Some("chat")).await.unwrap();
        assert!(list_chat.threads.iter().any(|t| t.id == tid_chat));
        assert!(!list_chat.threads.iter().any(|t| t.id == tid_dev));
        let list_dev = client.list_threads(Some("default"), Some("dev")).await.unwrap();
        assert!(list_dev.threads.iter().any(|t| t.id == tid_dev));
        assert!(!list_dev.threads.iter().any(|t| t.id == tid_chat));
        client.delete_thread(&tid_dev).await.unwrap();
        client.delete_thread(&tid_chat).await.unwrap();

        // Live streaming chat with real model / fallback metadata check
        let mut streamed = String::new();
        let res = client
            .stream_chat_with_meta(
                &ChatStreamRequest {
                    model: "fast-local".into(),
                    messages: vec![ChatMessage {
                        role: "user".into(),
                        content: "Réponds uniquement OK_NOVA_V07".into(),
                    }],
                    stream: true,
                    project_id: Some("default".into()),
                    eco_mode: Some(true),
                    allow_paid_override: None,
                    context_files: Vec::new(),
                    images: Vec::new(),
                    videos: Vec::new(),
                    video_meta: None,
                },
                None,
                |_| {},
                |d| streamed.push_str(d),
            )
            .await
            .unwrap();
        assert!(!res.content.is_empty() && res.content == streamed);
        assert!(!res.meta.actual_model.is_empty());

        // Live async mission create + SSE stream + immediate cancel
        let created = client
            .create_mission(&CreateMissionRequest {
                objective: "Test annulation nova-client v0.7".into(),
                model: Some("openai/fast-local".into()),
                project_id: "default".into(),
                mode: "plan".into(),
                max_cycles: 1,
                approval_timeout_secs: Some(30),
                eco_mode: Some(true),
                routing_policy: None,
                max_cost_usd: None,
                allow_paid_override: None,
                context_files: Vec::new(),
                dev_history: Vec::new(),
                images: Vec::new(),
                videos: Vec::new(),
                video_meta: None,
            })
            .await
            .unwrap();
        assert!(!created.job_id.is_empty());
        let cancelled = client.cancel_mission(&created.job_id).await.unwrap();
        assert_eq!(cancelled["status"], "cancelled");

        let mut seen_cancelled = false;
        client
            .stream_mission_events(&created.job_id, None, |ev| {
                if ev.status == "cancelled" {
                    seen_cancelled = true;
                }
            })
            .await
            .unwrap();
        assert!(seen_cancelled);
    }
}
