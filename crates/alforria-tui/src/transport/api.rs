//! Server API seam — `transport::api` (M8.1).
//!
//! The TS TUI reaches the server exclusively through the generated SDK
//! client (`sdk.client.*`, constructed in `context/sdk.tsx:23-31`). This
//! module ports that client as an async-trait seam: [`ServerApi`] carries
//! the request surface the TUI actually calls (enumerated in
//! `sync.tsx:458-468`, `:520-535`, `prompt/index.tsx:1000-1119`);
//! [`HttpServerApi`] is the reqwest production impl.
//!
//! Wire rules, from the SDK request rewriter (`sdk/js/src/v2/client.ts:18-48`):
//!
//! * per-request locations (the `{ directory, workspace }` members of every
//!   generated client call) ride as query params on every method;
//! * the config-level location rides as query params on GET/HEAD and as
//!   `x-opencode-directory` / `x-opencode-workspace` headers on other
//!   methods (the rewriter only strips them from GET/HEAD);
//! * values are percent-encoded like `encodeURIComponent` (the server
//!   decodes best-effort).
//!
//! Response typing: responses covered by `alforria-schema` DTOs are typed
//! (Session, Message, Part, Todo, PermissionReply, QuestionAnswer,
//! SessionStatus, SnapshotFileDiff). Responses without an M1 DTO (openapi
//! `Config`, `Provider`, `Agent`, `Command`, `LSPStatus`, `MCPStatus`,
//! `FormatterStatus`, `VcsInfo`, `ExperimentalCapabilities`, `ConsoleState`,
//! `McpResource`) pass through as `serde_json::Value` — the TS store keeps
//! them dynamically typed the same way. Extending the schema crate with
//! those DTOs is a review decision (spec §10 S1/S7).
//!
//! Request bodies: `parts` arrays are `serde_json::Value` — the part
//! *input* schemas (`TextPartInput`, …) have no M1 counterpart yet
//! (TODO(M8.6)).

use std::collections::BTreeMap;

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::transport::backend::{Backend, BackendRequest, BackendResponse, ReqwestBackend};

use alforria_schema::file_diff::SnapshotFileDiff;
use alforria_schema::permission_v1::{PermissionV1Reply, PermissionV1Request};
use alforria_schema::question_v1::{QuestionV1Answer, QuestionV1Request};
use alforria_schema::session_status::SessionStatusInfo;
use alforria_schema::session_todo::TodoInfo;
use alforria_schema::session_v1::{V1Message, V1Part, V1SessionInfo};
use alforria_schema::workflow::{WorkflowDefinition, WorkflowRun};

/// `encodeURIComponent` unreserved set: everything else is percent-encoded.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => out.push(*byte as char),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// One path segment, encoded: an id or MCP server name with `/`, `?`
/// or `#` must not reshape the URL.
fn seg(value: &str) -> String {
    percent_encode(value)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// Base URL + config-level directory + default headers — the `run()` input
/// (M8.3) shared by [`HttpServerApi`] and the SSE event source.
#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    pub base_url: String,
    pub directory: Option<String>,
    pub headers: Vec<(String, String)>,
}

/// The per-request `{ directory, workspace }` members of every generated
/// SDK client call (`{ workspace }` at every TS call site, `{ directory }`
/// only in the move flow — `prompt/index.tsx:1000-1015`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Location {
    pub directory: Option<String>,
    pub workspace: Option<String>,
}

/// What saving a custom provider came to.
#[derive(Debug, Clone, PartialEq)]
pub enum CustomProviderSaved {
    /// The provider as saved: `{ id, name, baseURL, models, key }`.
    Saved(Value),
    /// The server did not list its models; the message says why.
    NeedsModels(String),
}

/// `{ info, parts }` — the v1 message-with-parts wrapper (openapi
/// `session.messages` items and the `session.prompt`/`.command`/`.shell`
/// responses).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageWithParts {
    pub info: V1Message,
    pub parts: Vec<V1Part>,
}

/// `session.list` query (`sync.tsx:160-174`): `start` is `now - 30d`;
/// `scope: "project"` unless the directory filter resolves a worktree path.
#[derive(Debug, Clone, Default)]
pub struct SessionListQuery {
    pub start: Option<i64>,
    pub scope: Option<String>,
    pub path: Option<String>,
    /// `roots: true` — top-level sessions only (the session list).
    pub roots: Option<bool>,
    pub limit: Option<u32>,
    /// Server-side title search (`dialog-session-list.tsx`).
    pub search: Option<String>,
}

/// `session.create` body model: `{ id, providerID, variant? }` (openapi
/// `SessionCreate.model`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateModel {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// `session.create` body (`prompt/index.tsx:1000-1011`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<SessionCreateModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "parentID", default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// `{ providerID, modelID }` — openapi `session.prompt`/`.shell` body model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModel {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "modelID")]
    pub model_id: String,
}

/// `session.prompt` body (`prompt/index.tsx:1073-1089`) —
/// `{...selectedModel, model: selectedModel, …}` carries the model both
/// top-level and nested.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(
        rename = "providerID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_id: Option<String>,
    #[serde(rename = "modelID", default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ProviderModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Part *input* schemas have no M1 DTO yet (TODO(M8.6)).
    pub parts: Vec<Value>,
}

/// `session.command` body (`prompt/index.tsx:1082-1095`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCommand {
    pub command: String,
    pub arguments: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Value>,
}

/// `session.shell` body (`prompt/index.tsx:1061-1070`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionShell {
    pub command: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ProviderModel>,
}

/// `experimental.controlPlane.moveSession` body (`prompt/move.tsx:131-137`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveSession {
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub destination: MoveSessionDestination,
    #[serde(
        rename = "moveChanges",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub move_changes: Option<bool>,
}

/// openapi `MoveSessionDestination`: `{ directory }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveSessionDestination {
    pub directory: String,
}

/// The server API seam — one async trait method per generated SDK client
/// call the TUI makes. Tests target `FakeApi` scriptable doubles (the
/// sync reducer drives these).
/// A session's `/goal` as `GET /session/{id}/goal` returns it (the fields
/// the TUI shows).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Goal {
    pub objective: String,
    /// `active` | `paused` | `complete`.
    pub status: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub rounds: u64,
}

/// A background shell the agent started (`GET /session/{id}/shells`).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Shell {
    pub id: String,
    pub command: String,
    /// `running` | `exited` | `killed`.
    pub status: String,
    #[serde(default)]
    pub exit: Option<i64>,
    pub started_at: u64,
    /// Its latest output; only when one shell is read.
    #[serde(default)]
    pub output: Option<String>,
}

/// An "always" answer the project remembers (`GET /api/permission/saved`).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Approval {
    pub id: String,
    /// The permission: `bash`, `external_directory`, …
    pub action: String,
    /// What it covers.
    pub resource: String,
}

#[async_trait]
pub trait ServerApi: Send + Sync {
    /// Recent commits from the server's selected repository (alforria extension).
    async fn vcs_commits(&self, loc: &Location) -> Result<Vec<alforria_schema::vcs::CommitInfo>> {
        let _ = loc;
        Err(anyhow!("vcs.commits is not supported by this server API"))
    }

    async fn path_get(&self, loc: &Location) -> Result<Value>;
    async fn project_current(&self, loc: &Location) -> Result<Value>;
    async fn project_directories(&self, loc: &Location, project_id: &str) -> Result<Value>;
    async fn experimental_workspace_list(&self, loc: &Location) -> Result<Value>;
    async fn experimental_workspace_status(&self, loc: &Location) -> Result<Value>;
    async fn config_providers(&self, loc: &Location) -> Result<Value>;
    async fn config_get(&self, loc: &Location) -> Result<Value>;
    async fn provider_list(&self, loc: &Location) -> Result<Value>;
    async fn provider_auth(&self, loc: &Location) -> Result<Value>;
    async fn app_agents(&self, loc: &Location) -> Result<Value>;
    async fn command_list(&self, loc: &Location) -> Result<Value>;
    async fn lsp_status(&self, loc: &Location) -> Result<Value>;
    async fn mcp_status(&self, loc: &Location) -> Result<Value>;
    async fn mcp_connect(&self, loc: &Location, name: &str) -> Result<bool>;
    async fn mcp_disconnect(&self, loc: &Location, name: &str) -> Result<bool>;
    async fn formatter_status(&self, loc: &Location) -> Result<Value>;
    async fn vcs_get(&self, loc: &Location) -> Result<Value>;
    async fn experimental_capabilities(&self, loc: &Location) -> Result<Value>;
    async fn experimental_console(&self, loc: &Location) -> Result<Value>;
    async fn experimental_resource_list(&self, loc: &Location) -> Result<Value>;
    async fn experimental_session_background(
        &self,
        loc: &Location,
        session_id: &str,
    ) -> Result<bool>;
    async fn sync_start(&self, loc: &Location) -> Result<bool>;
    async fn global_upgrade(&self, loc: &Location, target: &str) -> Result<Value>;
    async fn experimental_move_session(&self, loc: &Location, req: MoveSession) -> Result<()>;

    async fn session_list(
        &self,
        loc: &Location,
        query: SessionListQuery,
    ) -> Result<Vec<V1SessionInfo>>;
    async fn session_get(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo>;
    async fn session_messages(
        &self,
        loc: &Location,
        session_id: &str,
        limit: Option<u64>,
    ) -> Result<Vec<MessageWithParts>>;
    async fn session_todo(&self, loc: &Location, session_id: &str) -> Result<Vec<TodoInfo>>;
    /// alforria extension: the session's `/goal`. Test doubles keep the
    /// default (no goal).
    async fn session_goal(&self, _loc: &Location, _session_id: &str) -> Result<Option<Goal>> {
        Ok(None)
    }
    /// alforria extension: the background shells of the session and its
    /// subagents. Test doubles keep the defaults (none).
    async fn background_shells(&self, _loc: &Location, _session_id: &str) -> Result<Vec<Shell>> {
        Ok(Vec::new())
    }
    async fn background_shell(
        &self,
        _loc: &Location,
        _session: &str,
        _shell: &str,
    ) -> Result<Shell> {
        Err(anyhow!("background shells are not available"))
    }
    async fn background_shell_kill(
        &self,
        _loc: &Location,
        _session: &str,
        _shell: &str,
    ) -> Result<Shell> {
        Err(anyhow!("background shells are not available"))
    }
    /// The project's remembered "always" answers. Test doubles keep the
    /// defaults.
    async fn approvals(&self, _project_id: &str) -> Result<Vec<Approval>> {
        Ok(Vec::new())
    }
    async fn approval_forget(&self, _loc: &Location, _id: &str) -> Result<()> {
        Err(anyhow!("remembered approvals are not available"))
    }
    // alforria extension: dynamic workflows. Test doubles keep the defaults.
    async fn workflow_list(&self, _loc: &Location) -> Result<Vec<WorkflowDefinition>> {
        Err(anyhow!("workflows are not available"))
    }
    async fn workflow_runs(&self, _loc: &Location) -> Result<Vec<WorkflowRun>> {
        Err(anyhow!("workflows are not available"))
    }
    async fn workflow_start(&self, _loc: &Location, _body: Value) -> Result<WorkflowRun> {
        Err(anyhow!("workflows are not available"))
    }
    async fn workflow_abort(&self, _loc: &Location, _run_id: &str) -> Result<WorkflowRun> {
        Err(anyhow!("workflows are not available"))
    }
    async fn workflow_save(&self, _loc: &Location, _body: Value) -> Result<WorkflowDefinition> {
        Err(anyhow!("workflows are not available"))
    }
    async fn workflow_delete(&self, _loc: &Location, _name: &str) -> Result<()> {
        Err(anyhow!("workflows are not available"))
    }
    async fn session_diff(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<Vec<SnapshotFileDiff>>;
    async fn session_create(&self, loc: &Location, req: SessionCreate) -> Result<V1SessionInfo>;
    async fn session_prompt(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionPrompt,
    ) -> Result<MessageWithParts>;
    async fn session_command(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionCommand,
    ) -> Result<MessageWithParts>;
    async fn session_shell(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionShell,
    ) -> Result<MessageWithParts>;
    async fn session_abort(&self, loc: &Location, session_id: &str) -> Result<bool>;
    async fn session_revert(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: &str,
        part_id: Option<&str>,
    ) -> Result<V1SessionInfo>;
    async fn session_unrevert(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo>;
    async fn session_summarize(
        &self,
        loc: &Location,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Result<bool>;
    async fn session_share(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo>;
    async fn session_unshare(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo>;
    async fn session_fork(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<V1SessionInfo>;
    async fn session_rename(
        &self,
        loc: &Location,
        session_id: &str,
        title: &str,
    ) -> Result<V1SessionInfo>;
    async fn session_delete(&self, loc: &Location, session_id: &str) -> Result<bool>;
    async fn session_status(&self, loc: &Location) -> Result<BTreeMap<String, SessionStatusInfo>>;

    /// `permission.list` — the requests still waiting for a reply.
    async fn permission_list(&self, loc: &Location) -> Result<Vec<PermissionV1Request>>;
    async fn permission_reply(
        &self,
        loc: &Location,
        request_id: &str,
        reply: PermissionV1Reply,
        message: Option<&str>,
    ) -> Result<bool>;
    /// `question.list` — the questions still waiting for an answer.
    async fn question_list(&self, loc: &Location) -> Result<Vec<QuestionV1Request>>;
    async fn question_reply(
        &self,
        loc: &Location,
        request_id: &str,
        answers: Vec<QuestionV1Answer>,
    ) -> Result<bool>;
    async fn question_reject(&self, loc: &Location, request_id: &str) -> Result<bool>;
    async fn auth_set(&self, loc: &Location, provider_id: &str, key: &str) -> Result<bool>;
    /// `auth.remove`.
    async fn auth_remove(&self, loc: &Location, provider_id: &str) -> Result<bool>;
    /// alforria extension: the custom providers (`GET /provider/custom`).
    /// Test doubles and older servers have none.
    async fn custom_provider_list(&self, _loc: &Location) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }
    /// `PUT /provider/custom/{id}` with `{ baseURL, apiKey?, models? }`.
    async fn custom_provider_save(
        &self,
        _loc: &Location,
        _provider_id: &str,
        _body: Value,
    ) -> Result<CustomProviderSaved> {
        Err(anyhow!("custom providers are not available"))
    }
    /// `DELETE /provider/custom/{id}`.
    async fn custom_provider_remove(&self, _loc: &Location, _provider_id: &str) -> Result<bool> {
        Err(anyhow!("custom providers are not available"))
    }
    /// `provider.oauth.authorize` — the `ProviderAuthAuthorization`, or
    /// `null` for a non-oauth method.
    async fn provider_oauth_authorize(
        &self,
        loc: &Location,
        provider_id: &str,
        method: usize,
    ) -> Result<Value>;
    /// v2 `fs.find` (`GET /api/fs/find`): files and directories matching
    /// `query`, ranked by the server. The answer is the v2 envelope
    /// `{ location, data: [{ path, type }] }`.
    async fn fs_find(&self, loc: &Location, query: &str, limit: u32) -> Result<Value> {
        let _ = (loc, query, limit);
        Err(anyhow!("fs.find is not supported by this server API"))
    }
    /// `provider.oauth.callback` — without `code` it waits for the
    /// provider's own redirect (an `auto` flow), however long that takes.
    async fn provider_oauth_callback(
        &self,
        loc: &Location,
        provider_id: &str,
        method: usize,
        code: Option<&str>,
    ) -> Result<bool>;
}

/// reqwest production impl of [`ServerApi`].
#[derive(Clone)]
pub struct HttpServerApi {
    backend: Arc<dyn Backend>,
    config: HttpClientConfig,
}

impl std::fmt::Debug for HttpServerApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServerApi")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

pub(crate) fn build_url(
    config: &HttpClientConfig,
    path: &str,
    method: &Method,
    loc: &Location,
    extra_query: &[(&str, String)],
) -> String {
    let mut params: Vec<(String, String)> = extra_query
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect();
    // Per-request locations are query params on every method (generated
    // client query members); the config-level location moves to the query
    // only on GET/HEAD (`client.tsx:19`, `:34-38`).
    let mut push_param = |key: &str, value: &str| {
        if !params.iter().any(|(existing, _)| existing == key) {
            params.push((key.to_string(), percent_encode(value)));
        }
    };
    if let Some(directory) = non_empty(loc.directory.as_deref()) {
        push_param("directory", directory);
    }
    if let Some(workspace) = non_empty(loc.workspace.as_deref()) {
        push_param("workspace", workspace);
    }
    if *method == Method::GET || *method == Method::HEAD {
        if let Some(directory) = non_empty(config.directory.as_deref()) {
            push_param("directory", directory);
        }
    }
    let mut url = format!("{}{}", config.base_url.trim_end_matches('/'), path);
    if !params.is_empty() {
        url.push('?');
        url.push_str(
            &params
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("&"),
        );
    }
    url
}

impl HttpServerApi {
    /// Over real HTTP.
    pub fn new(config: HttpClientConfig) -> Result<HttpServerApi> {
        Ok(HttpServerApi::with_backend(
            config,
            Arc::new(ReqwestBackend::new()?),
        ))
    }

    /// Over any [`Backend`] (the in-process router, a test double).
    pub fn with_backend(config: HttpClientConfig, backend: Arc<dyn Backend>) -> HttpServerApi {
        HttpServerApi { backend, config }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        loc: &Location,
        extra_query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<BackendResponse> {
        let url = build_url(&self.config, path, &method, loc, extra_query);
        let mut headers = self.config.headers.clone();
        if method != Method::GET && method != Method::HEAD {
            if let Some(directory) = non_empty(self.config.directory.as_deref()) {
                headers.push((
                    "x-opencode-directory".to_string(),
                    percent_encode(directory),
                ));
            }
        }
        let json = body.map(|body| serde_json::to_vec(&body)).transpose()?;
        self.backend
            .send(BackendRequest {
                method: method.clone(),
                url,
                headers,
                json,
            })
            .await
            .with_context(|| format!("{} {path} request failed", method.as_str()))
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        loc: &Location,
        extra_query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<T> {
        let response = self.request(method, path, loc, extra_query, body).await?;
        let status = response.status;
        let text = response
            .text()
            .await
            .with_context(|| format!("{path} response body read failed"))?;
        if !(200..300).contains(&status) {
            return Err(anyhow!("server error on {path}: {status}: {text}"));
        }
        serde_json::from_str(&text).with_context(|| format!("{path} response decode failed"))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, loc: &Location) -> Result<T> {
        self.json(Method::GET, path, loc, &[], None).await
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        loc: &Location,
        body: Option<Value>,
    ) -> Result<T> {
        self.json(Method::POST, path, loc, &[], body).await
    }

    /// POST whose response body is dropped (openapi `move-session` has an
    /// empty 200 body).
    async fn post_ignored(&self, path: &str, loc: &Location, body: Option<Value>) -> Result<()> {
        let response = self.request(Method::POST, path, loc, &[], body).await?;
        if !response.is_success() {
            return Err(anyhow!("POST {path} failed: {}", response.status));
        }
        Ok(())
    }
}

#[async_trait]
impl ServerApi for HttpServerApi {
    async fn vcs_commits(&self, loc: &Location) -> Result<Vec<alforria_schema::vcs::CommitInfo>> {
        self.json(Method::GET, "/experimental/vcs/commits", loc, &[], None)
            .await
    }

    async fn fs_find(&self, loc: &Location, query: &str, limit: u32) -> Result<Value> {
        // v2 routes read `location[…]`, not the v1 `directory` param.
        let mut extra: Vec<(&str, String)> = vec![
            ("query", percent_encode(query)),
            ("limit", limit.to_string()),
        ];
        if let Some(directory) =
            non_empty(loc.directory.as_deref()).or(non_empty(self.config.directory.as_deref()))
        {
            extra.push(("location%5Bdirectory%5D", percent_encode(directory)));
        }
        if let Some(workspace) = non_empty(loc.workspace.as_deref()) {
            extra.push(("location%5Bworkspace%5D", percent_encode(workspace)));
        }
        let loc = Location::default();
        self.json(Method::GET, "/api/fs/find", &loc, &extra, None)
            .await
    }

    async fn path_get(&self, loc: &Location) -> Result<Value> {
        self.get("/path", loc).await
    }

    async fn project_current(&self, loc: &Location) -> Result<Value> {
        self.get("/project/current", loc).await
    }

    async fn project_directories(&self, loc: &Location, project_id: &str) -> Result<Value> {
        self.get(&format!("/project/{}/directories", seg(project_id)), loc)
            .await
    }

    async fn experimental_workspace_list(&self, loc: &Location) -> Result<Value> {
        self.get("/experimental/workspace", loc).await
    }

    async fn experimental_workspace_status(&self, loc: &Location) -> Result<Value> {
        self.get("/experimental/workspace/status", loc).await
    }

    async fn config_providers(&self, loc: &Location) -> Result<Value> {
        self.get("/config/providers", loc).await
    }

    async fn config_get(&self, loc: &Location) -> Result<Value> {
        self.get("/config", loc).await
    }

    async fn provider_list(&self, loc: &Location) -> Result<Value> {
        self.get("/provider", loc).await
    }

    async fn provider_auth(&self, loc: &Location) -> Result<Value> {
        self.get("/provider/auth", loc).await
    }

    async fn app_agents(&self, loc: &Location) -> Result<Value> {
        self.get("/agent", loc).await
    }

    async fn command_list(&self, loc: &Location) -> Result<Value> {
        self.get("/command", loc).await
    }

    async fn lsp_status(&self, loc: &Location) -> Result<Value> {
        self.get("/lsp", loc).await
    }

    async fn mcp_status(&self, loc: &Location) -> Result<Value> {
        self.get("/mcp", loc).await
    }

    async fn mcp_connect(&self, loc: &Location, name: &str) -> Result<bool> {
        self.post(&format!("/mcp/{}/connect", seg(name)), loc, None)
            .await
    }

    async fn mcp_disconnect(&self, loc: &Location, name: &str) -> Result<bool> {
        self.post(&format!("/mcp/{}/disconnect", seg(name)), loc, None)
            .await
    }

    async fn formatter_status(&self, loc: &Location) -> Result<Value> {
        self.get("/formatter", loc).await
    }

    async fn vcs_get(&self, loc: &Location) -> Result<Value> {
        self.get("/vcs", loc).await
    }

    async fn experimental_capabilities(&self, loc: &Location) -> Result<Value> {
        self.get("/experimental/capabilities", loc).await
    }

    async fn experimental_console(&self, loc: &Location) -> Result<Value> {
        self.get("/experimental/console", loc).await
    }

    async fn experimental_resource_list(&self, loc: &Location) -> Result<Value> {
        self.get("/experimental/resource", loc).await
    }

    async fn experimental_session_background(
        &self,
        loc: &Location,
        session_id: &str,
    ) -> Result<bool> {
        self.post(
            &format!("/experimental/session/{}/background", seg(session_id)),
            loc,
            None,
        )
        .await
    }

    async fn sync_start(&self, loc: &Location) -> Result<bool> {
        self.post("/sync/start", loc, None).await
    }

    async fn global_upgrade(&self, loc: &Location, target: &str) -> Result<Value> {
        self.post("/global/upgrade", loc, Some(json!({ "target": target })))
            .await
    }

    async fn experimental_move_session(&self, loc: &Location, req: MoveSession) -> Result<()> {
        self.post_ignored(
            "/experimental/control-plane/move-session",
            loc,
            Some(serde_json::to_value(&req)?),
        )
        .await
    }

    async fn session_list(
        &self,
        loc: &Location,
        query: SessionListQuery,
    ) -> Result<Vec<V1SessionInfo>> {
        let mut extra: Vec<(&str, String)> = Vec::new();
        if let Some(start) = query.start {
            extra.push(("start", start.to_string()));
        }
        if let Some(scope) = non_empty(query.scope.as_deref()) {
            extra.push(("scope", scope.to_string()));
        }
        if let Some(path) = non_empty(query.path.as_deref()) {
            extra.push(("path", percent_encode(path)));
        }
        if let Some(roots) = query.roots {
            extra.push(("roots", roots.to_string()));
        }
        if let Some(limit) = query.limit {
            extra.push(("limit", limit.to_string()));
        }
        if let Some(search) = non_empty(query.search.as_deref()) {
            extra.push(("search", percent_encode(search)));
        }
        self.json(Method::GET, "/session", loc, &extra, None).await
    }

    async fn session_get(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo> {
        self.get(&format!("/session/{}", seg(session_id)), loc)
            .await
    }

    async fn session_messages(
        &self,
        loc: &Location,
        session_id: &str,
        limit: Option<u64>,
    ) -> Result<Vec<MessageWithParts>> {
        let extra: Vec<(&str, String)> = limit
            .map(|limit| vec![("limit", limit.to_string())])
            .unwrap_or_default();
        self.json(
            Method::GET,
            &format!("/session/{}/message", seg(session_id)),
            loc,
            &extra,
            None,
        )
        .await
    }

    async fn workflow_list(&self, loc: &Location) -> Result<Vec<WorkflowDefinition>> {
        self.get("/workflow", loc).await
    }

    async fn workflow_runs(&self, loc: &Location) -> Result<Vec<WorkflowRun>> {
        self.get("/workflow/run", loc).await
    }

    async fn workflow_start(&self, loc: &Location, body: Value) -> Result<WorkflowRun> {
        self.post("/workflow/run", loc, Some(body)).await
    }

    async fn workflow_abort(&self, loc: &Location, run_id: &str) -> Result<WorkflowRun> {
        self.post(&format!("/workflow/run/{}/abort", seg(run_id)), loc, None)
            .await
    }

    async fn workflow_save(&self, loc: &Location, body: Value) -> Result<WorkflowDefinition> {
        self.post("/workflow", loc, Some(body)).await
    }

    async fn workflow_delete(&self, loc: &Location, name: &str) -> Result<()> {
        let _: Value = self
            .json(
                Method::DELETE,
                &format!("/workflow/{}", seg(name)),
                loc,
                &[],
                None,
            )
            .await?;
        Ok(())
    }

    async fn session_todo(&self, loc: &Location, session_id: &str) -> Result<Vec<TodoInfo>> {
        self.get(&format!("/session/{}/todo", seg(session_id)), loc)
            .await
    }

    async fn session_goal(&self, loc: &Location, session_id: &str) -> Result<Option<Goal>> {
        self.get(&format!("/session/{}/goal", seg(session_id)), loc)
            .await
    }

    async fn approvals(&self, project_id: &str) -> Result<Vec<Approval>> {
        #[derive(serde::Deserialize)]
        struct Saved {
            data: Vec<Approval>,
        }
        // A v2 route: it reads `location[directory]`, not `directory`.
        let mut query = vec![("projectID", percent_encode(project_id))];
        if let Some(directory) = non_empty(self.config.directory.as_deref()) {
            query.push(("location%5Bdirectory%5D", percent_encode(directory)));
        }
        let path = "/api/permission/saved";
        let loc = Location::default();
        let saved: Saved = self.json(Method::GET, path, &loc, &query, None).await?;
        Ok(saved.data)
    }

    async fn approval_forget(&self, loc: &Location, id: &str) -> Result<()> {
        let path = format!("/api/permission/saved/{}", seg(id));
        let response = self.request(Method::DELETE, &path, loc, &[], None).await?;
        if !response.is_success() {
            return Err(anyhow!("DELETE {path} failed: {}", response.status));
        }
        Ok(())
    }

    async fn background_shells(&self, loc: &Location, session_id: &str) -> Result<Vec<Shell>> {
        self.get(&format!("/session/{}/shells", seg(session_id)), loc)
            .await
    }

    async fn background_shell(&self, loc: &Location, session: &str, shell: &str) -> Result<Shell> {
        let path = format!("/session/{}/shells/{}", seg(session), seg(shell));
        self.get(&path, loc).await
    }

    async fn background_shell_kill(
        &self,
        loc: &Location,
        session: &str,
        shell: &str,
    ) -> Result<Shell> {
        let path = format!("/session/{}/shells/{}", seg(session), seg(shell));
        self.json(Method::DELETE, &path, loc, &[], None).await
    }

    async fn session_diff(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<Vec<SnapshotFileDiff>> {
        let extra: Vec<(&str, String)> = message_id
            .map(|id| vec![("messageID", id.to_string())])
            .unwrap_or_default();
        self.json(
            Method::GET,
            &format!("/session/{}/diff", seg(session_id)),
            loc,
            &extra,
            None,
        )
        .await
    }

    async fn session_create(&self, loc: &Location, req: SessionCreate) -> Result<V1SessionInfo> {
        self.post("/session", loc, Some(serde_json::to_value(&req)?))
            .await
    }

    async fn session_prompt(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionPrompt,
    ) -> Result<MessageWithParts> {
        self.post(
            &format!("/session/{}/message", seg(session_id)),
            loc,
            Some(serde_json::to_value(&req)?),
        )
        .await
    }

    async fn session_command(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionCommand,
    ) -> Result<MessageWithParts> {
        self.post(
            &format!("/session/{}/command", seg(session_id)),
            loc,
            Some(serde_json::to_value(&req)?),
        )
        .await
    }

    async fn session_shell(
        &self,
        loc: &Location,
        session_id: &str,
        req: SessionShell,
    ) -> Result<MessageWithParts> {
        self.post(
            &format!("/session/{}/shell", seg(session_id)),
            loc,
            Some(serde_json::to_value(&req)?),
        )
        .await
    }

    async fn session_abort(&self, loc: &Location, session_id: &str) -> Result<bool> {
        self.post(&format!("/session/{}/abort", seg(session_id)), loc, None)
            .await
    }

    async fn session_revert(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: &str,
        part_id: Option<&str>,
    ) -> Result<V1SessionInfo> {
        let mut body = Map::new();
        body.insert("messageID".to_string(), json!(message_id));
        if let Some(part_id) = part_id {
            body.insert("partID".to_string(), json!(part_id));
        }
        self.post(
            &format!("/session/{}/revert", seg(session_id)),
            loc,
            Some(Value::Object(body)),
        )
        .await
    }

    async fn session_unrevert(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo> {
        self.post(&format!("/session/{}/unrevert", seg(session_id)), loc, None)
            .await
    }

    async fn session_summarize(
        &self,
        loc: &Location,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Result<bool> {
        let body = json!({ "providerID": provider_id, "modelID": model_id });
        self.post(
            &format!("/session/{}/summarize", seg(session_id)),
            loc,
            Some(body),
        )
        .await
    }

    async fn session_share(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo> {
        self.post(&format!("/session/{}/share", seg(session_id)), loc, None)
            .await
    }

    async fn session_unshare(&self, loc: &Location, session_id: &str) -> Result<V1SessionInfo> {
        self.json(
            Method::DELETE,
            &format!("/session/{}/share", seg(session_id)),
            loc,
            &[],
            None,
        )
        .await
    }

    async fn session_fork(
        &self,
        loc: &Location,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<V1SessionInfo> {
        let body = match message_id {
            Some(message_id) => json!({ "messageID": message_id }),
            None => json!({}),
        };
        self.post(
            &format!("/session/{}/fork", seg(session_id)),
            loc,
            Some(body),
        )
        .await
    }

    async fn session_rename(
        &self,
        loc: &Location,
        session_id: &str,
        title: &str,
    ) -> Result<V1SessionInfo> {
        let body = json!({ "title": title });
        self.json(
            Method::PATCH,
            &format!("/session/{}", seg(session_id)),
            loc,
            &[],
            Some(body),
        )
        .await
    }

    async fn session_delete(&self, loc: &Location, session_id: &str) -> Result<bool> {
        self.json(
            Method::DELETE,
            &format!("/session/{}", seg(session_id)),
            loc,
            &[],
            None,
        )
        .await
    }

    async fn session_status(&self, loc: &Location) -> Result<BTreeMap<String, SessionStatusInfo>> {
        self.get("/session/status", loc).await
    }

    async fn permission_list(&self, loc: &Location) -> Result<Vec<PermissionV1Request>> {
        self.get("/permission", loc).await
    }

    async fn question_list(&self, loc: &Location) -> Result<Vec<QuestionV1Request>> {
        self.get("/question", loc).await
    }

    async fn permission_reply(
        &self,
        loc: &Location,
        request_id: &str,
        reply: PermissionV1Reply,
        message: Option<&str>,
    ) -> Result<bool> {
        let mut body = Map::new();
        body.insert("reply".to_string(), serde_json::to_value(reply)?);
        if let Some(message) = message {
            body.insert("message".to_string(), json!(message));
        }
        self.post(
            &format!("/permission/{}/reply", seg(request_id)),
            loc,
            Some(Value::Object(body)),
        )
        .await
    }

    async fn question_reply(
        &self,
        loc: &Location,
        request_id: &str,
        answers: Vec<QuestionV1Answer>,
    ) -> Result<bool> {
        let body = json!({ "answers": answers });
        self.post(
            &format!("/question/{}/reply", seg(request_id)),
            loc,
            Some(body),
        )
        .await
    }

    async fn question_reject(&self, loc: &Location, request_id: &str) -> Result<bool> {
        self.post(&format!("/question/{}/reject", seg(request_id)), loc, None)
            .await
    }

    async fn auth_set(&self, loc: &Location, provider_id: &str, key: &str) -> Result<bool> {
        let body = json!({ "type": "api", "key": key });
        self.json(
            Method::PUT,
            &format!("/auth/{}", seg(provider_id)),
            loc,
            &[],
            Some(body),
        )
        .await
    }

    async fn auth_remove(&self, loc: &Location, provider_id: &str) -> Result<bool> {
        self.json(
            Method::DELETE,
            &format!("/auth/{}", seg(provider_id)),
            loc,
            &[],
            None,
        )
        .await
    }

    async fn custom_provider_list(&self, loc: &Location) -> Result<Vec<Value>> {
        self.get("/provider/custom", loc).await
    }

    async fn custom_provider_save(
        &self,
        loc: &Location,
        provider_id: &str,
        body: Value,
    ) -> Result<CustomProviderSaved> {
        let path = format!("/provider/custom/{}", seg(provider_id));
        let response = self
            .request(Method::PUT, &path, loc, &[], Some(body))
            .await?;
        let status = response.status;
        let text = response
            .text()
            .await
            .with_context(|| format!("{path} response body read failed"))?;
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(CustomProviderSaved::Saved(value));
        }
        let message = value["message"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| format!("server error on {path}: {status}: {text}"));
        // `UpstreamError` from the model listing: the client names them.
        if status == 502 && value["service"] == "models" {
            return Ok(CustomProviderSaved::NeedsModels(message));
        }
        Err(anyhow!(message))
    }

    async fn custom_provider_remove(&self, loc: &Location, provider_id: &str) -> Result<bool> {
        self.json(
            Method::DELETE,
            &format!("/provider/custom/{}", seg(provider_id)),
            loc,
            &[],
            None,
        )
        .await
    }

    async fn provider_oauth_authorize(
        &self,
        loc: &Location,
        provider_id: &str,
        method: usize,
    ) -> Result<Value> {
        let body = json!({ "method": method });
        self.post(
            &format!("/provider/{}/oauth/authorize", seg(provider_id)),
            loc,
            Some(body),
        )
        .await
    }

    async fn provider_oauth_callback(
        &self,
        loc: &Location,
        provider_id: &str,
        method: usize,
        code: Option<&str>,
    ) -> Result<bool> {
        let mut body = json!({ "method": method });
        if let Some(code) = code {
            body["code"] = json!(code);
        }
        self.post(
            &format!("/provider/{}/oauth/callback", seg(provider_id)),
            loc,
            Some(body),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::percent_encode;

    #[test]
    fn path_segments_are_encoded() {
        let config = super::HttpClientConfig {
            base_url: "http://h".to_string(),
            directory: None,
            headers: Vec::new(),
        };
        let path = format!("/mcp/{}/connect", super::seg("a/b?c"));
        let url = super::build_url(
            &config,
            &path,
            &reqwest::Method::POST,
            &super::Location::default(),
            &[],
        );
        assert_eq!(url, "http://h/mcp/a%2Fb%3Fc/connect");
    }

    /// The saved approvals are a v2 route: asked with `directory` alone it
    /// answers for the server's own directory.
    #[tokio::test]
    async fn approvals_name_their_project() {
        use super::ServerApi;
        use futures::StreamExt;
        struct Seen(std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl super::Backend for Seen {
            async fn send(
                &self,
                request: super::BackendRequest,
            ) -> anyhow::Result<super::BackendResponse> {
                self.0.lock().unwrap().push(request.url);
                let body = r#"{"data":[{"id":"per_1","projectId":"prj","action":"bash","resource":"git *"}]}"#;
                Ok(super::BackendResponse {
                    status: 200,
                    body: futures::stream::iter([Ok(body.into())]).boxed(),
                })
            }
        }
        let seen = std::sync::Arc::new(Seen(Default::default()));
        let config = super::HttpClientConfig {
            base_url: "http://h".to_string(),
            directory: Some("/repo".to_string()),
            headers: Vec::new(),
        };
        let api = super::HttpServerApi::with_backend(config, seen.clone());
        assert_eq!(api.approvals("prj").await.unwrap()[0].resource, "git *");
        let url = seen.0.lock().unwrap()[0].clone();
        assert!(url.contains("projectID=prj"), "{url}");
        assert!(url.contains("location%5Bdirectory%5D=%2Frepo"), "{url}");
    }

    #[test]
    fn percent_encode_matches_encode_uri_component() {
        assert_eq!(percent_encode("/repo/sub dir"), "%2Frepo%2Fsub%20dir");
        assert_eq!(percent_encode("a-b_c.d~*!'()"), "a-b_c.d~*!'()");
        assert_eq!(percent_encode("héllo"), "h%C3%A9llo");
    }
}
