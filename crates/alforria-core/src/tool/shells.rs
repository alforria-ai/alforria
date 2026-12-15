//! `shells` tool — an alforria extension (no TS reference).
//!
//! Manages what bash calls with `background: true` left running
//! ([`crate::tool::shell::jobs`]): dev servers, watchers, long builds. It is
//! offered wherever `bash` is (`tool::permission::disabled`) and asks for
//! nothing itself: the command was asked about when it was started.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::tool::def::{define, Agents, BoxFuture, ExecuteResult, ToolCtxRef, ToolDef};
use crate::tool::error::ToolError;
use crate::tool::shell::jobs::{self, Job};
use crate::tool::task::TaskOps;
use crate::tool::truncate::Truncate;

pub const TOOL_ID: &str = "shells";

const DEFAULT_WAIT: Duration = Duration::from_secs(300);
const MAX_WAIT: Duration = Duration::from_secs(3600);

const DESCRIPTION: &str = r#"Manage the background shells started with the bash tool's `background` option, in this session or by its subagents.

Actions:
- `list`: every background shell, with its state and command.
- `output`: what a shell printed since you last read it, and its state. Needs `shell_id`.
- `wait`: block until a shell ends, then return the same as `output`. Needs `shell_id`. `timeout_seconds` defaults to 300. For commands that end by themselves, such as a build; a server never does.
- `kill`: stop a shell and every process it started. Needs `shell_id`.

Kill the shells you no longer need. To restart a server, kill its shell and start it again with bash."#;

#[derive(Debug, Deserialize)]
pub struct ShellsParameters {
    action: String,
    #[serde(default)]
    shell_id: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "output", "wait", "kill"],
                "description": "The action to perform"
            },
            "shell_id": {
                "type": "string",
                "description": "The background shell's id (for output, wait and kill)"
            },
            "timeout_seconds": {
                "type": "integer",
                "description": "How long to wait before returning anyway (for wait, default 300)"
            }
        },
        "required": ["action"]
    })
}

pub fn shells_tool(
    truncate: Arc<dyn Truncate>,
    agents: Arc<dyn Agents>,
    ops: Arc<dyn TaskOps>,
) -> ToolDef {
    define(
        TOOL_ID,
        DESCRIPTION,
        parameters(),
        None,
        truncate,
        agents,
        move |params: ShellsParameters, ctx: ToolCtxRef<'_>| run(params, ctx, Arc::clone(&ops)),
    )
}

/// A shell of this session or of one of its subagents, by id.
async fn own_shell(
    ops: &Arc<dyn TaskOps>,
    session_id: &str,
    params: &ShellsParameters,
) -> Result<Arc<Job>, ToolError> {
    let Some(id) = params.shell_id.as_deref() else {
        return Err(ToolError::InvalidArguments {
            tool: TOOL_ID.to_string(),
            detail: format!("{} needs a shell_id", params.action),
        });
    };
    if let Some(job) = jobs::get(id) {
        if job.session_id == session_id
            || ops
                .inspect(&job.session_id)
                .await
                .is_some_and(|owner| owner.parent_id.as_deref() == Some(session_id))
        {
            return Ok(job);
        }
    }
    Err(ToolError::Failed(format!(
        "{id} is not a background shell of this session. Background shells do not survive a restart of alforria."
    )))
}

fn run(
    params: ShellsParameters,
    ctx: ToolCtxRef<'_>,
    ops: Arc<dyn TaskOps>,
) -> BoxFuture<'_, Result<ExecuteResult, ToolError>> {
    Box::pin(async move {
        match params.action.as_str() {
            "list" => {
                let mut shells = jobs::of_session(ctx.session_id);
                for child in ops.children(ctx.session_id).await {
                    shells.extend(jobs::of_session(&child.session_id));
                }
                Ok(ExecuteResult {
                    title: "Background shells".to_string(),
                    metadata: json!({ "count": shells.len() }),
                    output: render_list(&shells),
                    attachments: None,
                })
            }
            "output" => {
                let job = own_shell(&ops, ctx.session_id, &params).await?;
                Ok(result(&job, None))
            }
            "wait" => {
                let job = own_shell(&ops, ctx.session_id, &params).await?;
                let timeout = params
                    .timeout_seconds
                    .map_or(DEFAULT_WAIT, Duration::from_secs)
                    .min(MAX_WAIT);
                let note = tokio::select! {
                    _ = job.done() => None,
                    _ = tokio::time::sleep(timeout) => {
                        Some("Still running after the wait timed out.")
                    }
                    _ = ctx.abort.cancelled() => return Err(ToolError::Aborted),
                };
                Ok(result(&job, note))
            }
            "kill" => {
                let job = own_shell(&ops, ctx.session_id, &params).await?;
                if !job.status().is_running() {
                    return Ok(result(&job, Some("It was not running.")));
                }
                job.kill(false).await;
                Ok(result(&job, None))
            }
            other => Err(ToolError::InvalidArguments {
                tool: TOOL_ID.to_string(),
                detail: format!("unknown action: {other}"),
            }),
        }
    })
}

/// The shell's state, then what it printed since the last read.
fn result(job: &Job, note: Option<&str>) -> ExecuteResult {
    // Before the output: what a shell prints as it ends is then never
    // reported under a state that says it ended already without it.
    let status = job.report();
    let unread = job.read();
    let mut output = format!("{} [{}] {}\n", job.id, status.label(), job.command);
    if let Some(note) = note {
        output.push_str(&format!("{note}\n"));
    }
    output.push('\n');
    if unread.dropped {
        output.push_str("...older output dropped...\n");
    }
    output.push_str(if unread.text.is_empty() {
        "(no new output)"
    } else {
        &unread.text
    });
    ExecuteResult {
        title: job.command.clone(),
        metadata: json!({ "shellId": job.id, "status": status.label() }),
        output,
        attachments: None,
    }
}

fn render_list(shells: &[Arc<Job>]) -> String {
    if shells.is_empty() {
        return "No background shells.".to_string();
    }
    shells
        .iter()
        .map(|job| {
            format!(
                "- {} [{}] {} (in {}, started {}s ago)",
                job.id,
                job.report().label(),
                job.command,
                job.cwd.display(),
                job.age().as_secs()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use super::*;
    use crate::tool::def::{Ask, AskRequest, Extra, InstanceContext, MetadataInput, MetadataSink};
    use crate::tool::ripgrep::test_support::fixed_agents;
    use crate::tool::shell::{ShellTool, TokioSpawner};
    use crate::tool::task::{
        ModelRef, ParentMessage, PromptOutcome, Rule, SubagentInfo, SubagentState, SubagentStatus,
    };
    use crate::tool::truncate::TruncateService;

    struct Quiet;

    impl Ask for Quiet {
        fn ask<'a>(&'a self, _request: AskRequest) -> BoxFuture<'a, Result<(), ToolError>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl MetadataSink for Quiet {
        fn metadata<'a>(&'a self, _input: MetadataInput) -> BoxFuture<'a, Result<(), ToolError>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Every session `<x>-child` is a subagent of `<x>`.
    struct Family;

    fn child(id: &str) -> Option<SubagentState> {
        Some(SubagentState {
            session_id: id.to_string(),
            parent_id: Some(id.strip_suffix("-child")?.to_string()),
            title: "child".to_string(),
            agent: None,
            status: SubagentStatus::Completed,
            error: None,
            last_text: None,
            tool_calls: 0,
        })
    }

    fn unused<T>() -> Result<T, ToolError> {
        Err(ToolError::Failed("unused".to_string()))
    }

    impl TaskOps for Family {
        fn depth<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<usize, ToolError>> {
            Box::pin(async { Ok(0) })
        }
        fn agent<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<SubagentInfo>, ToolError>> {
            Box::pin(async { Ok(None) })
        }
        fn session_exists<'a>(&'a self, _: &'a str) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn create_session<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: Vec<Rule>,
        ) -> BoxFuture<'a, Result<String, ToolError>> {
            Box::pin(async { unused() })
        }
        fn parent_message<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<ParentMessage, ToolError>> {
            Box::pin(async { unused() })
        }
        fn prompt<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a ModelRef,
            _: Option<&'a str>,
            _: &'a str,
        ) -> BoxFuture<'a, Result<PromptOutcome, ToolError>> {
            Box::pin(async { unused() })
        }
        fn cancel<'a>(&'a self, _: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn inspect<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<SubagentState>> {
            Box::pin(async move { child(id) })
        }
        fn children<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Vec<SubagentState>> {
            Box::pin(async move { child(&format!("{id}-child")).into_iter().collect() })
        }
        fn inject_background_result<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: Option<&'a str>,
            _: &'a str,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    struct Fixture {
        dir: crate::storage::test_support::TempDir,
        bash: ToolDef,
        shells: ToolDef,
    }

    async fn fixture(name: &str) -> Fixture {
        let dir = crate::storage::test_support::TempDir::new(name);
        let truncate: Arc<dyn Truncate> = Arc::new(TruncateService::default_limits(
            dir.path().join("tool-output"),
        ));
        let bash = ShellTool::new("sh", 120_000, truncate.clone(), Arc::new(TokioSpawner))
            .def(fixed_agents())
            .await;
        Fixture {
            bash,
            shells: shells_tool(truncate, fixed_agents(), Arc::new(Family)),
            dir,
        }
    }

    async fn call(
        tool: &ToolDef,
        dir: &Path,
        session: &str,
        args: Value,
    ) -> Result<ExecuteResult, ToolError> {
        let instance = InstanceContext {
            directory: dir.to_path_buf(),
            worktree: PathBuf::from("/"),
            write_guard: None,
        };
        let extra = Extra::default();
        let ctx = ToolCtxRef {
            session_id: session,
            message_id: "msg_1",
            agent: "build",
            call_id: None,
            abort: Default::default(),
            messages: &[],
            extra: &extra,
            instance: &instance,
            ask: &Quiet,
            metadata: &Quiet,
        };
        tokio::time::timeout(Duration::from_secs(30), (tool.execute)(args, ctx))
            .await
            .expect("the call returns")
    }

    impl Fixture {
        async fn start(&self, session: &str, command: &str) -> (String, ExecuteResult) {
            let result = call(
                &self.bash,
                self.dir.path(),
                session,
                json!({ "command": command, "background": true }),
            )
            .await
            .expect("starts");
            let id = result.metadata["shellId"].as_str().expect("id").to_string();
            (id, result)
        }

        async fn shells(&self, session: &str, args: Value) -> Result<ExecuteResult, ToolError> {
            call(&self.shells, self.dir.path(), session, args).await
        }

        fn pid(&self) -> libc::pid_t {
            std::fs::read_to_string(self.dir.path().join("pid"))
                .expect("pid file")
                .trim()
                .parse()
                .expect("pid")
        }
    }

    async fn gone(pid: libc::pid_t) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(8) {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
        false
    }

    #[tokio::test]
    async fn a_server_is_started_read_and_killed() {
        let f = fixture("shells-server").await;
        let session = "ses_shells_server";
        let (id, started) = f
            .start(
                session,
                "echo $$ > pid; echo ready; sleep 3; echo request; exec sleep 60",
            )
            .await;
        assert!(started.output.starts_with("ready\n"), "{}", started.output);
        assert!(started.output.contains(&id), "{}", started.output);
        let pid = f.pid();

        let listed = f
            .shells(session, json!({ "action": "list" }))
            .await
            .unwrap();
        assert!(
            listed.output.contains(&format!("- {id} [running]")),
            "{}",
            listed.output
        );

        // Only what is new since the last read.
        let waited = f
            .shells(
                session,
                json!({ "action": "wait", "shell_id": id, "timeout_seconds": 3 }),
            )
            .await
            .unwrap();
        assert!(waited.output.contains("Still running"), "{}", waited.output);
        assert!(waited.output.contains("request\n"), "{}", waited.output);
        assert!(!waited.output.contains("ready\n"), "{}", waited.output);
        let again = f
            .shells(session, json!({ "action": "output", "shell_id": id }))
            .await
            .unwrap();
        assert!(again.output.contains("(no new output)"), "{}", again.output);

        let killed = f
            .shells(session, json!({ "action": "kill", "shell_id": id }))
            .await
            .unwrap();
        assert!(killed.output.contains("[killed]"), "{}", killed.output);
        assert!(gone(pid).await);
        let twice = f
            .shells(session, json!({ "action": "kill", "shell_id": id }))
            .await
            .unwrap();
        assert!(twice.output.contains("It was not running."));
    }

    #[tokio::test]
    async fn a_command_that_fails_at_once_says_so() {
        let f = fixture("shells-fails").await;
        let started = Instant::now();
        let (_, result) = f
            .start("ses_shells_fails", "echo 'port in use' >&2; exit 3")
            .await;
        assert!(started.elapsed() < Duration::from_millis(1900));
        assert!(result.output.contains("port in use"), "{}", result.output);
        assert!(
            result.output.contains("already ended: exited with code 3"),
            "{}",
            result.output
        );
        assert_eq!(result.metadata["exit"], json!(3));
    }

    #[tokio::test]
    async fn wait_returns_when_the_command_ends() {
        let f = fixture("shells-wait").await;
        let session = "ses_shells_wait";
        let (id, _) = f.start(session, "sleep 3; echo built").await;
        let done = f
            .shells(session, json!({ "action": "wait", "shell_id": id }))
            .await
            .unwrap();
        assert!(
            done.output.contains("[exited with code 0]"),
            "{}",
            done.output
        );
        assert!(done.output.contains("built\n"), "{}", done.output);
    }

    /// `background: true` and a `&` on top: the shell exits at once, with
    /// the output redirected so not even the pipe shows the server.
    #[tokio::test]
    async fn a_process_the_command_put_in_the_background_is_still_managed() {
        let f = fixture("shells-ampersand").await;
        let session = "ses_shells_ampersand";
        let (id, result) = f
            .start(session, "sleep 60 > log 2>&1 & echo $! > pid")
            .await;
        assert!(
            result.output.contains("Running in the background"),
            "{}",
            result.output
        );
        let pid = f.pid();
        f.shells(session, json!({ "action": "kill", "shell_id": id }))
            .await
            .unwrap();
        assert!(gone(pid).await);
    }

    #[tokio::test]
    async fn a_process_that_ignores_the_polite_signal_is_killed_too() {
        let f = fixture("shells-stubborn").await;
        let session = "ses_shells_stubborn";
        let (id, _) = f
            .start(
                session,
                "sh -c 'trap \"\" TERM; echo $$ > pid; while :; do sleep 0.2; done' & wait",
            )
            .await;
        let pid = f.pid();
        let killed = f
            .shells(session, json!({ "action": "kill", "shell_id": id }))
            .await
            .unwrap();
        assert!(killed.output.contains("[killed]"), "{}", killed.output);
        assert!(gone(pid).await);
    }

    #[tokio::test]
    async fn shells_belong_to_their_session_and_its_parent() {
        let f = fixture("shells-owner").await;
        let (id, _) = f.start("ses_shells_owner-child", "exec sleep 60").await;
        let refused = f
            .shells(
                "ses_shells_stranger",
                json!({ "action": "kill", "shell_id": id }),
            )
            .await;
        assert!(refused.is_err());
        let parent = "ses_shells_owner";
        let listed = f.shells(parent, json!({ "action": "list" })).await.unwrap();
        assert!(listed.output.contains(&id), "{}", listed.output);
        let killed = f
            .shells(parent, json!({ "action": "kill", "shell_id": id }))
            .await
            .unwrap();
        assert!(killed.output.contains("[killed]"), "{}", killed.output);
    }

    #[tokio::test]
    async fn removing_the_session_stops_its_shells() {
        let f = fixture("shells-removed").await;
        let session = "ses_shells_removed";
        f.start(session, "echo $$ > pid; exec sleep 60").await;
        jobs::remove_session(session);
        assert!(jobs::of_session(session).is_empty());
        assert!(gone(f.pid()).await);
    }
}
