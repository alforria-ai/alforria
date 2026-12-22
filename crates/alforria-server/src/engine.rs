//! Per-directory production engine assembly — M7.2.
//!
//! TS wires one engine per instance node: `ToolRegistry` + `SessionPrompt`
//! and friends are Effect layers resolved from the instance's services
//! (`tool/registry.ts:211-250`, `prompt.ts:105-135`). The Rust port builds
//! the same graph eagerly in [`build_engine`] when an instance boots and
//! keeps it in the [`EngineStore`] keyed by the services the
//! [`LocationContext`](crate::middleware::location::LocationContext)
//! carries — the server's engine seam resolves through that store.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use alforria_core::session::agents::AgentRegistry;
use alforria_core::session::compaction::{CompactionDeps, SessionCompaction};
use alforria_core::session::instruction::{Instruction, InstructionFlags, InstructionPaths};
use alforria_core::session::llm::LlmStream;
use alforria_core::session::prompt::SessionPromptDeps;
use alforria_core::session::prompt::{CommandInput, ShellInput};
use alforria_core::session::prompt_input::Models as InputModels;
use alforria_core::session::prompt_input::{PromptError, PromptInput};
use alforria_core::session::r#loop::ModelSource;
use alforria_core::session::revert::{RevertDeps, RevertInput, SessionRevert};
use alforria_core::session::run_state::RunnerError;
use alforria_core::session::snapshot::Snapshot;
use alforria_core::session::subtask::{SessionSubtask, SubtaskDeps};
use alforria_core::session::summary::{SessionSummary, SummaryDeps};
use alforria_core::session::task_ops::ProductionTaskOps;
use alforria_core::session::workflow_ops::ProductionWorkflowOps;
use alforria_core::tool::def::InstanceContext;
use alforria_core::tool::registry::{RuntimeFlags, ToolRegistry};
use alforria_core::tool::task::BackgroundMode;
use alforria_core::tool::workflow::Workflows;
use alforria_core::{
    BackgroundJobService, Clock, CoreError, SessionError, SessionServices, WithParts,
};
use alforria_schema::file_diff::SnapshotFileDiff;
use alforria_schema::session_v1::V1SessionInfo;
use alforria_schema::workflow::{
    WorkflowDefinition, WorkflowRun, WorkflowSaveRequest, WorkflowStartRequest,
};
use futures::future::BoxFuture;

use crate::error::{ApiError, ServerError};
use crate::middleware::location::LocationContext;
use crate::state::{EngineFactory, SessionEngine, ToolRegistrySource};
use alforria_core::workflow::service::WorkflowService;
use alforria_core::workflow::{WorkflowError, WorkflowOps, WorkflowSettings};

/// `Config.boolean(name).pipe(Config.withDefault(false))` — Effect accepts
/// the same truthy strings as the project registry (project/registry.rs).
pub fn bool_env(name: &str) -> bool {
    std::env::var(name)
        .map(|value| matches!(value.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// `enabledByExperimental(name)` (runtime-flags.ts:11-14): the specific
/// flag, else `OPENCODE_EXPERIMENTAL`.
pub fn experimental_env(name: &str) -> bool {
    match std::env::var(name) {
        Ok(_) => bool_env(name),
        Err(_) => bool_env("OPENCODE_EXPERIMENTAL"),
    }
}

/// `flags.experimentalBackgroundSubagents`
/// (runtime-flags.ts:43).
pub fn background_subagents_enabled() -> bool {
    experimental_env("OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS")
}

// ---------------------------------------------------------------------------
// M7.7 — the provider runtime (crate::provider_runtime) supplies the
// model resolution + LLM request routing; the e2e tests script mock
// seams here.
// ---------------------------------------------------------------------------

/// The engine's MCP resource seam — the real service (M7.6).
#[derive(Clone)]
struct EngineMcp(Arc<alforria_core::mcp::McpService>);

impl alforria_core::session::tools::McpToolSource for EngineMcp {
    fn mcp_tools<'a>(
        &'a self,
    ) -> alforria_core::tool::def::BoxFuture<'a, Vec<alforria_core::session::tools::McpToolEntry>>
    {
        Box::pin(async move {
            self.0
                .tools()
                .await
                .into_iter()
                .map(|(key, tool)| {
                    let client = tool.client.clone();
                    let name = tool.def.name.clone();
                    alforria_core::session::tools::McpToolEntry {
                        key,
                        description: tool.def.description.clone().unwrap_or_default(),
                        input_schema: tool.def.input_schema.clone(),
                        execute: std::sync::Arc::new(
                            move |args: serde_json::Value,
                                  ctx: alforria_core::session::tools::McpToolCallContext| {
                                let client = client.clone();
                                let name = name.clone();
                                Box::pin(async move {
                                    let meta = serde_json::json!({
                                        "alforria": {
                                            "sessionID": ctx.session_id,
                                            "turnID": ctx.turn_id,
                                            "messageID": ctx.message_id,
                                            "callID": ctx.call_id,
                                            "agent": ctx.agent,
                                            "directory": ctx.directory,
                                        }
                                    });
                                    let raw = client
                                        .call_tool_with_meta(&name, args, Some(meta))
                                        .await
                                        .map_err(|err| err.to_string())?;
                                    let content = raw
                                        .get("content")
                                        .and_then(|value| value.as_array())
                                        .cloned()
                                        .unwrap_or_default();
                                    let structured = raw.get("structuredContent").cloned();
                                    let metadata = match raw.get("metadata") {
                                        Some(value @ serde_json::Value::Object(_)) => {
                                            value.clone()
                                        }
                                        _ => serde_json::json!({}),
                                    };
                                    Ok(alforria_core::session::tools::McpRawResult {
                                        content,
                                        structured_content: structured,
                                        metadata,
                                    })
                                })
                            },
                        ),
                    }
                })
                .collect()
        })
    }
}

impl alforria_core::session::prompt_input::McpResources for EngineMcp {
    fn read_resource<'a>(
        &'a self,
        client_name: &'a str,
        uri: &'a str,
    ) -> alforria_core::tool::def::BoxFuture<
        'a,
        Result<alforria_core::session::prompt_input::McpReadResource, String>,
    > {
        Box::pin(async move {
            let Some(value) = self.0.read_resource(client_name, uri).await? else {
                return Ok(alforria_core::session::prompt_input::McpReadResource::NotFound);
            };
            let contents = value
                .get("contents")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let items = contents
                .into_iter()
                .filter_map(|item| {
                    let text = item
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from);
                    let blob = item
                        .get("blob")
                        .and_then(serde_json::Value::as_str)
                        .map(String::from);
                    if text.is_none() && blob.is_none() {
                        return None;
                    }
                    Some(alforria_core::session::prompt_input::McpResourceItem {
                        text,
                        blob,
                        mime_type: item
                            .get("mimeType")
                            .and_then(serde_json::Value::as_str)
                            .map(String::from),
                        uri: item
                            .get("uri")
                            .and_then(serde_json::Value::as_str)
                            .map(String::from),
                    })
                })
                .collect();
            Ok(alforria_core::session::prompt_input::McpReadResource::Contents(items))
        })
    }
}

/// Production remote-instruction fetch/// Production remote-instruction fetch — `https://` config instruction
/// entries fetched with a 5 s timeout (instruction.ts:95-103). The trait is
/// sync and reqwest has no blocking feature here, so fetch on a thread.
struct HttpRemoteInstructions;

impl alforria_core::session::instruction::RemoteInstructions for HttpRemoteInstructions {
    fn fetch(&self, url: &str) -> String {
        let url = url.to_string();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            runtime
                .block_on(async {
                    let client = reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(5))
                        .build()?;
                    let response = client.get(&url).send().await?;
                    response.text().await
                })
                .ok()
        })
        .join()
        .ok()
        .flatten()
        .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// The per-instance engine: prompt facade + revert/summary services built
/// over the M5 graph, plus the background-job service for `sessionBackground`.
pub struct ProductionEngine {
    task_ops: Arc<ProductionTaskOps>,
    prompt: Arc<alforria_core::session::prompt::SessionPrompt>,
    revert: Arc<SessionRevert>,
    summary: Arc<SessionSummary>,
    /// The production tool registry — `/experimental/tool` reads this.
    registry: Arc<ToolRegistry>,
    background: Arc<BackgroundJobService>,
    share: Arc<alforria_core::share::SessionShare>,
    /// The MCP service — the `/mcp` route family reads this (M7.6).
    mcp: Arc<alforria_core::mcp::McpService>,
    /// The LSP service — `GET /lsp` reads this (M7.9).
    lsp: Arc<alforria_core::lsp::LspService>,
    /// The provider model resolution + LLM seam — the project-copy
    /// generate-name stream (M7.8).
    models: Arc<dyn alforria_core::session::r#loop::ModelSource>,
    defaults: Arc<dyn alforria_core::session::prompt_input::Models>,
    llm: Arc<dyn LlmStream>,
    /// Saved workflows + run progress (alforria extension).
    workflows: Arc<WorkflowService>,
    /// Scheduled and event-started turns (alforria extension).
    triggers: Arc<alforria_core::trigger::TriggerService>,
    /// Long-term memory records and transcript search (alforria extension).
    memory: Arc<alforria_core::memory::MemoryService>,
    /// The project `session_search` and `/memory` act for.
    project_id: String,
}

/// The [`SessionEngine`] surface (`state.rs`) over the M5 services. The
/// futures are `'static` — the facade clones into them (all `Arc` handles).
impl SessionEngine for ProductionEngine {
    fn prompt(&self, input: PromptInput) -> BoxFuture<'static, Result<WithParts, PromptError>> {
        let prompt = self.prompt.clone();
        let task_ops = self.task_ops.clone();
        Box::pin(async move { task_ops.prompt_reporting(&prompt, input).await })
    }

    fn loop_(
        &self,
        session_id: String,
    ) -> BoxFuture<'static, Result<WithParts, RunnerError<SessionError>>> {
        let prompt = self.prompt.clone();
        Box::pin(async move { prompt.loop_(&session_id).await })
    }

    fn command(&self, input: CommandInput) -> BoxFuture<'static, Result<WithParts, PromptError>> {
        let prompt = self.prompt.clone();
        Box::pin(async move { prompt.command(input).await })
    }

    fn shell(&self, input: ShellInput) -> BoxFuture<'static, Result<WithParts, SessionError>> {
        let prompt = self.prompt.clone();
        Box::pin(async move { prompt.shell(input).await })
    }

    fn fork_notice(&self, session_id: String) -> BoxFuture<'static, ()> {
        let prompt = self.prompt.clone();
        Box::pin(async move {
            if let Err(error) = prompt.fork_notice(&session_id).await {
                tracing::warn!("failed to add the fork notice to {session_id}: {error}");
            }
        })
    }

    fn goal(&self, session_id: &str) -> Option<alforria_core::session::goal::GoalState> {
        self.prompt.goals().read(session_id)
    }

    fn revert(
        &self,
        input: RevertInput,
    ) -> BoxFuture<'static, Result<V1SessionInfo, SessionError>> {
        let revert = self.revert.clone();
        Box::pin(async move { revert.revert(input).await })
    }

    fn unrevert(
        &self,
        session_id: String,
    ) -> BoxFuture<'static, Result<V1SessionInfo, SessionError>> {
        let revert = self.revert.clone();
        Box::pin(async move { revert.unrevert(&session_id).await })
    }

    fn cleanup(&self, session: &V1SessionInfo) -> Result<(), SessionError> {
        self.revert.cleanup(session)
    }

    fn diff(
        &self,
        session_id: &str,
        message_id: Option<&str>,
    ) -> Result<Vec<SnapshotFileDiff>, SessionError> {
        self.summary.diff(session_id, message_id)
    }

    fn share(&self, session: &V1SessionInfo) -> Result<(), String> {
        self.share.share(&session.id)
    }

    fn unshare(&self, session_id: &str) -> Result<(), String> {
        self.share.unshare(session_id)
    }

    fn auto_share(&self, session: &V1SessionInfo) {
        self.share.auto_share(session);
    }

    fn session_background<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.session_background_impl(session_id).await })
    }

    fn generate_copy_name<'a>(&'a self, context: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move {
            generate_copy_name(
                self.models.clone(),
                self.defaults.clone(),
                self.llm.clone(),
                context,
            )
            .await
        })
    }

    fn workflow_list(&self) -> BoxFuture<'static, Result<Vec<WorkflowDefinition>, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { Ok(workflows.definitions()) })
    }

    fn workflow_runs(&self) -> BoxFuture<'static, Result<Vec<WorkflowRun>, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { Ok(workflows.runs()) })
    }

    fn workflow_start(
        &self,
        request: WorkflowStartRequest,
    ) -> BoxFuture<'static, Result<WorkflowRun, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { workflows.start(request).map_err(workflow_error) })
    }

    fn workflow_get(
        &self,
        run_id: String,
    ) -> BoxFuture<'static, Result<Option<WorkflowRun>, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { Ok(workflows.get(&run_id)) })
    }

    fn workflow_wait(
        &self,
        run_id: String,
    ) -> BoxFuture<'static, Result<WorkflowRun, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { workflows.wait(&run_id).await.map_err(workflow_error) })
    }

    fn workflow_abort(
        &self,
        run_id: String,
    ) -> BoxFuture<'static, Result<WorkflowRun, ServerError>> {
        let workflows = self.workflows.clone();
        Box::pin(async move { workflows.abort(&run_id).await.map_err(workflow_error) })
    }

    fn workflow_save(
        &self,
        request: WorkflowSaveRequest,
    ) -> Result<WorkflowDefinition, ServerError> {
        self.workflows.save(request).map_err(workflow_error)
    }

    fn workflow_delete(&self, name: String) -> Result<bool, ServerError> {
        self.workflows.delete(&name).map_err(workflow_error)
    }

    fn triggers(&self) -> Option<Arc<alforria_core::trigger::TriggerService>> {
        Some(self.triggers.clone())
    }

    fn memory(&self) -> Option<(Arc<alforria_core::memory::MemoryService>, String)> {
        Some((self.memory.clone(), self.project_id.clone()))
    }
}

fn workflow_error(error: WorkflowError) -> ServerError {
    let message = error.to_string();
    match error {
        WorkflowError::Disabled => ServerError::Api(ApiError::Forbidden { message }),
        WorkflowError::Invalid(_) => ServerError::Api(ApiError::InvalidRequest {
            message,
            kind: None,
            field: None,
        }),
        WorkflowError::NotFound(_) => ServerError::Api(ApiError::not_found(message)),
        WorkflowError::Conflict(_) => ServerError::Api(ApiError::Conflict {
            message,
            resource: Some("workflow".to_string()),
        }),
        WorkflowError::Failed(_) => ServerError::Core(CoreError::Storage(message)),
    }
}

fn tool_error(error: WorkflowError) -> alforria_core::tool::error::ToolError {
    alforria_core::tool::error::ToolError::Failed(error.to_string())
}

/// The `Workflows` tool seam over the instance service.
struct WorkflowSeam(Arc<WorkflowService>);

impl Workflows for WorkflowSeam {
    fn list<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Vec<WorkflowDefinition>, alforria_core::tool::error::ToolError>> {
        Box::pin(async move { Ok(self.0.definitions()) })
    }

    fn start<'a>(
        &'a self,
        session_id: &'a str,
        mut request: WorkflowStartRequest,
    ) -> BoxFuture<'a, Result<WorkflowRun, alforria_core::tool::error::ToolError>> {
        request.session_id = Some(session_id.to_string());
        let service = self.0.clone();
        Box::pin(async move { service.start(request).map_err(tool_error) })
    }

    fn get<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<WorkflowRun>, alforria_core::tool::error::ToolError>> {
        Box::pin(async move { Ok(self.0.get(run_id)) })
    }

    fn latest_for_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<WorkflowRun>, alforria_core::tool::error::ToolError>> {
        Box::pin(async move { Ok(self.0.latest_for_session(session_id)) })
    }

    fn wait<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFuture<'a, Result<WorkflowRun, alforria_core::tool::error::ToolError>> {
        Box::pin(async move { self.0.wait(run_id).await.map_err(tool_error) })
    }

    fn abort<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFuture<'a, Result<WorkflowRun, alforria_core::tool::error::ToolError>> {
        Box::pin(async move { self.0.abort(run_id).await.map_err(tool_error) })
    }
}

impl ProductionEngine {
    /// The model-resolution seam the session loop runs on.
    #[cfg(test)]
    pub(crate) fn models(&self) -> Arc<dyn alforria_core::session::r#loop::ModelSource> {
        self.models.clone()
    }

    /// `sessionBackground` (`handlers/experimental.ts:178-193`): promote the
    /// session's running, non-background task jobs; `true` if any promoted.
    async fn session_background_impl(&self, session_id: &str) -> bool {
        if !background_subagents_enabled() {
            return false;
        }
        let jobs = self.background.list();
        let session = session_id;
        let promoted = futures::future::join_all(
            jobs.iter()
                .filter(|job| {
                    job.r#type == "task"
                        && job.status == alforria_core::session::background::Status::Running
                        && job
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("parentSessionId"))
                            .and_then(serde_json::Value::as_str)
                            == Some(session)
                        && job.metadata.as_ref().and_then(|m| m.get("background"))
                            != Some(&serde_json::Value::Bool(true))
                })
                .map(|job| self.background.promote(&job.id)),
        )
        .await;
        promoted.into_iter().any(|job| job.is_some())
    }
}

// ---------------------------------------------------------------------------
// Assembly
// ---------------------------------------------------------------------------

/// The hidden `project-copy-name` agent (`handlers/project-copy.ts:7-14`).
fn copy_name_agent() -> alforria_core::session::agents::AgentInfo {
    alforria_core::session::agents::AgentInfo {
        name: "project-copy-name".to_string(),
        description: None,
        mode: alforria_core::tool::def::AgentMode::Primary,
        native: Some(true),
        hidden: Some(true),
        top_p: None,
        temperature: None,
        color: None,
        permission: Default::default(),
        model: None,
        variant: None,
        prompt: Some(String::new()),
        options: Default::default(),
        steps: None,
    }
}

/// `slugify` (`handlers/project-copy.ts:71-78`).
fn copy_name_slugify(input: &str) -> String {
    let mut out = String::new();
    for char in input.trim().to_lowercase().chars() {
        if char.is_ascii_lowercase() || char.is_ascii_digit() {
            out.push(char);
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// `generateName` (`handlers/project-copy.ts:22-69`) — the one-shot LLM
/// stream; every failure path degrades to `Slug.create()`.
async fn generate_copy_name(
    models: Arc<dyn alforria_core::session::r#loop::ModelSource>,
    defaults: Arc<dyn alforria_core::session::prompt_input::Models>,
    llm: Arc<dyn LlmStream>,
    context: &str,
) -> String {
    let text = context.trim();
    if text.is_empty() {
        return alforria_core::session::agents::slug_create();
    }
    let agent = copy_name_agent();
    let resolve = async {
        // `provider.defaultModel()` — the catch swallows errors into the
        // `Slug.create()` fallback.
        let fallback = defaults.default_model().await.map_err(|_| ())?;
        let model = match models.get_small_model(&fallback.provider_id).await {
            Some(model) => model,
            None => models
                .get_model(&fallback.provider_id, &fallback.id, "")
                .await
                .map_err(|_| ())?,
        };
        let Ok(session_id) = alforria_core::session::ids::SessionId::descending(None) else {
            return Err(());
        };
        let Ok(message_id) = alforria_core::session::ids::MessageId::ascending(None) else {
            return Err(());
        };
        let user = alforria_schema::session_v1::V1Message::User {
            id: message_id.clone(),
            session_id: session_id.clone(),
            time: alforria_schema::session_v1::UserTime {
                created: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default() as f64,
            },
            format: None,
            summary: None,
            agent: agent.name.clone(),
            model: alforria_schema::session_v1::V1UserModel {
                provider_id: model.llm.provider_id.clone(),
                model_id: model.llm.id.clone(),
                variant: None,
            },
            system: None,
            tools: None,
        };
        let input = alforria_core::session::llm::StreamInput {
            user,
            session_id,
            parent_session_id: None,
            project_id: None,
            client: "cli".to_string(),
            model: model.llm.clone(),
            agent: agent.clone(),
            permission: None,
            system: Vec::new(),
            messages: vec![alforria_llm::schema::messages::Message::user(format!(
                "Generate a short 2-3 word name that describes this task:\n{text}"
            ))],
            small: true,
            tools: Vec::new(),
            retries: Some(2),
            tool_choice: None,
        };
        Ok::<_, ()>((
            llm.stream(input),
            model.llm.id.clone(),
            model.llm.provider_id.clone(),
        ))
    };
    let Ok((stream, _, _)) = resolve.await else {
        return alforria_core::session::agents::slug_create();
    };
    // `Stream.filter(LLMEvent.is.textDelta).map((e) => e.text).mkString`
    let mut result = String::new();
    let mut stream = stream;
    use futures::StreamExt;
    while let Some(event) = stream.next().await {
        match event {
            Ok(alforria_llm::schema::events::LlmEvent::TextDelta { text, .. }) => {
                result.push_str(&text);
            }
            Err(_) => return alforria_core::session::agents::slug_create(),
            _ => {}
        }
    }
    let output = result.trim();
    if output.is_empty() {
        return alforria_core::session::agents::slug_create();
    }
    let words: Vec<&str> = output.split_whitespace().take(3).collect();
    copy_name_slugify(&words.join(" "))
}

/// `Agent.Service` access for tools — the registry knows the full
/// `Agent.Info` records; the tool system needs the reduced slice
/// (`registry.ts` resolves the same Effect service for both).
#[derive(Clone)]
/// `sys.environment` / `sys.skills` / `sys.mcp` (system.ts:69-137) —
/// the server-side system-prompt inputs: the environment block, the
/// `<available_skills>` list, and `<mcp_instructions>`.
struct EngineSystemPrompts {
    agents: AgentRegistry,
    skills: Arc<alforria_core::tool::skill::SkillService>,
    mcp: Arc<alforria_core::mcp::McpService>,
    directory: PathBuf,
    worktree: PathBuf,
    memory: Arc<alforria_core::memory::MemoryService>,
    sessions: alforria_core::session::store::SessionStore,
    /// `prompt.*` from the config.
    options: alforria_core::session::system::PromptOptions,
}

impl alforria_core::session::r#loop::SystemPrompts for EngineSystemPrompts {
    fn memory(&self, session_id: &str) -> Option<String> {
        // A session whose restriction cannot be read is shown what an
        // unrestricted one is: the smaller set.
        let restricted = self.sessions.is_restricted(session_id).unwrap_or(false);
        self.memory.injection_for(restricted)
    }

    fn environment(&self, model: &alforria_core::session::llm::LlmModel) -> Vec<String> {
        alforria_core::session::system::environment_with(
            &self.options,
            &alforria_core::session::system::EnvironmentModel {
                provider_id: model.provider_id.clone(),
                id: model.id.clone(),
                api_id: model.api_id.clone(),
            },
            &alforria_core::session::system::EnvironmentContext {
                directory: self.directory.display().to_string(),
                worktree: self.worktree.display().to_string(),
                vcs: self.worktree.join(".git").exists(),
            },
            Vec::new(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        )
    }

    fn skills<'a>(
        &'a self,
        agent: &'a str,
    ) -> alforria_core::tool::def::BoxFuture<'a, Option<String>> {
        let Some(info) = self.agents.get(agent).cloned() else {
            return Box::pin(async move { None });
        };
        let available: Vec<_> = self.skills.all().into_iter().cloned().collect();
        let options = self.options.clone();
        Box::pin(
            async move { alforria_core::session::system::skills_with(&options, &info, &available) },
        )
    }

    fn mcp<'a>(
        &'a self,
        agent: &'a str,
        permission: &'a Option<alforria_schema::permission_v1::PermissionV1Ruleset>,
    ) -> alforria_core::tool::def::BoxFuture<'a, Option<String>> {
        let Some(info) = self.agents.get(agent).cloned() else {
            return Box::pin(async move { None });
        };
        let mcp = self.mcp.clone();
        let permission = permission.clone();
        Box::pin(async move {
            let items = mcp
                .instructions()
                .await
                .into_iter()
                .map(|item| alforria_core::session::system::McpInstruction {
                    name: item.name,
                    tools: item.tools,
                    instructions: item.instructions,
                })
                .collect::<Vec<_>>();
            alforria_core::session::system::mcp(&info, permission.as_ref(), &items)
        })
    }
}

struct RegistryAgents(AgentRegistry);

impl alforria_core::tool::def::Agents for RegistryAgents {
    fn get<'a>(
        &'a self,
        agent: &'a str,
    ) -> alforria_core::tool::def::BoxFuture<
        'a,
        Result<alforria_core::tool::def::AgentInfo, alforria_core::tool::error::ToolError>,
    > {
        let info = self.0.get(agent).cloned();
        Box::pin(async move {
            info.map(|info| alforria_core::tool::def::AgentInfo {
                name: info.name,
                description: info.description,
                mode: info.mode,
                permission: info.permission,
            })
            .ok_or_else(|| {
                alforria_core::tool::error::ToolError::Failed(format!("Unknown agent {agent}"))
            })
        })
    }

    fn list<'a>(
        &'a self,
    ) -> alforria_core::tool::def::BoxFuture<'a, Vec<alforria_core::tool::def::AgentInfo>> {
        let list = self
            .0
            .list()
            .into_iter()
            .map(|info| alforria_core::tool::def::AgentInfo {
                name: info.name,
                description: info.description,
                mode: info.mode,
                permission: info.permission,
            })
            .collect();
        Box::pin(async move { list })
    }
}

/// Everything the engine build closes over from the instance boot.
pub struct EngineInput {
    pub services: Arc<SessionServices>,
    pub background: Arc<BackgroundJobService>,
    pub config: Arc<alforria_core::config::schema::Config>,
    /// `config.directories()` — the config dirs skill discovery scans.
    pub config_dirs: Vec<PathBuf>,
    pub directory: PathBuf,
    pub worktree: PathBuf,
    pub paths: alforria_core::GlobalPaths,
    /// The provider runtime inputs — the models-dev catalog and the
    /// `auth.json` store (M7.7).
    pub runtime: EngineRuntime,
    /// Injectable provider-runtime seams — production runs the M7.7
    /// runtime; the e2e tests script a mock LLM here.
    pub seams: EngineSeams,
}

/// The M7.7 provider-runtime inputs.
#[derive(Clone)]
pub struct EngineRuntime {
    pub catalog: crate::state::CatalogSource,
    pub auth: Arc<dyn crate::state::AuthStore>,
    /// Whether this process runs the trigger scheduler
    /// ([`crate::ListenOptions::schedule`]).
    pub schedule: bool,
}

/// Provider-runtime + share seams: `None` falls back to the unwired M7.7
/// stubs / the real HTTP share client.
#[derive(Clone, Default)]
pub struct EngineSeams {
    pub llm: Option<Arc<dyn LlmStream>>,
    pub models: Option<Arc<dyn ModelSource>>,
    pub input_models: Option<Arc<dyn InputModels>>,
    pub share_http: Option<Arc<dyn alforria_core::share::ShareHttp>>,
    /// Where the engine looks up ambient credentials (`LIBERTAI_API_KEY`
    /// for the search backend). `None` is the process environment; a test
    /// passes [`no_ambient_env`] so a key in the developer's shell cannot
    /// change what the scripted model is offered.
    pub env: Option<EnvLookup>,
    /// The source of the built-in LibertAI model list. `None` is the
    /// embedded snapshot — no cache file, no network — which is what every
    /// fixture gets; the process entry point passes the real one.
    pub libertai_catalog: Option<alforria_core::libertai::LibertaiCatalog>,
    /// The LibertAI account endpoints and session sidecar the sign-in
    /// routes use. `None` is offline, with the sidecar under the context's
    /// data directory; the process entry point passes the real ones.
    pub libertai_endpoints: Option<alforria_core::libertai::auth::Endpoints>,
    /// Tools an embedder registers beside the built-ins: the registry's
    /// custom slot (`ToolRegistry::new`). They are offered and asked for
    /// like every tool, under the same permission rules. What they answer
    /// is outside content unless the def is `trusted`.
    pub custom_tools: Vec<alforria_core::tool::def::ToolDef>,
}

/// See [`EngineSeams::env`].
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// An [`EnvLookup`] that finds nothing.
pub fn no_ambient_env() -> Option<EnvLookup> {
    Some(Arc::new(|_| None))
}

impl EngineSeams {
    fn env(&self, name: &str) -> Option<String> {
        match &self.env {
            Some(lookup) => lookup(name),
            None => std::env::var(name).ok(),
        }
    }
}

/// `Shell.preferred` (core/shell.ts:205-208) — config value, else `$SHELL`,
/// else the platform default.
fn preferred_shell(config_shell: Option<&str>) -> String {
    config_shell.map(str::to_string).unwrap_or_else(|| {
        std::env::var("SHELL")
            .ok()
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| "sh".to_string())
    })
}

/// `Config.string("OPENCODE_CLIENT").pipe(Config.withDefault("cli"))`
/// (runtime-flags.ts:56).
fn client_env() -> String {
    std::env::var("OPENCODE_CLIENT").unwrap_or_else(|_| "cli".to_string())
}

/// `positiveInteger("OPENCODE_EXPERIMENTAL_BASH_DEFAULT_TIMEOUT_MS")`
/// (runtime-flags.ts:53) with the `?? 2 * 60 * 1000` default
/// (shell.ts:347).
fn bash_timeout_ms() -> u64 {
    std::env::var("OPENCODE_EXPERIMENTAL_BASH_DEFAULT_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(2 * 60 * 1000)
}

/// `prompt.*` from the config, as the system-prompt builder takes it.
fn prompt_options(
    config: &alforria_core::config::schema::Config,
) -> alforria_core::session::system::PromptOptions {
    use alforria_core::config::extension::PromptEnvironment;
    use alforria_core::session::system::{EnvironmentBlock, PromptOptions};
    let prompt = config.prompt.clone().unwrap_or_default();
    PromptOptions {
        environment: match prompt.environment {
            None | Some(PromptEnvironment::Switch(true)) => EnvironmentBlock::Standard,
            Some(PromptEnvironment::Switch(false)) => EnvironmentBlock::Off,
            Some(PromptEnvironment::Template(template)) => EnvironmentBlock::Template(template),
        },
        model_identity: prompt.model_identity.unwrap_or(true),
        empty_skills: prompt.empty_skills.unwrap_or(true),
    }
}

/// The search backend the `websearch` tool uses instead of upstream's
/// providers: what `websearch.provider` in the config names — `"libertai"`
/// (LibertAI search, with the libertai provider's key) or `"http"`. With
/// no `websearch.provider` there is none, and the tool is upstream's:
/// offered to the same models, answered by the same providers. A LibertAI
/// key alone does not switch it (it used to: someone who already searched
/// through Exa or Parallel was moved to LibertAI search by signing in).
/// `websearch` is read from the user's own config only (`EXTENSION_KEYS`),
/// so the address and headers are theirs.
fn search_backend(
    config: &alforria_core::config::schema::Config,
    auth: &dyn crate::state::AuthStore,
    seams: &EngineSeams,
) -> Option<alforria_core::tool::websearch::HttpSearch> {
    use alforria_core::tool::websearch::HttpSearch;
    let websearch = config.websearch.clone().unwrap_or_default();
    let libertai_key = || {
        seams
            .env("LIBERTAI_API_KEY")
            .filter(|key| !key.is_empty())
            .or_else(|| {
                let stored = auth.all().ok()?;
                let entry = stored.get(alforria_core::libertai::LIBERTAI_PROVIDER_ID)?;
                entry
                    .get("key")
                    .or_else(|| entry.get("access"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|key| !key.is_empty())
                    .map(String::from)
            })
    };
    match websearch.provider.as_deref() {
        Some("http") => {
            let url = websearch
                .url
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
            let Some(url) = url else {
                tracing::warn!(
                    "websearch.provider is \"http\" but websearch.url is not an http(s) URL"
                );
                return None;
            };
            Some(HttpSearch {
                id: "http".to_string(),
                label: "Web Search".to_string(),
                url,
                headers: websearch.headers.unwrap_or_default().into_iter().collect(),
            })
        }
        Some("libertai") => {
            let backend = libertai_key().map(|key| HttpSearch::libertai(&key));
            if backend.is_none() {
                tracing::warn!(
                    "websearch.provider is \"libertai\" but the libertai provider has no key"
                );
            }
            backend
        }
        // Unset, or any other value (for example "exa"): upstream's choice.
        None | Some(_) => None,
    }
}

/// Build the per-instance engine (the M6 `SessionEngine` seam over the M5
/// service graph). Mirrors the M5.7 test-support harness with production
/// deps: the merged config, real tools and the background-job service.
pub fn build_engine(input: &EngineInput) -> Result<Arc<ProductionEngine>, ServerError> {
    let services = &input.services;
    let clock: Arc<dyn Clock> = Arc::new(alforria_core::catalog::SystemClock);
    let instance = InstanceContext {
        directory: input.directory.clone(),
        worktree: input.worktree.clone(),
        write_guard: None,
    };
    let context = alforria_core::session::store::SessionContext {
        project_id: services
            .instance_location()
            .map(|location| location.project.id)
            .unwrap_or_else(|| "global".to_string()),
        directory: input.directory.clone(),
        worktree: input.worktree.clone(),
        workspace_id: None,
    };
    let workflow_ops = ProductionWorkflowOps::new(
        services.sessions.clone(),
        services.messages.clone(),
        context.clone(),
        services.agents.clone(),
        input
            .config
            .experimental
            .as_ref()
            .and_then(|experimental| experimental.primary_tools.clone())
            .unwrap_or_default(),
    );
    let workflow_config = input.config.workflows.clone().unwrap_or_default();
    let workflow_settings = WorkflowSettings {
        directory: input.directory.clone(),
        worktree: input.worktree.clone(),
        config: input.paths.config.clone(),
        home: input.paths.home.clone(),
        config_dirs: input.config_dirs.clone(),
        paths: workflow_config.paths.clone().unwrap_or_default(),
        state: input.paths.state.clone(),
        enabled: workflow_config.enabled.unwrap_or(true) && !bool_env("OPENCODE_DISABLE_WORKFLOWS"),
        max_concurrent: std::env::var("OPENCODE_WORKFLOW_MAX_CONCURRENT_AGENTS")
            .ok()
            .and_then(|value| value.parse().ok())
            .or(workflow_config.max_concurrent.map(|value| value as usize))
            .unwrap_or(WorkflowSettings::DEFAULT_MAX_CONCURRENT),
        max_agents: WorkflowSettings::DEFAULT_MAX_AGENTS,
        claude_compat: workflow_config.claude_compat.unwrap_or(true)
            && !bool_env("OPENCODE_DISABLE_CLAUDE_CODE"),
        project_config: !bool_env("OPENCODE_DISABLE_PROJECT_CONFIG"),
    };
    let workflows = WorkflowService::new(
        workflow_ops.clone() as Arc<dyn WorkflowOps>,
        workflow_settings,
    );
    // Memory (alforria extension): off unless the config turns it on.
    let memory_config = input.config.memory.clone().unwrap_or_default();
    let memory_inject = memory_config.inject.clone().unwrap_or_default();
    let memory_global =
        memory_config.scope == Some(alforria_core::config::extension::MemoryScope::Global);
    let project_id = context.project_id.clone();
    let memory = alforria_core::memory::MemoryService::new(
        services.storage.clone(),
        Some(services.events.clone()),
        clock.clone(),
        alforria_core::memory::MemorySettings {
            enabled: memory_config.enabled == Some(true) && !bool_env("OPENCODE_DISABLE_MEMORY"),
            project_id: if memory_global {
                alforria_core::GLOBAL_ID.to_string()
            } else {
                project_id.clone()
            },
            global: memory_global,
            // The key of a `global` project's records and sessions: the
            // instance's directory, resolved as the allowlist resolved it
            // (`state::resolve_directory`) and once more by the guard's
            // resolver, so two spellings of one directory are one key and a
            // link is the place it leads to.
            directory: alforria_core::protect::resolve_path(&input.directory)
                .unwrap_or_else(|_| input.directory.clone())
                .display()
                .to_string(),
            inject_recent: memory_inject
                .recent
                .map(|value| value as usize)
                .unwrap_or(alforria_core::memory::MemorySettings::DEFAULT_INJECT_RECENT),
            inject_max_chars: memory_inject
                .max_chars
                .map(|value| value as usize)
                .unwrap_or(alforria_core::memory::MemorySettings::DEFAULT_INJECT_MAX_CHARS),
            inject_unverified: memory_inject.unverified == Some(true),
            flush_before_compaction: memory_config.flush_before_compaction == Some(true),
        },
    );
    // Triggers (alforria extension): the config's plus the stored ones.
    let trigger_ops = alforria_core::session::trigger_ops::ProductionTriggerOps::new(
        services.sessions.clone(),
        services.agents.clone(),
        context.clone(),
    );
    let trigger_config = input.config.triggers.clone().unwrap_or_default();
    let triggers = alforria_core::trigger::TriggerService::new(
        trigger_ops.clone(),
        services.events.clone(),
        services.storage.clone(),
        clock.clone(),
        alforria_core::trigger::TriggerSettings {
            directory: input.directory.clone(),
            project_id: context.project_id.clone(),
            home: input.paths.home.clone(),
            enabled: trigger_config.enabled.unwrap_or(true)
                && !bool_env("OPENCODE_DISABLE_TRIGGERS"),
            // Unless `triggers.enabled` says so, triggers wait for there to
            // be one: no scheduler and no `schedule` tool for a directory
            // that has none.
            on_demand: trigger_config.enabled.is_none(),
            concurrency: trigger_config
                .concurrency
                .map(|value| value.max(1) as usize)
                .unwrap_or(alforria_core::trigger::TriggerSettings::DEFAULT_CONCURRENCY),
            max_watched: trigger_config
                .max_watched
                .map(|value| value as usize)
                .unwrap_or(alforria_core::trigger::TriggerSettings::DEFAULT_MAX_WATCHED),
            // A turn writes here; a watch that saw it would fire itself.
            ignore: vec![
                input.paths.data.clone(),
                input.paths.state.clone(),
                input.paths.cache.clone(),
            ],
            config: input.config.trigger.clone().unwrap_or_default(),
            webhook_min_interval_ms: trigger_config
                .webhook_min_interval
                .map(|interval| interval.get().as_millis() as u64)
                .unwrap_or(
                    alforria_core::trigger::TriggerSettings::DEFAULT_WEBHOOK_MIN_INTERVAL_MS,
                ),
            // One process schedules a directory's triggers, among those
            // that share the data directory.
            lock_dir: Some(input.paths.data.join("lock")),
        },
    );

    // Provider-runtime seams — the M7.7 production runtime (models +
    // route sender) unless the e2e tests script a mock LLM here.
    // The runtime keeps the auth store and rebuilds its provider state
    // when credentials change, so a sign-in reaches this instance without
    // a dispose (see `RuntimeModels`).
    let runtime_models = crate::provider_runtime::RuntimeModels::new(
        crate::provider::load_catalog(&input.runtime.catalog)?,
        &input.config,
        &alforria_core::ConfigLoader::new().load_trusted(&alforria_core::LoadParams::new(
            input.directory.clone(),
            input.paths.clone(),
        ))?,
        input.runtime.auth.clone(),
        &input.paths,
    )?;
    let models: Arc<dyn ModelSource> = input
        .seams
        .models
        .clone()
        .unwrap_or_else(|| Arc::new(runtime_models.clone()));
    let input_models: Arc<dyn InputModels> = input
        .seams
        .input_models
        .clone()
        .unwrap_or_else(|| Arc::new(runtime_models.clone()));
    let llm: Arc<dyn LlmStream> = input.seams.llm.clone().unwrap_or_else(|| {
        Arc::new(alforria_core::session::llm::LlmStreamImpl::new(Arc::new(
            crate::provider_runtime::RouteLlmSender::default(),
        )))
    });
    // M7.3: the production git snapshot behind the M5 `Snapshot` seam
    // (`snapshot/index.ts`) — non-git instances fall back to the no-op.
    let snapshot: Arc<dyn Snapshot> = services
        .instance_location()
        .map(|location| {
            alforria_core::session::snapshot::GitSnapshot::new(
                alforria_core::session::snapshot::GitSnapshotInput {
                    directory: input.directory.clone(),
                    worktree: input.worktree.clone(),
                    project_id: location.project.id.clone(),
                    vcs_is_git: matches!(
                        location.project.vcs,
                        Some(alforria_schema::project::ProjectVcs::Git)
                    ),
                    snapshot_enabled: input.config.snapshot != Some(false),
                    data: input.paths.data.clone(),
                },
            ) as Arc<dyn Snapshot>
        })
        .unwrap_or_else(|| Arc::new(alforria_core::session::snapshot::DisabledSnapshot));

    // Production TaskOps + the full tool registry (registry.ts:240-249).
    // M7.9: the production LSP service (lsp/lsp.ts) — one per instance.
    let lsp = alforria_core::lsp::LspService::new(alforria_core::lsp::LspInput {
        lsp: input.config.lsp.clone(),
        directory: input.directory.clone(),
        worktree: input.worktree.clone(),
        paths: input.paths.clone(),
        events: Some(services.events.clone()),
        flags: alforria_core::lsp::server::Flags::from_env(),
    });
    // No language server on, or configured from, the upload area while
    // tokens below `admin` can upload into it.
    lsp.exclude({
        let (sessions, directory) = (services.sessions.clone(), input.directory.clone());
        Arc::new(move || {
            sessions
                .untooled_upload_directories()
                .iter()
                .map(|upload| directory.join(upload))
                .collect()
        })
    });
    let edit_lsp: Arc<dyn alforria_core::tool::edit::Lsp> = lsp.clone();
    // `FileSystem.Event.Edited` / `Watcher.Event.Updated` from the
    // edit/write/apply_patch tools (edit.ts:115,159, write.ts:68,
    // apply_patch.ts:256).
    let file_events: Arc<dyn alforria_core::tool::edit::FileEvents> = Arc::new(
        alforria_core::tool::edit::BusFileEvents::new(services.events.clone()),
    );
    let read_lsp: Arc<dyn alforria_core::tool::read::ReadLsp> = lsp.clone();
    let ops = ProductionTaskOps::new(
        services.sessions.clone(),
        services.messages.clone(),
        services.agents.clone(),
        context,
        services.status.clone(),
    );
    let truncate = Arc::new(
        alforria_core::tool::truncate::TruncateService::default_limits(
            input.paths.data.join("tool-output"),
        ),
    );
    let agents: Arc<dyn alforria_core::tool::def::Agents> =
        Arc::new(RegistryAgents(services.agents.clone()));
    let background_enabled = background_subagents_enabled();
    let task = alforria_core::tool::task::task_tool(
        truncate.clone(),
        agents.clone(),
        ops.clone(),
        input
            .config
            .subagent_depth
            .map(|depth| depth.max(1) as usize)
            .unwrap_or(1),
        input
            .config
            .experimental
            .as_ref()
            .and_then(|experimental| experimental.primary_tools.clone())
            .unwrap_or_default(),
        if background_enabled {
            BackgroundMode::Enabled
        } else {
            BackgroundMode::Disabled
        },
        if background_enabled {
            Some(input.background.clone())
        } else {
            None
        },
    );
    let question = alforria_core::tool::question::question_tool(
        truncate.clone(),
        agents.clone(),
        services.question.clone(),
    );
    let ripgrep: Arc<dyn alforria_core::tool::ripgrep::Ripgrep> =
        Arc::new(alforria_core::tool::ripgrep::RipgrepService);
    let todo = alforria_core::tool::todo::todo_tool(
        truncate.clone(),
        agents.clone(),
        Arc::new(
            alforria_core::tool::todo::TodoService::new(services.storage.clone())
                .with_events(services.events.clone()),
        ),
    );
    // M7.6: the per-instance MCP service (mcp/index.ts MCP.Service).
    let mcp_service = Arc::new(alforria_core::mcp::McpService::new(
        alforria_core::mcp::McpServiceInput {
            directory: input.directory.clone(),
            data_dir: input.paths.data.clone(),
            mcp: input.config.mcp.clone().unwrap_or_default(),
            mcp_timeout: input
                .config
                .experimental
                .as_ref()
                .and_then(|experimental| experimental.mcp_timeout)
                .map(|timeout| timeout.get()),
            events: Some(services.events.clone()),
        },
    ));
    // The skills available to the `skill` tool — also injected into the
    // system prompt via `EngineSystemPrompts` (`sys.skills`).
    let skill_service = Arc::new(alforria_core::tool::skill::SkillService::discover(
        &alforria_core::tool::skill::SkillDiscovery {
            directories: input.config_dirs.clone(),
            paths: input
                .config
                .skills
                .as_ref()
                .and_then(|skills| skills.paths.clone())
                .unwrap_or_default(),
            directory: input.directory.clone(),
            worktree: input.worktree.clone(),
            home: input.paths.home.clone(),
        },
    ));
    // alforria's own search backend, if one is configured.
    let search_backend = search_backend(&input.config, input.runtime.auth.as_ref(), &input.seams);
    // Websearch env keys are read once at boot (WebSearchEnv::default).
    let websearch = alforria_core::tool::websearch::websearch_tool(
        truncate.clone(),
        agents.clone(),
        Arc::new(ReqwestMcpHttpClient),
        alforria_core::tool::websearch::WebSearchFlags {
            exa: bool_env("OPENCODE_ENABLE_EXA") || experimental_env("OPENCODE_EXPERIMENTAL_EXA"),
            parallel: bool_env("OPENCODE_ENABLE_PARALLEL")
                || experimental_env("OPENCODE_EXPERIMENTAL_PARALLEL"),
        },
        Arc::new(alforria_core::tool::websearch::SystemYear),
        alforria_core::tool::websearch::WebSearchEnv {
            backend: search_backend.clone(),
            ..Default::default()
        },
    );
    // `Tool.init(shell)` — the def renders the bash prompt; `render` is
    // pure (no runtime needed), so a plain block_on suffices.
    let shell = futures::executor::block_on(
        alforria_core::tool::shell::ShellTool::new(
            preferred_shell(input.config.shell.as_deref()),
            bash_timeout_ms(),
            truncate.clone(),
            Arc::new(alforria_core::tool::shell::TokioSpawner),
        )
        .with_observer({
            let (events, ops) = (services.events.clone(), ops.clone());
            Arc::new(move |job, change| {
                use alforria_core::tool::shell::jobs;
                let _ = events.publish(
                    &jobs::SHELLS_CHANGED,
                    jobs::changed(&job.session_id),
                    Default::default(),
                );
                if change == jobs::Change::Ended {
                    let (ops, job) = (ops.clone(), job.clone());
                    tokio::spawn(async move { ops.report_shell(job).await });
                }
            })
        })
        .def(agents.clone()),
    );
    let mut builtin = vec![
        alforria_core::tool::invalid::invalid_tool(truncate.clone(), agents.clone()),
        question,
        shell,
        alforria_core::tool::read::read_tool(
            truncate.clone(),
            agents.clone(),
            Some(read_lsp.clone()),
        ),
        alforria_core::tool::glob::glob_tool(truncate.clone(), agents.clone(), ripgrep.clone()),
        alforria_core::tool::grep::grep_tool(truncate.clone(), agents.clone(), ripgrep.clone()),
        alforria_core::tool::edit::edit_tool(
            truncate.clone(),
            agents.clone(),
            Some(edit_lsp.clone()),
            None,
            Some(file_events.clone()),
        ),
        alforria_core::tool::write::write_tool(
            truncate.clone(),
            agents.clone(),
            Some(edit_lsp.clone()),
            None,
            Some(file_events.clone()),
        ),
        task,
        alforria_core::tool::subagents::subagents_tool(
            truncate.clone(),
            agents.clone(),
            ops.clone(),
        ),
        alforria_core::tool::shells::shells_tool(truncate.clone(), agents.clone(), ops.clone()),
        alforria_core::tool::webfetch::webfetch_tool(
            truncate.clone(),
            agents.clone(),
            alforria_core::tool::webfetch::reqwest_client(),
        ),
        todo,
        websearch,
        alforria_core::tool::skill::skill_tool(
            truncate.clone(),
            agents.clone(),
            skill_service.clone(),
            ripgrep.clone(),
        ),
        alforria_core::tool::workflow::workflow_tool(
            truncate.clone(),
            agents.clone(),
            Arc::new(WorkflowSeam(workflows.clone())),
        ),
        alforria_core::tool::apply_patch::apply_patch_tool(
            truncate.clone(),
            agents.clone(),
            Some(edit_lsp.clone()),
            None,
            Some(file_events.clone()),
        ),
    ];
    // `(questionEnabled ? [tool.question] : [])` — question's slot is
    // right after `invalid` (registry.ts:242).
    let question_enabled = matches!(client_env().as_str(), "app" | "cli" | "desktop")
        || bool_env("OPENCODE_ENABLE_QUESTION_TOOL");
    if !question_enabled {
        builtin.remove(1);
    }
    if !workflows.enabled() {
        builtin.retain(|tool| tool.id != "workflow");
    }
    // -- always-on assistant tools (alforria extension): keep this block
    //    contiguous, after the upstream tools ---------------------------------
    if triggers.enabled() {
        builtin.push(alforria_core::tool::schedule::schedule_tool(
            truncate.clone(),
            agents.clone(),
            triggers.clone(),
            Arc::new(alforria_core::tool::schedule::SessionTree {
                sessions: services.sessions.clone(),
                agents: services.agents.clone(),
            }),
        ));
    }
    if memory.enabled() {
        let sessions = services.sessions.clone();
        builtin.push(alforria_core::tool::memory::memory_tool(
            truncate.clone(),
            agents.clone(),
            memory.clone(),
            Arc::new({
                let sessions = sessions.clone();
                move |session_id: &str| sessions.seen_outside_content(session_id)
            }),
            // A restriction that cannot be read counts as one.
            Arc::new({
                let sessions = sessions.clone();
                move |session_id: &str| sessions.is_restricted(session_id).unwrap_or(true)
            }),
            Arc::new({
                let sessions = sessions.clone();
                move |session_id: &str| sessions.started_by_outside_input(session_id)
            }),
        ));
        builtin.push(alforria_core::tool::memory::session_search_tool(
            truncate.clone(),
            agents.clone(),
            memory.clone(),
            project_id.clone(),
            // A restriction that cannot be read counts as one.
            Arc::new(move |session_id: &str| sessions.is_restricted(session_id).unwrap_or(true)),
        ));
    }
    // -- end of the always-on assistant tools ---------------------------------
    let registry = Arc::new(
        ToolRegistry::new(
            builtin,
            input.seams.custom_tools.clone(),
            RuntimeFlags {
                client: client_env(),
                enable_question_tool: bool_env("OPENCODE_ENABLE_QUESTION_TOOL"),
                enable_exa: bool_env("OPENCODE_ENABLE_EXA"),
                enable_parallel: bool_env("OPENCODE_ENABLE_PARALLEL"),
                experimental_code_mode: false,
                experimental_lsp_tool: false,
                experimental_plan_mode: false,
            },
            agents.clone(),
        )
        .map_err(|err| ServerError::Core(CoreError::Storage(err.to_string())))?
        .with_websearch_backend(search_backend.is_some())
        // `schedule` is offered while triggers are in use here: asked at
        // each request, so the first trigger created over HTTP brings the
        // tool with it.
        .with_gate("schedule", {
            let triggers = triggers.clone();
            Arc::new(move || triggers.active())
        })
        .with_descriptions(
            input
                .config
                .tool
                .iter()
                .flatten()
                .map(|(name, tool)| {
                    (
                        name.clone(),
                        alforria_core::tool::registry::DescriptionOverride {
                            description: tool.description.clone(),
                            append: tool.description_append.clone(),
                        },
                    )
                })
                .collect(),
        ),
    );

    // Subtask driver + summary + revert + compaction.
    let subtasks: Arc<dyn alforria_core::session::r#loop::Subtasks> =
        Arc::new(SessionSubtask::new(SubtaskDeps {
            sessions: services.sessions.clone(),
            events: services.events.clone(),
            agents: services.agents.clone(),
            models: models.clone(),
            registry: (*registry).clone(),
            permission: services.permission.clone(),
            clock: clock.clone(),
            instance: instance.clone(),
        }));
    let summary = Arc::new(SessionSummary::new(SummaryDeps {
        sessions: services.sessions.clone(),
        snapshot: snapshot.clone(),
        events: services.events.clone(),
        config: input.config.clone(),
    }));
    let revert = Arc::new(SessionRevert::new(RevertDeps {
        sessions: services.sessions.clone(),
        events: services.events.clone(),
        snapshot: snapshot.clone(),
        summary: summary.clone(),
        state: services.run_state.clone(),
        data_dir: input.paths.data.clone(),
        protected: services.agents.protected(),
        worktree: input.worktree.clone(),
    }));
    let memory_flush: Option<Arc<dyn alforria_core::memory::flush::BeforeCompaction>> =
        (memory.enabled() && memory.settings().flush_before_compaction).then(|| {
            Arc::new(alforria_core::memory::flush::MemoryFlush {
                memory: memory.clone(),
                llm: llm.clone(),
                sessions: services.sessions.clone(),
                agents: services.agents.clone(),
                client: client_env(),
            }) as Arc<dyn alforria_core::memory::flush::BeforeCompaction>
        });
    let compaction: Arc<dyn alforria_core::session::r#loop::Compaction> = Arc::new(
        SessionCompaction::new(CompactionDeps {
            sessions: services.sessions.clone(),
            messages: services.messages.clone(),
            events: services.events.clone(),
            status: services.status.clone(),
            agents: services.agents.clone(),
            snapshot: snapshot.clone(),
            llm: llm.clone(),
            permission: services.permission.clone(),
            images: Arc::new(alforria_core::session::image::ImageResizer::from_config(
                &input.config,
            )),
            summary: summary.clone(),
            models: models.clone(),
            config: input.config.clone(),
            clock: clock.clone(),
            instance: instance.clone(),
            output_token_max: crate::provider_runtime::output_token_max(),
            project_id: None,
            client: client_env(),
        })
        .with_before(memory_flush),
    );

    let instruction = Arc::new(Instruction::new(
        InstructionFlags {
            disable_claude_code_prompt: bool_env("OPENCODE_DISABLE_CLAUDE_CODE")
                || bool_env("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT"),
            disable_project_config: bool_env("OPENCODE_DISABLE_PROJECT_CONFIG"),
        },
        InstructionPaths {
            config: input.paths.config.clone(),
            home: input.paths.home.clone(),
            directory: input.directory.clone(),
            worktree: input.worktree.clone(),
        },
        input.config.instructions.clone().unwrap_or_default(),
        Arc::new(HttpRemoteInstructions),
    ));

    let prompt = alforria_core::session::prompt::SessionPrompt::new(SessionPromptDeps {
        services: (**services).clone(),
        models: models.clone(),
        input_models,
        llm: llm.clone(),
        snapshot,
        compaction,
        subtasks,
        summary: summary.clone(),
        instruction,
        systems: Arc::new(EngineSystemPrompts {
            sessions: services.sessions.clone(),
            agents: services.agents.clone(),
            skills: skill_service.clone(),
            mcp: mcp_service.clone(),
            directory: input.directory.clone(),
            worktree: input.worktree.clone(),
            memory: memory.clone(),
            options: prompt_options(&input.config),
        }),
        registry: (*registry).clone(),
        revert: revert.clone(),
        prompt_ops: ops.clone(),
        config: input.config.clone(),
        clock,
        instance,
        mcp: Arc::new(EngineMcp(mcp_service.clone())),
        mcp_tools: Some(Arc::new(EngineMcp(mcp_service.clone()))),
        truncate,
        lsp: lsp.clone(),
        images: Arc::new(alforria_core::session::image::ImageResizer::from_config(
            &input.config,
        )),
        data_dir: input.paths.data.clone(),
        project_id: None,
        client: client_env(),
        experimental_plan_mode: false,
        vcs: false,
    });

    ops.bind(prompt.clone());
    services.run_state.on_cancel({
        // Weak: the ops hold the prompt, which holds the run state.
        let ops = Arc::downgrade(&ops);
        move |session_id| {
            if let Some(ops) = ops.upgrade() {
                ops.hush_shells(session_id);
            }
        }
    });
    workflow_ops.bind(prompt.clone());
    trigger_ops.bind(prompt.clone());
    if input.runtime.schedule {
        triggers.start();
    }
    // Index past sessions in the background, wherever a server lives on.
    if input.runtime.schedule {
        memory.start_indexer();
    }

    // M7.5: the share network service (share-next.ts) behind its HTTP +
    // account seams, wrapped in the SessionShare gate/auto-share service
    // (share/session.ts). The account seam defaults to no active account;
    // the model seam is the provider runtime (M7.7).
    let share_next = alforria_core::share::ShareNext::new(alforria_core::share::ShareInput {
        storage: services.storage.clone(),
        sessions: services.sessions.clone(),
        events: services.events.clone(),
        base_url: input
            .config
            .enterprise
            .as_ref()
            .and_then(|enterprise| enterprise.url.clone())
            .unwrap_or_else(|| alforria_core::share::DEFAULT_BASE_URL.to_string()),
        disabled: alforria_core::share::share_disabled(),
        directory: input.directory.to_string_lossy().into_owned(),
        http: input
            .seams
            .share_http
            .clone()
            .unwrap_or_else(|| Arc::new(alforria_core::share::HttpShareClient)),
        account: Arc::new(alforria_core::share::NoAccount),
        models: Arc::new(runtime_models.clone()),
        flush_delay: alforria_core::share::FLUSH_DELAY,
    });
    share_next.init();
    let share = Arc::new(alforria_core::share::SessionShare::new(
        share_next,
        services.sessions.clone(),
        input.config.share,
        bool_env("OPENCODE_AUTO_SHARE"),
    ));

    Ok(Arc::new(ProductionEngine {
        task_ops: ops.clone(),
        prompt: prompt.clone(),
        revert: revert.clone(),
        summary: summary.clone(),
        registry: registry.clone(),
        background: input.background.clone(),
        share,
        mcp: mcp_service,
        lsp,
        models,
        defaults: Arc::new(runtime_models),
        llm,
        workflows,
        triggers,
        memory,
        project_id,
    }))
}

// ---------------------------------------------------------------------------
// Store + seams
// ---------------------------------------------------------------------------

/// Per-instance engines keyed by the `Arc<SessionServices>` a
/// [`LocationContext`] carries. Entries hold only a weak services
/// reference: once the instance's services `Arc` dies the entry lapses
/// and is evicted on the next lookup, so dead instances don't leak
/// engines (TS gets the same lifetime from per-instance Effect
/// scopes).
#[derive(Default)]
pub struct EngineStore {
    entries: Mutex<HashMap<usize, EngineEntry>>,
}

struct EngineEntry {
    /// Lapses when the instance's services `Arc` dies. A live upgrade
    /// also proves the address key still belongs to this instance —
    /// lookup must never match a newer `Arc` allocated at a reused
    /// address.
    services: Weak<SessionServices>,
    engine: Arc<ProductionEngine>,
}

impl EngineStore {
    fn engine(&self, services: &Arc<SessionServices>) -> Option<Arc<ProductionEngine>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = Arc::as_ptr(services) as usize;
        match entries.get(&key) {
            Some(entry) => match entry.services.upgrade() {
                Some(_guard) => Some(entry.engine.clone()),
                // Lapsed instance: evict so a newer `Arc` reusing the
                // address can boot cleanly.
                None => {
                    entries.remove(&key);
                    None
                }
            },
            None => None,
        }
    }

    fn insert(
        &self,
        services: Arc<SessionServices>,
        engine: Arc<ProductionEngine>,
    ) -> Result<(), ServerError> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                Arc::as_ptr(&services) as usize,
                EngineEntry {
                    services: Arc::downgrade(&services),
                    engine,
                },
            );
        Ok(())
    }

    /// Stop what the engines run on their own (a server shutting down):
    /// every trigger scheduler, so nothing fires any more, and every
    /// transcript indexer. Turns already running are settled by the
    /// shutdown itself.
    pub fn stop_background(&self) {
        let engines: Vec<Arc<ProductionEngine>> = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(|entry| entry.engine.clone())
            .collect();
        for engine in engines {
            engine.triggers.stop();
            engine.memory.stop_indexer();
        }
    }

    /// How many trigger runs are past their shutdown check with their turn
    /// not yet ended (`TriggerService::in_flight`). After
    /// [`Self::stop_background`] it only goes down.
    pub fn triggers_in_flight(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(|entry| entry.engine.triggers.in_flight())
            .sum()
    }

    /// The `EngineFactory` seam — resolves the engine for a request's
    /// instance, or a defect-500 when the instance has no engine (the
    /// engine build failed at boot).
    pub fn factory(self: &Arc<Self>) -> EngineFactory {
        Arc::new({
            let store = Arc::clone(self);
            move |location: &LocationContext| {
                store
                    .engine(&location.services)
                    .map(|engine| engine as Arc<dyn SessionEngine>)
                    .ok_or_else(|| engine_missing(&location.directory))
            }
        })
    }

    /// The `ToolRegistrySource` seam — `/experimental/tool` resolves the
    /// instance's registry (fixes the M6 defect-500).
    pub fn tools(self: &Arc<Self>) -> Arc<dyn ToolRegistrySource> {
        Arc::new(StoreTools(Arc::clone(self)))
    }

    /// The `McpSource` seam — the `/mcp` route family and
    /// `GET /experimental/resource` resolve the instance's MCP service
    /// (M7.6).
    pub fn mcp_source(self: &Arc<Self>) -> Arc<dyn crate::state::McpSource> {
        Arc::new(StoreMcp(Arc::clone(self)))
    }

    /// The `LspSource` seam — `GET /lsp` resolves the instance's LSP
    /// service (M7.9).
    pub fn lsp_source(self: &Arc<Self>) -> Arc<dyn crate::state::LspSource> {
        Arc::new(StoreLsp(Arc::clone(self)))
    }

    /// Build the engine for a booted instance and register it.
    pub fn boot(self: &Arc<Self>, input: &EngineInput) -> Result<(), ServerError> {
        let engine = build_engine(input)?;
        self.insert(input.services.clone(), engine)
    }
}

fn engine_missing(directory: &std::path::Path) -> ServerError {
    ServerError::Core(CoreError::Storage(format!(
        "session engine not booted for directory {} (M7.2)",
        directory.display()
    )))
}

struct StoreTools(Arc<EngineStore>);

impl ToolRegistrySource for StoreTools {
    fn registry(&self, location: &LocationContext) -> Result<Arc<ToolRegistry>, ServerError> {
        self.0
            .engine(&location.services)
            .map(|engine| engine.registry.clone())
            .ok_or_else(|| engine_missing(&location.directory))
    }
}

struct StoreLsp(Arc<EngineStore>);

impl crate::state::LspSource for StoreLsp {
    fn status(&self, location: &LocationContext) -> Result<Vec<serde_json::Value>, ServerError> {
        self.0
            .engine(&location.services)
            .map(|engine| engine.lsp.status())
            .ok_or_else(|| engine_missing(&location.directory))
    }
}

struct StoreMcp(Arc<EngineStore>);

impl crate::state::McpSource for StoreMcp {
    fn service(
        &self,
        location: &LocationContext,
    ) -> Result<Arc<alforria_core::mcp::McpService>, ServerError> {
        self.0
            .engine(&location.services)
            .map(|engine| engine.mcp.clone())
            .ok_or_else(|| engine_missing(&location.directory))
    }
}

/// Production MCP HTTP client for the websearch tool (M7.6) — a plain
/// reqwest POST, mirroring TS's Effect `HttpClient`.
struct ReqwestMcpHttpClient;

impl alforria_core::tool::mcp_websearch::McpHttpClient for ReqwestMcpHttpClient {
    fn post<'a>(
        &'a self,
        url: &'a str,
        headers: Vec<(String, String)>,
        body: &'a str,
    ) -> alforria_core::tool::def::BoxFuture<
        'a,
        Result<
            alforria_core::tool::mcp_websearch::McpHttpResponse,
            alforria_core::tool::error::ToolError,
        >,
    > {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let mut request = client.post(url).body(body.to_string());
            for (key, value) in headers {
                request = request.header(&key, value);
            }
            let response = request
                .send()
                .await
                .map_err(|err| alforria_core::tool::error::ToolError::Failed(err.to_string()))?;
            let status = response.status().as_u16();
            let text = response
                .text()
                .await
                .map_err(|err| alforria_core::tool::error::ToolError::Failed(err.to_string()))?;
            if !(200..300).contains(&status) {
                return Err(alforria_core::tool::error::ToolError::Failed(format!(
                    "MCP request failed with status {status}"
                )));
            }
            Ok(alforria_core::tool::mcp_websearch::McpHttpResponse { body: text })
        })
    }
}

#[cfg(test)]
mod generate_name_tests {
    /// P5.2. LibertAI search answers `websearch` only when the config names
    /// it. A LibertAI key by itself — in the environment or stored by a
    /// sign-in — leaves the tool as upstream has it.
    #[test]
    fn libertai_search_is_a_backend_only_when_the_config_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = |value: serde_json::Value| {
            serde_json::from_value::<alforria_core::config::schema::Config>(value).unwrap()
        };
        let empty = crate::state::FileAuthStore::new(dir.path().join("none.json"));
        let signed_in = crate::state::FileAuthStore::new(dir.path().join("auth.json"));
        crate::state::AuthStore::set(
            &signed_in,
            alforria_core::libertai::LIBERTAI_PROVIDER_ID,
            serde_json::json!({ "type": "api", "key": "ltai-stored" }),
        )
        .unwrap();
        let with_env = EngineSeams {
            env: Some(Arc::new(|name: &str| {
                (name == "LIBERTAI_API_KEY").then(|| "ltai-env".to_string())
            })),
            ..EngineSeams::default()
        };
        let no_env = EngineSeams {
            env: no_ambient_env(),
            ..EngineSeams::default()
        };

        // A key and no `websearch.provider`: no backend of ours.
        for value in [
            serde_json::json!({}),
            serde_json::json!({ "websearch": {} }),
            serde_json::json!({ "websearch": { "provider": "exa" } }),
        ] {
            assert_eq!(
                search_backend(&config(value.clone()), &empty, &with_env),
                None,
                "{value}"
            );
            assert_eq!(
                search_backend(&config(value.clone()), &signed_in, &no_env),
                None,
                "{value}"
            );
        }
        // Named: LibertAI search, with whichever key there is.
        let named = config(serde_json::json!({ "websearch": { "provider": "libertai" } }));
        let backend = search_backend(&named, &empty, &with_env).unwrap();
        assert_eq!(backend.id, "libertai");
        assert!(backend
            .headers
            .contains(&("authorization".to_string(), "Bearer ltai-env".to_string())));
        let backend = search_backend(&named, &signed_in, &no_env).unwrap();
        assert!(backend.headers.contains(&(
            "authorization".to_string(),
            "Bearer ltai-stored".to_string()
        )));
        // Named without a key: nothing to search with.
        assert_eq!(search_backend(&named, &empty, &no_env), None);
    }

    use super::*;
    use alforria_core::session::llm::{LlmEventStream, LlmModel, StreamInput};
    use alforria_core::session::prompt_input::Models;
    use alforria_core::session::r#loop::{ModelSource, ResolvedModel};
    use alforria_schema::model::ModelInfo;

    struct FixedModels;

    impl Models for FixedModels {
        fn get_model<'a>(
            &'a self,
            _provider_id: &'a str,
            _model_id: &'a str,
        ) -> alforria_core::tool::def::BoxFuture<'a, Result<ModelInfo, CoreError>> {
            unreachable!("default_model drives resolution")
        }

        fn default_model(
            &self,
        ) -> alforria_core::tool::def::BoxFuture<'static, Result<ModelInfo, CoreError>> {
            Box::pin(async {
                Ok(serde_json::from_value(serde_json::json!({
                    "id": "model",
                    "providerID": "prov",
                    "name": "model",
                    "api": { "id": "", "type": "native", "settings": {} },
                    "capabilities": { "tools": false, "input": [], "output": [] },
                    "request": { "headers": {}, "body": {} },
                    "variants": [],
                    "time": { "released": 0 },
                    "cost": [],
                    "status": "active",
                    "enabled": true,
                    "limit": { "context": 1000, "output": 1000 },
                }))
                .expect("ModelInfo"))
            })
        }
    }

    struct FixedSource;

    impl ModelSource for FixedSource {
        fn get_model<'a>(
            &'a self,
            _provider_id: &'a str,
            _model_id: &'a str,
            _session_id: &'a str,
        ) -> futures::future::BoxFuture<
            'a,
            Result<ResolvedModel, alforria_core::session::r#loop::LoopError>,
        > {
            unreachable!("small model drives resolution")
        }

        fn get_small_model<'a>(
            &'a self,
            _provider_id: &'a str,
        ) -> futures::future::BoxFuture<'a, Option<ResolvedModel>> {
            Box::pin(async { Some(resolved()) })
        }
    }

    fn resolved() -> ResolvedModel {
        ResolvedModel {
            llm: LlmModel {
                id: "model".to_string(),
                provider_id: "prov".to_string(),
                api_id: String::new(),
                api_npm: String::new(),
                temperature_capable: false,
                headers: Default::default(),
                options: Default::default(),
                context_limit: 1000.0,
                output_limit: 1000.0,
                output_token_max: None,
                family: None,
            },
            cost: alforria_core::session::usage::ModelCost::free(),
            limits: alforria_core::session::overflow::ModelLimits {
                context: 1000.0,
                input: None,
                output: 1000.0,
            },
            output_token_max: None,
            media: Default::default(),
        }
    }

    struct TextLlm;

    impl LlmStream for TextLlm {
        fn stream(&self, input: StreamInput) -> LlmEventStream {
            let prompt = input
                .messages
                .first()
                .and_then(|message| {
                    message.content.first().and_then(|part| match part {
                        alforria_llm::schema::messages::ContentPart::Text { text, .. } => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                })
                .unwrap_or_default();
            Box::pin(futures::stream::iter(vec![
                Ok(alforria_llm::schema::events::LlmEvent::TextStart {
                    id: "c1".to_string(),
                    provider_metadata: None,
                }),
                Ok(alforria_llm::schema::events::LlmEvent::TextDelta {
                    id: "c1".to_string(),
                    text: format!(" {prompt}"),
                    provider_metadata: None,
                }),
                Ok(alforria_llm::schema::events::LlmEvent::TextEnd {
                    id: "c1".to_string(),
                    provider_metadata: None,
                }),
            ]))
        }
    }

    #[tokio::test]
    async fn empty_context_falls_back_to_slug() {
        let name = generate_copy_name(
            Arc::new(FixedSource),
            Arc::new(FixedModels),
            Arc::new(TextLlm),
            "   ",
        )
        .await;
        assert!(!name.is_empty());
    }

    #[tokio::test]
    async fn three_words_slugified() {
        let name = generate_copy_name(
            Arc::new(FixedSource),
            Arc::new(FixedModels),
            Arc::new(TextLlm),
            "do the thing now",
        )
        .await;
        // The mock echoes the prompt as the stream text: "Generate a short
        // 2-3 word name that describes this task:\n do the thing now" —
        // the first 3 whitespace words after the trim, slugified.
        assert_eq!(name, "generate-a-short");
    }
}
