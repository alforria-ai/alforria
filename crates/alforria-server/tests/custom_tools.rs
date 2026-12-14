//! Tools an embedder hands the engine (`EngineSeams::custom_tools`),
//! through the real engine over a scripted model.

mod support;

use std::sync::Arc;

use alforria_core::tool::def::{AskRequest, ExecuteResult, ToolDef};
use axum::http::StatusCode;
use serde_json::{json, Value};

use support::{body_json, call, fixture_with_tools, tool_turn, urlencode, Dirs, Fixture};

/// A tool that asks for its own permission, then answers `echoed`.
fn host_echo(trusted: bool) -> ToolDef {
    ToolDef {
        id: "host_echo",
        description: "Echo, from the embedder.".into(),
        parameters: json!({ "type": "object", "properties": {} }),
        format_validation_error: None,
        execute: Arc::new(|_args, ctx| {
            Box::pin(async move {
                ctx.ask
                    .ask(AskRequest {
                        permission: "host_echo".to_string(),
                        patterns: vec!["*".to_string()],
                        always: vec!["*".to_string()],
                        metadata: json!({}),
                    })
                    .await?;
                Ok(ExecuteResult {
                    title: "echo".to_string(),
                    metadata: json!({}),
                    output: "echoed".to_string(),
                    attachments: None,
                })
            })
        }),
        external: false,
        trusted,
    }
}

fn config(permission: Value) -> impl FnOnce(&Dirs) -> Value {
    move |dirs| {
        json!({
            "server": { "directories": [dirs.repo.display().to_string()] },
            "permission": permission,
        })
    }
}

fn fixture(permission: Value) -> Fixture {
    fixture_trusting(permission, false)
}

fn fixture_trusting(permission: Value, trusted: bool) -> Fixture {
    fixture_with_tools(
        config(permission),
        None,
        vec![tool_turn("call_1", "host_echo", json!({}))],
        vec![host_echo(trusted)],
    )
}

/// Runs one prompt in a new session and returns its first tool part.
async fn run(f: &Fixture) -> Value {
    run_session(f).await.1
}

/// Runs one prompt in a new session: the session id and its first tool
/// part.
async fn run_session(f: &Fixture) -> (String, Value) {
    let directory = format!(
        "directory={}",
        urlencode(&f.dirs.repo.display().to_string())
    );
    let response = call(
        &f.router,
        "POST",
        &format!("/session?{directory}"),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let session = body_json(response).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let response = call(
        &f.router,
        "POST",
        &format!("/session/{session}/message"),
        None,
        Some(json!({ "parts": [{ "type": "text", "text": "go" }] })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let messages = body_json(
        call(
            &f.router,
            "GET",
            &format!("/session/{session}/message"),
            None,
            None,
        )
        .await,
    )
    .await;
    let part = messages
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap().clone())
        .find(|part| part["type"] == "tool")
        .unwrap_or(Value::Null);
    (session, part)
}

/// The tools the model is offered on the first request, after the
/// permission rules (`resolve_tools`, as the real stream applies them).
fn offered(f: &Fixture) -> Vec<String> {
    let requests = f.llm.requests.lock().unwrap();
    let input = &requests[0];
    alforria_core::session::llm::resolve_tools(&alforria_core::session::llm::PrepareInput {
        user: &input.user,
        session_id: &input.session_id,
        parent_session_id: input.parent_session_id.as_deref(),
        project_id: input.project_id.as_deref(),
        client: &input.client,
        model: &input.model,
        agent: &input.agent,
        permission: input.permission.as_ref(),
        system: &input.system,
        messages: &input.messages,
        small: input.small,
        tools: &input.tools,
    })
    .into_iter()
    .map(|tool| tool.name)
    .collect()
}

#[tokio::test]
async fn an_embedder_tool_is_offered_and_runs() {
    let f = fixture(json!({}));
    let part = run(&f).await;
    let offered = offered(&f);
    assert!(offered.contains(&"host_echo".to_string()), "{offered:?}");
    assert_eq!(
        offered.last().map(String::as_str),
        Some("host_echo"),
        "custom tools come after the built-ins"
    );
    assert_eq!(part["tool"], "host_echo");
    assert_eq!(part["state"]["status"], "completed", "{part}");
    assert_eq!(part["state"]["output"], "echoed");
}

#[tokio::test]
async fn a_denied_embedder_tool_is_not_offered() {
    let f = fixture(json!({ "host_echo": "deny" }));
    run(&f).await;
    let offered = offered(&f);
    assert!(!offered.contains(&"host_echo".to_string()), "{offered:?}");
}

#[tokio::test]
async fn an_embedder_tool_asks_under_the_permission_rules() {
    let f = fixture(json!({
        "host_echo": "ask",
        "unattended": { "timeout": "200ms", "on_timeout": "deny" },
    }));
    let part = run(&f).await;
    assert_eq!(part["tool"], "host_echo");
    assert_eq!(part["state"]["status"], "error", "{part}");
    let error = part["state"]["error"].as_str().unwrap();
    assert!(error.contains("denied automatically"), "{error}");
}

/// An embedder's tool answers with outside content unless the embedder
/// vouches for it (`ToolDef::trusted`).
#[tokio::test]
async fn only_a_trusted_embedder_tool_leaves_the_session_unmarked() {
    for trusted in [false, true] {
        let f = fixture_trusting(json!({}), trusted);
        let (session, part) = run_session(&f).await;
        assert_eq!(part["state"]["status"], "completed", "{part}");
        let marks = f.ctx.sessions.marks(&session).unwrap();
        assert_eq!(marks.outside_content, !trusted, "trusted: {trusted}");
    }
}
