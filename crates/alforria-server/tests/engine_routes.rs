//! M7.2 acceptance: the production engine wiring — per-instance engine
//! boot through the production instance factory, a mock-LLM end-to-end
//! prompt through the HTTP surface (`POST /session/:id/message`), the
//! `/experimental/tool` registry listing and `sessionBackground`
//! promotion.

use std::sync::Arc;

use alforria_core::session::llm::{LlmEventStream, LlmStream, StreamInput};
use alforria_core::session::prompt_input::Models as InputModels;
use alforria_core::session::r#loop::{LoopError, ModelSource, ResolvedModel};
use alforria_llm::schema::events::LlmEvent;
use alforria_llm::schema::ids::FinishReason;
use alforria_llm::LlmError;
use alforria_server::engine::EngineSeams;
use alforria_server::{routes, ListenOptions};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::future::BoxFuture;
use tower::ServiceExt;

// -----------------------------------------------------------------------
// Mock provider runtime (M5.8 harness shape — fixed models + scripted LLM)
// -----------------------------------------------------------------------

fn test_model() -> ResolvedModel {
    use alforria_core::session::llm::LlmModel;
    use alforria_core::session::overflow::ModelLimits;
    use alforria_core::session::usage::{CacheCost, ModelCost};
    ResolvedModel {
        llm: LlmModel {
            id: "claude".to_string(),
            provider_id: "anthropic".to_string(),
            api_id: "claude".to_string(),
            api_npm: "@ai-sdk/anthropic".to_string(),
            temperature_capable: false,
            headers: Default::default(),
            options: Default::default(),
            context_limit: 200_000.0,
            output_limit: 100.0,
            output_token_max: None,
            family: None,
        },
        cost: ModelCost {
            input: 0.0,
            output: 0.0,
            cache: CacheCost {
                read: 0.0,
                write: 0.0,
            },
            tiers: Vec::new(),
            experimental_over_200k: None,
        },
        limits: ModelLimits {
            context: 200_000.0,
            input: None,
            output: 100.0,
        },
        output_token_max: None,
        media: Default::default(),
    }
}

struct FixedModels;

impl ModelSource for FixedModels {
    fn get_model<'a>(
        &'a self,
        _provider_id: &'a str,
        _model_id: &'a str,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<ResolvedModel, LoopError>> {
        Box::pin(async { Ok(test_model()) })
    }

    fn get_small_model<'a>(
        &'a self,
        _provider_id: &'a str,
    ) -> BoxFuture<'a, Option<ResolvedModel>> {
        Box::pin(async { None })
    }
}

fn input_model_info(provider_id: &str, model_id: &str) -> alforria_schema::model::ModelInfo {
    use alforria_schema::model::{
        ModelApi, ModelCapabilities, ModelLimit, ModelRequest, ModelStatus, ModelTime,
    };
    alforria_schema::model::ModelInfo {
        id: model_id.to_string(),
        provider_id: provider_id.to_string(),
        family: None,
        name: model_id.to_string(),
        api: ModelApi::Aisdk {
            id: model_id.to_string(),
            package: "@ai-sdk/anthropic".to_string(),
            url: None,
            settings: None,
        },
        capabilities: ModelCapabilities {
            tools: true,
            input: Vec::new(),
            output: Vec::new(),
        },
        request: ModelRequest {
            headers: std::collections::BTreeMap::new(),
            body: serde_json::Map::new(),
            variant: None,
        },
        variants: Vec::new(),
        time: ModelTime { released: 0.0 },
        cost: Vec::new(),
        status: ModelStatus::Active,
        enabled: true,
        limit: ModelLimit {
            context: 1000,
            input: None,
            output: 100,
        },
    }
}

struct FixedInputModels;

impl InputModels for FixedInputModels {
    fn get_model<'a>(
        &'a self,
        provider_id: &'a str,
        model_id: &'a str,
    ) -> alforria_core::tool::def::BoxFuture<
        'a,
        Result<alforria_schema::model::ModelInfo, alforria_core::CoreError>,
    > {
        Box::pin(async move { Ok(input_model_info(provider_id, model_id)) })
    }

    fn default_model(
        &self,
    ) -> alforria_core::tool::def::BoxFuture<
        'static,
        Result<alforria_schema::model::ModelInfo, alforria_core::CoreError>,
    > {
        Box::pin(async { Ok(input_model_info("anthropic", "claude")) })
    }
}

/// A scripted text-only turn (`text_stream`, M5.8 harness).
fn text_stream(text: &str) -> Vec<Result<LlmEvent, LlmError>> {
    vec![
        Ok(LlmEvent::TextStart {
            id: "t1".to_string(),
            provider_metadata: None,
        }),
        Ok(LlmEvent::TextDelta {
            id: "t1".to_string(),
            text: text.to_string(),
            provider_metadata: None,
        }),
        Ok(LlmEvent::TextEnd {
            id: "t1".to_string(),
            provider_metadata: None,
        }),
        Ok(LlmEvent::StepFinish {
            index: 0.0,
            reason: FinishReason::Stop,
            usage: None,
            provider_metadata: None,
        }),
        Ok(LlmEvent::Finish {
            reason: FinishReason::Stop,
            usage: None,
            provider_metadata: None,
        }),
    ]
}

struct ScriptLlm {
    script: Vec<Result<LlmEvent, LlmError>>,
}

impl LlmStream for ScriptLlm {
    fn stream(&self, _input: StreamInput) -> LlmEventStream {
        Box::pin(futures::stream::iter(self.script.clone()))
    }
}

// -----------------------------------------------------------------------
// Fixture
// -----------------------------------------------------------------------

struct Fixture {
    _dir: tempfile::TempDir,
    directory: std::path::PathBuf,
    router: axum::Router,
}

fn fixture(llm_text: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("repo")).unwrap();
    let paths = alforria_core::GlobalPaths::resolve_with(dir.path().to_path_buf(), |_| None);
    let seams = EngineSeams {
        llm: Some(Arc::new(ScriptLlm {
            script: text_stream(llm_text),
        })),
        models: Some(Arc::new(FixedModels)),
        input_models: Some(Arc::new(FixedInputModels)),
        share_http: None,
        env: alforria_server::engine::no_ambient_env(),
        ..EngineSeams::default()
    };
    let mut ctx =
        alforria_server::production_context(&ListenOptions::default(), paths, seams).unwrap();
    // Ambient auth env (a shell exporting OPENCODE_SERVER_PASSWORD) must not
    // leak into the fixture — these tests exercise unauthenticated routes.
    Arc::get_mut(&mut ctx).expect("sole owner").auth =
        alforria_server::state::AuthConfig::new("alforria", None);
    Fixture {
        directory: dir.path().join("repo"),
        _dir: dir,
        router: routes::build_router(ctx),
    }
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: &str,
) -> axum::http::Response<Body> {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body_string(response: axum::http::Response<Body>) -> String {
    String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

fn urlencode(value: &str) -> String {
    value.replace('/', "%2F")
}

/// Create a session through the real HTTP surface (`?directory=` boots the
/// instance — and with it the production engine).
async fn create_session(f: &Fixture) -> serde_json::Value {
    let response = send(
        &f.router,
        "POST",
        &format!(
            "/session?directory={}",
            urlencode(&f.directory.display().to_string())
        ),
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str(&body_string(response).await).unwrap()
}

// -----------------------------------------------------------------------
// Acceptance
// -----------------------------------------------------------------------

/// Mock-LLM end-to-end prompt through the HTTP surface
/// (`POST /session/:id/message`, M7.2 acceptance check 1).
#[tokio::test]
async fn production_prompt_e2e() {
    let f = fixture("Hello from the mock");
    let session = create_session(&f).await;
    let session_id = session["id"].as_str().unwrap().to_string();

    let response = send(
        &f.router,
        "POST",
        &format!(
            "/session/{}/message?directory={}",
            session_id,
            urlencode(&f.directory.display().to_string())
        ),
        r#"{"parts": [{"type": "text", "text": "hi"}]}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["info"]["role"], "assistant");
    let text = serde_json::to_string(&body["parts"]).unwrap();
    assert!(
        text.contains("Hello from the mock"),
        "assistant parts carry the mock text: {text}"
    );
}

/// A direct prompt to a child session reaches its parent, which starts a turn
/// on it without anyone carrying the result over.
#[tokio::test]
async fn a_direct_prompt_to_a_child_reports_to_its_parent() {
    let f = fixture("Hello from the mock");
    let parent = create_session(&f).await;
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let directory = urlencode(&f.directory.display().to_string());
    let prompt = r#"{"parts": [{"type": "text", "text": "hi"}]}"#;
    let path = format!("/session/{parent_id}/message?directory={directory}");
    let response = send(&f.router, "POST", &path, prompt).await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = send(
        &f.router,
        "POST",
        &format!("/session?directory={directory}"),
        &format!(r#"{{"parentID": "{parent_id}"}}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let child: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    let child_id = child["id"].as_str().unwrap();
    let response = send(
        &f.router,
        "POST",
        &format!("/session/{child_id}/message?directory={directory}"),
        prompt,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let started = std::time::Instant::now();
    loop {
        let response = send(&f.router, "GET", &path, "").await;
        let messages = body_string(response).await;
        if messages.contains("continued this subagent directly") {
            assert!(messages.contains(child_id), "{messages}");
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the parent never heard: {messages}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Tool listing from `/experimental/tool` once the registry is wired
/// (M7.2 acceptance check 4).
#[tokio::test]
async fn experimental_tool_lists_production_registry() {
    let f = fixture("unused");
    // Boot the instance via any location-resolved route first.
    let _ = create_session(&f).await;

    let response = send(
        &f.router,
        "GET",
        &format!(
            "/experimental/tool?provider=anthropic&model=claude&directory={}",
            urlencode(&f.directory.display().to_string())
        ),
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let tools: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    let ids: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["id"].as_str().unwrap())
        .collect();
    // registry.ts:240-249 order. `apply_patch` is gpt-models-only and
    // `websearch` needs a search provider (registry.ts:179-183), so a
    // claude model without env keys lists neither.
    assert_eq!(
        ids,
        vec![
            "invalid",
            "question",
            "bash",
            "read",
            "glob",
            "grep",
            "edit",
            "write",
            "task",
            "subagents",
            "shells",
            "webfetch",
            "todowrite",
            "skill",
            "workflow",
        ]
    );
    // Nothing this branch added is offered to someone who configured none
    // of it: `schedule` waits for a trigger (or `triggers.enabled: true`),
    // the memory tools for `memory.enabled: true`.
    for added in ["schedule", "memory", "session_search"] {
        assert!(!ids.contains(&added), "{added} in {ids:?}");
    }
}

/// `/experimental/tool/ids` (handlers/experimental.ts:101-103).
#[tokio::test]
async fn experimental_tool_ids() {
    let f = fixture("unused");
    let _ = create_session(&f).await;
    let response = send(
        &f.router,
        "GET",
        &format!(
            "/experimental/tool/ids?directory={}",
            urlencode(&f.directory.display().to_string())
        ),
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(response).await;
    let ids: Vec<&str> = serde_json::from_str(&body).unwrap();
    assert!(ids.contains(&"bash"));
    assert!(ids.contains(&"task"));
}

/// `sessionBackground` false when the flag is off (M7.2 acceptance
/// check 3), and `capabilities` reports the flag.
#[tokio::test]
async fn session_background_disabled_by_default() {
    let f = fixture("unused");
    let session = create_session(&f).await;
    let session_id = session["id"].as_str().unwrap().to_string();

    let response = send(&f.router, "GET", "/experimental/capabilities", "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let capabilities: serde_json::Value =
        serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(
        capabilities["backgroundSubagents"],
        serde_json::Value::Bool(false)
    );

    let response = send(
        &f.router,
        "POST",
        &format!(
            "/experimental/session/{}/background?directory={}",
            session_id,
            urlencode(&f.directory.display().to_string())
        ),
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let promoted: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(promoted, serde_json::Value::Bool(false));
}

// -----------------------------------------------------------------------
// M7.5 — share auto-share through the production engine
// -----------------------------------------------------------------------

/// A recording [`ShareHttp`] stub — the share REST API never touches the
/// network in tests (spec §6.2).
#[derive(Default)]
struct RecordingShareHttp {
    posts: std::sync::Mutex<Vec<(String, String)>>,
}

impl alforria_core::share::ShareHttp for RecordingShareHttp {
    fn post(
        &self,
        url: &str,
        _headers: &[(String, String)],
        body: &str,
    ) -> Result<alforria_core::share::ShareHttpResponse, String> {
        self.posts
            .lock()
            .unwrap()
            .push((url.to_string(), body.to_string()));
        if url.ends_with("/sync") {
            return Ok(alforria_core::share::ShareHttpResponse {
                status: 200,
                body: String::new(),
            });
        }
        Ok(alforria_core::share::ShareHttpResponse {
            status: 200,
            body: r#"{"id":"shr_1","url":"https://shr.test/1","secret":"s3cret"}"#.to_string(),
        })
    }

    fn delete(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _body: &str,
    ) -> Result<alforria_core::share::ShareHttpResponse, String> {
        Ok(alforria_core::share::ShareHttpResponse {
            status: 200,
            body: String::new(),
        })
    }
}

#[tokio::test]
async fn session_create_auto_shares_when_config_auto() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("repo")).unwrap();
    // config.share == "auto" turns on the create auto-share fork.
    std::fs::write(
        dir.path().join("repo").join("opencode.json"),
        r#"{"share": "auto"}"#,
    )
    .unwrap();
    let share_http = Arc::new(RecordingShareHttp::default());
    let paths = alforria_core::GlobalPaths::resolve_with(dir.path().to_path_buf(), |_| None);
    let seams = EngineSeams {
        llm: None,
        models: None,
        input_models: None,
        share_http: Some(share_http.clone()),
        env: alforria_server::engine::no_ambient_env(),
        ..EngineSeams::default()
    };
    let mut ctx =
        alforria_server::production_context(&ListenOptions::default(), paths, seams).unwrap();
    // Ambient auth env must not leak into the fixture (see `fixture`).
    Arc::get_mut(&mut ctx).expect("sole owner").auth =
        alforria_server::state::AuthConfig::new("alforria", None);
    let router = routes::build_router(ctx);

    let response = send(
        &router,
        "POST",
        &format!(
            "/session?directory={}",
            urlencode(&dir.path().join("repo").display().to_string())
        ),
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let session: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
    let session_id = session["id"].as_str().unwrap();

    // The auto-share fork posts the legacy create endpoint
    // (`{"sessionID": …}`) and persists the share url on the session.
    // Generous budget: the forked share posts race subprocess git work
    // and can far exceed 5s under a fully parallel workspace test load.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let posts = share_http.posts.lock().unwrap();
        if posts.len() >= 2 || std::time::Instant::now() > deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let posts = share_http.posts.lock().unwrap().clone();
    let create = posts
        .iter()
        .find(|(url, _)| url.ends_with("/api/share"))
        .expect("auto-share fired");
    let expected = format!("{{\"sessionID\":\"{session_id}\"}}");
    assert_eq!(create.1, expected);
}

/// `/session/{id}/shells`: what the agent left running, for a person to see
/// and stop.
#[cfg(unix)]
#[tokio::test]
async fn background_shells_are_listed_read_and_killed() {
    use alforria_core::tool::shell::{jobs, ShellSpawn, ShellSpawner, TokioSpawner};

    let f = fixture("unused");
    let session = create_session(&f).await;
    let id = session["id"].as_str().unwrap();
    let spawner: Arc<dyn ShellSpawner> = Arc::new(TokioSpawner);
    let job = jobs::start(
        &spawner,
        id,
        ShellSpawn {
            shell: "sh".to_string(),
            command: "echo ready; exec sleep 60".to_string(),
            cwd: f.directory.clone(),
            outside_run: false,
        },
        None,
    )
    .await
    .unwrap();
    let uri = |path: &str| {
        format!(
            "/session/{id}/shells{path}?directory={}",
            urlencode(&f.directory.display().to_string())
        )
    };
    let json = |text: String| serde_json::from_str::<serde_json::Value>(&text).unwrap();

    let listed = send(&f.router, "GET", &uri(""), "").await;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = json(body_string(listed).await);
    assert_eq!(listed[0]["id"], job.id.as_str());
    assert_eq!(listed[0]["sessionID"], id);
    assert_eq!(listed[0]["status"], "running");
    assert_eq!(listed[0]["command"], "echo ready; exec sleep 60");

    let one = uri(&format!("/{}", job.id));
    let mut shown = serde_json::Value::Null;
    for _ in 0..100 {
        shown = json(body_string(send(&f.router, "GET", &one, "").await).await);
        if shown["output"] == "ready\n" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(shown["output"], "ready\n");
    // Looking does not take it from the model.
    assert_eq!(job.peek(), "ready\n");

    let killed = json(body_string(send(&f.router, "DELETE", &one, "").await).await);
    assert_eq!(killed["status"], "killed");
    assert_eq!(job.status().label(), "killed by the user");

    let unknown = send(&f.router, "GET", &uri("/sh_nope"), "").await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}
