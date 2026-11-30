//! Custom providers end to end: the `Other` prompts typed into the TUI,
//! their effects run against the real server (in process), the model list
//! read from a stand-in OpenAI-compatible endpoint, and the bootstrap that
//! follows showing the provider — then removing it again.

use std::io::{Read, Write};
use std::sync::Arc;

use alforria_server::engine::EngineSeams;
use alforria_server::{routes, ListenOptions};
use alforria_tui::state::{self, App, Args, Effect, Msg, PendingDialog};
use alforria_tui::transport::api::{HttpClientConfig, HttpServerApi, ServerApi};
use alforria_tui::{execute_effect, ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

/// An OpenAI-compatible endpoint that lists two models.
fn model_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"object":"list","data":[{"id":"coder"},{"id":"chat"}]}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}

fn closed_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/v1")
}

async fn drive(app: &Arc<tokio::sync::Mutex<App>>, api: &Arc<dyn ServerApi>, msg: Msg) {
    let effects = {
        let mut locked = app.lock().await;
        state::update(&mut locked, msg)
    };
    for effect in effects {
        execute_effect(app, Arc::clone(api), effect).await;
    }
}

async fn press(app: &Arc<tokio::sync::Mutex<App>>, api: &Arc<dyn ServerApi>, code: KeyCode) {
    drive(app, api, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))).await;
}

async fn submit(app: &Arc<tokio::sync::Mutex<App>>, api: &Arc<dyn ServerApi>, text: &str) {
    for char in text.chars() {
        press(app, api, KeyCode::Char(char)).await;
    }
    press(app, api, KeyCode::Enter).await;
}

fn custom_ids(app: &App) -> Vec<String> {
    app.state
        .sync
        .custom_provider
        .iter()
        .filter_map(|p| p["id"].as_str().map(String::from))
        .collect()
}

fn listed(app: &App, id: &str) -> Option<Value> {
    app.state.sync.provider_next["all"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == id)
        .cloned()
}

fn toast(app: &App) -> String {
    app.ui
        .toasts
        .last()
        .map(|t| t.message.clone())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_adds_lists_and_removes_a_custom_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let paths = alforria_core::GlobalPaths::resolve_with(root.join("home"), |_| None);
    let seams = EngineSeams {
        env: alforria_server::engine::no_ambient_env(),
        ..EngineSeams::default()
    };
    let mut ctx = alforria_server::production_context(&ListenOptions::default(), paths, seams)
        .expect("server context");
    Arc::get_mut(&mut ctx).expect("sole owner").auth =
        alforria_server::state::AuthConfig::new("alforria", None);
    let backend = Arc::new(alforria_tui::transport::backend::ServiceBackend::new(
        routes::build_router(ctx.clone()),
    ));
    let api: Arc<dyn ServerApi> = Arc::new(HttpServerApi::with_backend(
        HttpClientConfig {
            base_url: alforria_tui::transport::backend::IN_PROCESS_BASE_URL.to_string(),
            directory: Some(repo.to_string_lossy().into_owned()),
            headers: Vec::new(),
        },
        backend,
    ));
    let state_dir = tempfile::tempdir().unwrap();
    let app = Arc::new(tokio::sync::Mutex::new(App::new(
        alforria_tui::config::TuiConfig::default(),
        Args::default(),
        Some(state_dir.path()),
    )));
    execute_effect(&app, Arc::clone(&api), Effect::Bootstrap { fatal: true }).await;
    assert!(custom_ids(&*app.lock().await).is_empty());

    // No provider is connected: the first update opens the provider list,
    // where `Other` starts the custom flow — a new id, its URL, no key: the
    // server lists the models.
    drive(&app, &api, Msg::Bus(Vec::new())).await;
    assert_eq!(
        app.lock().await.ui.dialogs.top_kind(),
        Some(&PendingDialog::ProviderConnect)
    );
    submit(&app, &api, "Other").await;
    assert_eq!(
        app.lock().await.ui.dialogs.top_kind(),
        Some(&PendingDialog::ProviderCustomId)
    );
    let url = model_server();
    submit(&app, &api, "local").await;
    submit(&app, &api, &url).await;
    submit(&app, &api, "").await;
    {
        let app = app.lock().await;
        assert_eq!(toast(&app), "Saved local with 2 models");
        assert_eq!(custom_ids(&app), ["local"]);
        let local = listed(&app, "local").expect("the provider list has it");
        let mut models: Vec<&String> = local["models"].as_object().unwrap().keys().collect();
        models.sort();
        assert_eq!(models, ["chat", "coder"]);
        assert!(app.ui.dialogs.is_empty());
    }

    // An endpoint that lists nothing: the model ids are asked for.
    ui::dialogs::open(&mut *app.lock().await, PendingDialog::ProviderCustomId);
    submit(&app, &api, "offline").await;
    submit(&app, &api, &closed_url()).await;
    submit(&app, &api, "sk-offline").await;
    {
        let app = app.lock().await;
        assert!(
            matches!(
                app.ui.dialogs.top_kind(),
                Some(PendingDialog::ProviderCustomModels { api_key: Some(key), .. })
                    if key == "sk-offline"
            ),
            "{:?}",
            app.ui.dialogs.top_kind()
        );
        assert_eq!(custom_ids(&app), ["local"], "nothing saved yet");
    }
    submit(&app, &api, "m1, m2").await;
    {
        let app = app.lock().await;
        assert_eq!(toast(&app), "Saved offline with 2 models");
        assert_eq!(custom_ids(&app), ["local", "offline"]);
        let offline = app
            .state
            .sync
            .custom_provider
            .iter()
            .find(|p| p["id"] == "offline")
            .unwrap();
        assert_eq!(offline["key"], true);
    }
    assert!(ctx.auth_store.has("offline"));

    // Its auth-method list offers removal.
    ui::dialogs::open(
        &mut *app.lock().await,
        PendingDialog::ProviderAuthMethod {
            provider_id: "local".to_string(),
        },
    );
    let titles: Vec<String> = ui::dialogs::model::auth_method_options(&*app.lock().await, "local")
        .into_iter()
        .map(|o| o.title)
        .collect();
    let remove = titles
        .iter()
        .position(|t| t == "Remove custom provider")
        .expect("a remove option");
    for _ in 0..remove {
        press(&app, &api, KeyCode::Down).await;
    }
    press(&app, &api, KeyCode::Enter).await;
    {
        let app = app.lock().await;
        assert_eq!(toast(&app), "Removed local");
        assert_eq!(custom_ids(&app), ["offline"]);
        assert!(listed(&app, "local").is_none());
    }
}
