//! Custom providers (`routes/custom_provider.rs`): saving one writes an
//! OpenAI-compatible entry to the global config, keeps the key in the auth
//! store, and the provider list picks it up; removing one undoes both.

use std::io::{Read, Write};
use std::sync::Arc;

use alforria_server::routes;
use alforria_server::state::ServerContext;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let response = router
        .clone()
        .oneshot(
            request
                .body(match body {
                    Some(body) => Body::from(body.to_string()),
                    None => Body::empty(),
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// An OpenAI-compatible server that lists `body` at any path and records
/// the authorization header of each request.
fn model_server(body: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let auth = request
                .lines()
                .find_map(|line| line.strip_prefix("authorization: "))
                .unwrap_or("")
                .to_string();
            record.lock().unwrap().push(auth);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), seen)
}

fn closed_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/v1")
}

struct Fixture {
    _dir: tempfile::TempDir,
    repo: std::path::PathBuf,
    file: std::path::PathBuf,
    ctx: Arc<ServerContext>,
    router: axum::Router,
}

/// A production context over a temporary home: real instances, so the
/// provider list is built from the config the routes write, with the
/// catalog offline and auth.json under the home.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let repo = root.join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let paths = alforria_core::GlobalPaths::resolve_with(home, |_| None);
    let file = paths.config.join("opencode.jsonc");
    let seams = alforria_server::engine::EngineSeams {
        env: alforria_server::engine::no_ambient_env(),
        ..Default::default()
    };
    let ctx = alforria_server::production_context(
        &alforria_server::ListenOptions::default(),
        paths,
        seams,
    )
    .unwrap();
    let router = routes::build_router(ctx.clone());
    Fixture {
        _dir: dir,
        repo,
        file,
        ctx,
        router,
    }
}

fn written(f: &Fixture) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&f.file).unwrap()).unwrap()
}

fn provider_entry(f: &Fixture, id: &str) -> Option<Value> {
    let text = std::fs::read_to_string(&f.file).ok()?;
    let config: Value = serde_json::from_str(&text).ok()?;
    config["provider"].get(id).cloned()
}

#[tokio::test]
async fn a_saved_provider_is_configured_listed_and_removable() {
    let f = fixture();
    let (url, seen) = model_server(
        r#"{"object":"list","data":[{"id":"qwen-coder","max_model_len":32768},{"id":"llama"}]}"#,
    );

    // Discovery before saving: the models, with the key sent along.
    let (status, body) = call(
        &f.router,
        "POST",
        "/provider/discover",
        Some(json!({"baseURL": format!("{url}/"), "apiKey": "sk-local"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["models"],
        json!([{"id": "llama"}, {"id": "qwen-coder", "context": 32768}])
    );
    assert_eq!(seen.lock().unwrap().last().unwrap(), "bearer sk-local");

    // Saving without models lists them from the server.
    let (status, saved) = call(
        &f.router,
        "PUT",
        "/provider/custom/local",
        Some(json!({"name": "Local vLLM", "baseURL": url, "apiKey": " sk-local "})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["id"], "local");
    assert_eq!(saved["name"], "Local vLLM");
    assert_eq!(saved["baseURL"], url);
    assert_eq!(saved["key"], true);
    assert_eq!(saved["models"].as_array().unwrap().len(), 2);

    // The key is a credential, not config.
    let stored = f.ctx.auth_store.all().unwrap();
    assert_eq!(stored["local"], json!({"type": "api", "key": "sk-local"}));
    let config = written(&f);
    let entry = &config["provider"]["local"];
    assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
    assert_eq!(entry["options"], json!({"baseURL": url}));
    assert_eq!(
        entry["models"]["qwen-coder"],
        json!({"name": "qwen-coder", "tool_call": true,
               "limit": {"context": 32768, "output": 8192}})
    );
    assert!(!std::fs::read_to_string(&f.file)
        .unwrap()
        .contains("sk-local"));

    let (status, listed) = call(&f.router, "GET", "/provider/custom", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed, json!([saved]));

    // The provider list the clients pick models from has it, connected.
    let dir: String = f
        .repo
        .display()
        .to_string()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    let dir = format!("directory={dir}");
    let (status, providers) = call(&f.router, "GET", &format!("/provider?{dir}"), None).await;
    assert_eq!(status, StatusCode::OK, "{providers}");
    let local = providers["all"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "local")
        .unwrap_or_else(|| panic!("no local provider: {providers}"));
    assert_eq!(local["name"], "Local vLLM");
    // The URL reaches the request through the provider's options
    // (`provider_runtime::llm_options`), as upstream's custom providers.
    assert_eq!(local["options"]["baseURL"], url);
    assert_eq!(
        local["models"]["qwen-coder"]["api"]["npm"],
        "@ai-sdk/openai-compatible"
    );
    assert_eq!(
        local["models"]["qwen-coder"]["capabilities"]["toolcall"],
        true
    );
    assert!(providers["connected"]
        .as_array()
        .unwrap()
        .contains(&json!("local")));

    // An edit with explicit models keeps the key and drops what's unlisted.
    let (status, edited) = call(
        &f.router,
        "PUT",
        "/provider/custom/local",
        Some(json!({"baseURL": url, "models": ["llama", {"id": "extra", "context": 4096}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["name"], "Local vLLM");
    assert_eq!(
        edited["models"],
        json!([{"id": "extra", "name": "extra", "context": 4096},
               {"id": "llama", "name": "llama"}])
    );
    assert_eq!(f.ctx.auth_store.all().unwrap()["local"]["key"], "sk-local");

    // Removing it drops the entry, the key, and a default pointing at it.
    let (status, _) = call(
        &f.router,
        "PATCH",
        "/global/config",
        Some(json!({"model": "local/llama"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&f.router, "DELETE", "/provider/custom/local", None).await;
    assert_eq!(status, StatusCode::OK);
    let config = written(&f);
    assert!(config["provider"].get("local").is_none(), "{config}");
    assert!(config.get("model").is_none(), "{config}");
    assert!(!f.ctx.auth_store.has("local"));
    let (_, listed) = call(&f.router, "GET", "/provider/custom", None).await;
    assert_eq!(listed, json!([]));
    let (status, _) = call(&f.router, "DELETE", "/provider/custom/local", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_server_that_lists_nothing_asks_for_model_ids() {
    let f = fixture();
    let url = closed_url();
    let (status, body) = call(
        &f.router,
        "PUT",
        "/provider/custom/offline",
        Some(json!({"baseURL": url})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["service"], "models");
    assert!(
        body["message"].as_str().unwrap().contains("/v1/models"),
        "{body}"
    );
    assert_eq!(provider_entry(&f, "offline"), None, "nothing was written");

    // Named models need no discovery, and no key.
    let (status, saved) = call(
        &f.router,
        "PUT",
        "/provider/custom/offline",
        Some(json!({"baseURL": url, "models": ["m1", " ", "m1"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["key"], false);
    assert_eq!(saved["name"], "offline");
    assert_eq!(saved["models"], json!([{"id": "m1", "name": "m1"}]));
}

#[tokio::test]
async fn ids_urls_and_catalog_providers_are_refused() {
    let f = fixture();
    let url = closed_url();
    for (id, base, field) in [
        ("Bad Id", url.as_str(), "id"),
        ("libertai", url.as_str(), "id"),
        ("fine", "localhost:1234", "baseURL"),
        ("fine", "", "baseURL"),
    ] {
        let (status, body) = call(
            &f.router,
            "PUT",
            &format!("/provider/custom/{}", id.replace(' ', "%20")),
            Some(json!({"baseURL": base, "models": ["m"]})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id} {base}: {body}");
        assert_eq!(body["field"], field, "{body}");
    }
    assert_eq!(provider_entry(&f, "fine"), None);
    assert_eq!(provider_entry(&f, "libertai"), None);
}

/// A stored key goes only to the server its custom provider was saved
/// for: naming a provider never sends its key — or a catalog provider's,
/// or a key stored for an id with no provider — to a host of the caller's
/// choosing.
#[tokio::test]
async fn a_stored_key_is_never_sent_to_another_host() {
    let f = fixture();
    let (home, home_seen) = model_server(r#"{"data":[{"id":"m"}]}"#);
    let (other, other_seen) = model_server(r#"{"data":[{"id":"m"}]}"#);
    let (status, _) = call(
        &f.router,
        "PUT",
        "/provider/custom/gw",
        Some(json!({"baseURL": home, "apiKey": "sk-gw", "models": ["m"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    f.ctx
        .auth_store
        .set("stray", json!({"type": "api", "key": "sk-stray"}))
        .unwrap();
    f.ctx
        .auth_store
        .set("libertai", json!({"type": "api", "key": "sk-libertai"}))
        .unwrap();

    // Its own server: lent.
    let (status, _) = call(
        &f.router,
        "POST",
        "/provider/discover",
        Some(json!({"baseURL": format!("{home}/other-path"), "providerID": "gw"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(home_seen.lock().unwrap().last().unwrap(), "bearer sk-gw");

    // Another host, a catalog provider, an id with only a key: never.
    for id in ["gw", "libertai", "stray"] {
        let (status, _) = call(
            &f.router,
            "POST",
            "/provider/discover",
            Some(json!({"baseURL": other, "providerID": id})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other_seen.lock().unwrap().last().unwrap(), "", "{id}");
    }
    // Nor when an edit moves the provider: the listing goes out keyless.
    let (status, _) = call(
        &f.router,
        "PUT",
        "/provider/custom/gw",
        Some(json!({"baseURL": other})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other_seen.lock().unwrap().last().unwrap(), "");
    let (status, _) = call(
        &f.router,
        "PUT",
        "/provider/custom/stray",
        Some(json!({"baseURL": other})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other_seen.lock().unwrap().last().unwrap(), "");
    assert!(other_seen
        .lock()
        .unwrap()
        .iter()
        .all(|auth| auth.is_empty()));
}
