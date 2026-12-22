use crate::{NovaClient, NovaError, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceMode {
    RemoteVps,
    LocalPcReadOnlyPreview,
}

/// Extensible workspace abstraction so Nova Desktop / TUI can target either the remote VPS sandbox
/// (V1 active) or a future local PC project with explicit per-write user approval (V2).
#[async_trait]
pub trait WorkspaceBackend: Send + Sync {
    fn mode(&self) -> WorkspaceMode;
    async fn list_tree(&self, project_id: &str) -> Result<ToolOutput, NovaError>;
    async fn read_file(&self, path: &str) -> Result<ToolOutput, NovaError>;
    async fn search(&self, project_id: &str, query: &str) -> Result<ToolOutput, NovaError>;
}

pub struct RemoteVpsBackend {
    client: NovaClient,
}

impl RemoteVpsBackend {
    pub fn new(client: NovaClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl WorkspaceBackend for RemoteVpsBackend {
    fn mode(&self) -> WorkspaceMode {
        WorkspaceMode::RemoteVps
    }

    async fn list_tree(&self, project_id: &str) -> Result<ToolOutput, NovaError> {
        self.client.workspace_tree(&format!("projects/{project_id}")).await
    }

    async fn read_file(&self, path: &str) -> Result<ToolOutput, NovaError> {
        self.client.workspace_file(path).await
    }

    async fn search(&self, project_id: &str, query: &str) -> Result<ToolOutput, NovaError> {
        self.client
            .workspace_search(json!({"query": query, "path": format!("projects/{project_id}")}))
            .await
    }
}

/// Architectural placeholder for V2 local PC workspaces (write/exec intentionally disabled in V1).
pub struct LocalWorkspaceBackend {
    pub root_path: String,
    pub require_explicit_approval: bool,
}

impl LocalWorkspaceBackend {
    pub fn new_disabled_v1(root_path: impl Into<String>) -> Self {
        Self {
            root_path: root_path.into(),
            require_explicit_approval: true,
        }
    }
}

#[async_trait]
impl WorkspaceBackend for LocalWorkspaceBackend {
    fn mode(&self) -> WorkspaceMode {
        WorkspaceMode::LocalPcReadOnlyPreview
    }

    async fn list_tree(&self, _project_id: &str) -> Result<ToolOutput, NovaError> {
        Err(NovaError::Unsupported(
            "Le mode workspace local PC est réservé à la V2 (approbation explicite requise).".into(),
        ))
    }

    async fn read_file(&self, _path: &str) -> Result<ToolOutput, NovaError> {
        Err(NovaError::Unsupported(
            "Le mode workspace local PC est réservé à la V2.".into(),
        ))
    }

    async fn search(&self, _project_id: &str, _query: &str) -> Result<ToolOutput, NovaError> {
        Err(NovaError::Unsupported(
            "Le mode workspace local PC est réservé à la V2.".into(),
        ))
    }
}
