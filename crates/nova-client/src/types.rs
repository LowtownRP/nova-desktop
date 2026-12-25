use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub service: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelItem {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsResponse {
    pub data: Vec<ModelItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatusItem {
    pub id: String,
    #[serde(default)]
    pub configured_model: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub cost_tier: String,
    #[serde(default)]
    pub privacy_tier: String,
    #[serde(default)]
    pub eco_allowed: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub actual_model: String,
    #[serde(default)]
    pub fallback_used: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsStatusResponse {
    pub ok: bool,
    #[serde(default)]
    pub probed_at: String,
    #[serde(default)]
    pub openrouter_active: bool,
    #[serde(default)]
    pub eco_mode_default: bool,
    #[serde(default)]
    pub hard_floor_usd: f64,
    #[serde(default)]
    pub floor_triggered: bool,
    #[serde(default)]
    pub catalog_warnings: Vec<Value>,
    #[serde(default)]
    pub models: Vec<ModelStatusItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub git: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectsResponse {
    pub ok: bool,
    #[serde(default)]
    pub projects: Vec<ProjectInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub model: String,
    #[serde(default = "default_dev_mode")]
    pub mode: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub message_count: i64,
}

fn default_dev_mode() -> String {
    "dev".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub model_used: Option<String>,
    #[serde(default)]
    pub fallback_used: bool,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadsListResponse {
    pub ok: bool,
    #[serde(default)]
    pub threads: Vec<ThreadSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadDetailResponse {
    pub ok: bool,
    pub thread: ThreadSummary,
    #[serde(default)]
    pub messages: Vec<ThreadMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMissionRequest {
    pub objective: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub project_id: String,
    pub mode: String, // "plan" | "approve" | "auto"
    #[serde(default = "default_cycles")]
    pub max_cycles: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_timeout_secs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eco_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_paid_override: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dev_history: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub videos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_meta: Option<serde_json::Value>,
}

fn default_cycles() -> u8 {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMissionResponse {
    pub job_id: String,
    pub status: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionSummary {
    pub job_id: String,
    pub status: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub requested_model: Option<String>,
    #[serde(default)]
    pub actual_model: Option<String>,
    #[serde(default)]
    pub fallback_used: bool,
    #[serde(default)]
    pub cycles_used: u32,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub tokens_estimated: u64,
    #[serde(default)]
    pub estimated_cost_usd: f64,
    #[serde(default)]
    pub rolled_back: bool,
    #[serde(default)]
    pub has_checkpoint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionsListResponse {
    pub ok: bool,
    #[serde(default)]
    pub missions: Vec<MissionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionEvent {
    #[serde(default)]
    pub ts: i64,
    #[serde(rename = "type", default)]
    pub ev_type: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub pending_approval: Option<Value>,
    #[serde(default)]
    pub cycles_used: Option<u32>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub tokens_estimated: Option<u64>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default)]
    pub requested_model: Option<String>,
    #[serde(default)]
    pub actual_model: Option<String>,
    #[serde(default)]
    pub fallback_used: Option<bool>,
    #[serde(default)]
    pub orchestrator_step: Option<Value>,
    #[serde(default)]
    pub preview_entry: Option<String>,
    #[serde(default)]
    pub html_files: Vec<String>,
    #[serde(default)]
    pub preview_bytes: Option<usize>,
    #[serde(default)]
    pub plan_steps: Option<Value>,
    #[serde(default)]
    pub plan_focus: Option<String>,
    #[serde(default)]
    pub qa_screenshot: Option<Value>,
    #[serde(default)]
    pub auto_open_browser: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatStreamRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default = "default_true")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eco_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_paid_override: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub videos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_meta: Option<serde_json::Value>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatStreamMeta {
    pub requested_model: String,
    pub actual_model: String,
    #[serde(default)]
    pub actual_group: String,
    pub fallback_used: bool,
    #[serde(default)]
    pub fallback_reason: String,
    #[serde(default)]
    pub cost_tier: String,
    #[serde(default)]
    pub privacy_tier: String,
    #[serde(default)]
    pub secrets_redacted: usize,
    #[serde(default)]
    pub nova_md_loaded: bool,
    #[serde(default)]
    pub context_files_attached: Vec<String>,
    #[serde(default)]
    pub context_files_blocked: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatStreamResult {
    pub content: String,
    pub meta: ChatStreamMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatAssistRequest {
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_true")]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eco_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_paid_override: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_web_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub videos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_meta: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatAssistMeta {
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub requested_model: String,
    #[serde(default)]
    pub actual_model: String,
    #[serde(default)]
    pub actual_group: String,
    #[serde(default)]
    pub fallback_used: bool,
    #[serde(default)]
    pub fallback_reason: String,
    #[serde(default)]
    pub cost_tier: String,
    #[serde(default)]
    pub privacy_tier: String,
    #[serde(default)]
    pub secrets_redacted: usize,
    #[serde(default)]
    pub web_search_used: bool,
    #[serde(default)]
    pub web_query: String,
    #[serde(default)]
    pub web_engines: Vec<String>,
    #[serde(default)]
    pub web_rate_limited: bool,
    #[serde(default)]
    pub web_warning: String,
    #[serde(default)]
    pub sources: Vec<Value>,
    #[serde(default)]
    pub tools_available: Vec<String>,
    #[serde(default)]
    pub write_tools_enabled: bool,
    #[serde(default)]
    pub exec_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatAssistResult {
    pub content: String,
    pub meta: ChatAssistMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub ok: bool,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub diff: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub lint: Option<Value>,
    #[serde(default)]
    pub meta: Option<Value>,
    #[serde(default)]
    pub data: Option<Value>,
}


#[cfg(test)]
mod video_tests {
    use super::*;

    #[test]
    fn test_video_meta_serde() {
        let json_in = r#"{"objective":"Reproduis la video","project_id":"demo","mode":"auto","max_cycles":3,"images":["data:image/jpeg;base64,abc"],"video_meta":{"name":"demo.mp4","duration_s":6.0,"frames":8}}"#;
        let req: CreateMissionRequest = serde_json::from_str(json_in).expect("deserialize CreateMissionRequest");
        assert_eq!(req.images.len(), 1);
        assert!(req.videos.is_empty());
        assert_eq!(req.video_meta.as_ref().unwrap()["frames"], 8);
        let ser = serde_json::to_string(&req).expect("serialize");
        assert!(ser.contains("video_meta"));
        assert!(!ser.contains(r#""videos""#));
    }
}
