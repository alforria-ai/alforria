//! Custom providers: an OpenAI-compatible endpoint the operator adds by hand
//! (a local server, a gateway, a hosted API the catalog does not list).
//!
//! alforria extension. Upstream documents the config shape
//! (`provider.<id>` with `npm`, `options.baseURL` and `models`) but its
//! clients only offer to store a key for an unknown id. Every alforria client
//! — `alforria providers add`, the web settings, the TUI — writes the entry
//! through here, so they agree on what a custom provider is. The API key,
//! when there is one, goes to auth.json like any other credential and never
//! into the config file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The SDK package every custom provider speaks: the OpenAI chat
/// completions protocol (`openai-compatible-chat` route).
pub const NPM: &str = "@ai-sdk/openai-compatible";

/// The cap a model's output budget never exceeds when only its context
/// window is known (`OUTPUT_TOKEN_MAX`).
const OUTPUT_CAP: u64 = 32_000;

/// `/^[a-z0-9][a-z0-9-_]*$/` — the id rule of the TUI's custom-provider
/// prompt (`normalizeCustomProviderID`, `dialog-provider.tsx:61-65`).
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// [`valid_id`] with the message every client shows.
pub fn check_id(id: &str) -> Result<(), String> {
    if valid_id(id) {
        Ok(())
    } else {
        Err("Provider ids must start with a lowercase letter or number and only use lowercase letters, numbers, hyphens, and underscores".to_string())
    }
}

/// A display name turned into an id: `"My Gateway"` → `my-gateway`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// The base URL as stored: trimmed, without a trailing `/`, and `http(s)`
/// with a host. It is the URL the chat completions path is appended to, so
/// it usually ends in `/v1`.
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("A base URL is required".to_string());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| format!("Invalid URL: {trimmed}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("The base URL must be http(s): {trimmed}"));
    }
    Ok(trimmed.to_string())
}

/// Whether two base URLs reach the same server: scheme, host and port.
pub fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme()
                && a.host_str() == b.host_str()
                && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

/// The stored key a model listing of `id` at `base_url` may send: only a
/// custom provider's own, and only to the server it was saved for. Any
/// other id (a catalog provider, a key stored for an id with no provider
/// yet), or a URL on another host, gets none — a caller naming an id must
/// not have its key sent to a host of its choosing.
pub fn lendable_key(
    config: &Value,
    builtin: impl Fn(&str) -> bool,
    id: &str,
    base_url: &str,
    stored: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let saved = list(config, builtin).into_iter().find(|p| p.id == id)?;
    same_origin(&saved.base_url, base_url)
        .then(stored)
        .flatten()
}

/// One model of a custom provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The context window, when the server reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
}

impl CustomModel {
    pub fn new(id: impl Into<String>) -> CustomModel {
        CustomModel {
            id: id.into(),
            name: None,
            context: None,
        }
    }

    /// The config entry for a model the operator just added. Tool calls are
    /// on: an agent without tools cannot work, and the servers this targets
    /// (vLLM, llama.cpp, Ollama, LM Studio, gateways) take them.
    fn entry(&self) -> Value {
        let mut entry = json!({
            "name": self.name.clone().unwrap_or_else(|| self.id.clone()),
            "tool_call": true,
        });
        if let Some(context) = self.context.filter(|context| *context > 0) {
            // A window the size of the default output budget leaves no room
            // for the prompt: keep a quarter of it for the answer.
            let output = (context / 4).clamp(1, OUTPUT_CAP);
            entry["limit"] = json!({ "context": context, "output": output });
        }
        entry
    }
}

/// A custom provider as the clients show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub name: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    pub models: Vec<CustomModel>,
}

impl CustomProvider {
    /// A `provider.<id>` config entry read back. `None` for an entry with no
    /// URL of its own: that one adjusts a catalog provider, it does not
    /// define one.
    pub fn from_entry(id: &str, entry: &Value) -> Option<CustomProvider> {
        let base_url = entry["options"]["baseURL"]
            .as_str()
            .or_else(|| entry["api"].as_str())
            .filter(|url| !url.is_empty())?
            .to_string();
        let mut models: Vec<CustomModel> = entry["models"]
            .as_object()
            .map(|models| {
                models
                    .iter()
                    .map(|(id, model)| CustomModel {
                        id: id.clone(),
                        name: model["name"].as_str().map(String::from),
                        context: model["limit"]["context"]
                            .as_f64()
                            .filter(|context| *context > 0.0)
                            .map(|context| context as u64),
                    })
                    .collect()
            })
            .unwrap_or_default();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Some(CustomProvider {
            id: id.to_string(),
            name: entry["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_string(),
            base_url,
            models,
        })
    }

    /// The global-config merge patch that writes this provider. An entry
    /// already there keeps what the operator added by hand (headers, other
    /// options, a model's limits or options); a model no longer listed is
    /// dropped, a new one gets a fresh entry.
    pub fn patch(&self, existing: Option<&Value>) -> Value {
        let existing_models = existing
            .and_then(|entry| entry["models"].as_object())
            .cloned()
            .unwrap_or_default();
        let mut models = Map::new();
        for id in existing_models.keys() {
            if !self.models.iter().any(|model| &model.id == id) {
                models.insert(id.clone(), Value::Null);
            }
        }
        for model in &self.models {
            if !existing_models.contains_key(&model.id) {
                models.insert(model.id.clone(), model.entry());
            }
        }
        let mut entry = json!({
            "npm": NPM,
            "name": self.name,
            "options": { "baseURL": self.base_url },
            "models": models,
        });
        // A hand-written entry may speak another protocol (an Anthropic-style
        // proxy): an edit keeps it.
        if existing.is_some_and(|entry| entry["npm"].is_string()) {
            entry.as_object_mut().expect("object").remove("npm");
        }
        // A hand-written entry may carry the URL as `api`: one URL only.
        if existing.is_some_and(|entry| entry.get("api").is_some()) {
            entry["api"] = Value::Null;
        }
        json!({ "provider": { self.id.clone(): entry } })
    }
}

/// The custom providers a global config document defines: its `provider`
/// entries with a URL of their own whose id `builtin` does not claim.
pub fn list(config: &Value, builtin: impl Fn(&str) -> bool) -> Vec<CustomProvider> {
    let Some(providers) = config["provider"].as_object() else {
        return Vec::new();
    };
    providers
        .iter()
        .filter(|(id, _)| !builtin(id))
        .filter_map(|(id, entry)| CustomProvider::from_entry(id, entry))
        .collect()
}

/// The global-config merge patch that removes provider `id`, and the default
/// models that point at it (a dangling default fails every new session).
pub fn removal_patch(config: &Value, id: &str) -> Value {
    let mut patch = json!({ "provider": { id: Value::Null } });
    let prefix = format!("{id}/");
    for key in ["model", "small_model"] {
        if config[key]
            .as_str()
            .is_some_and(|model| model.starts_with(&prefix))
        {
            patch[key] = Value::Null;
        }
    }
    patch
}

/// The global config file a write goes to: the first that exists of
/// `opencode.jsonc`, `opencode.json`, `config.json`, else `opencode.jsonc`
/// (the server's `PATCH /global/config` order).
pub fn global_config_file(config_dir: &Path) -> PathBuf {
    [
        config_dir.join("opencode.jsonc"),
        config_dir.join("opencode.json"),
        config_dir.join("config.json"),
    ]
    .into_iter()
    .find(|file| file.exists())
    .unwrap_or_else(|| config_dir.join("opencode.jsonc"))
}

/// The config document at `file`, `{}` when there is none.
pub fn read_config(file: &Path) -> Result<Value, crate::CoreError> {
    match std::fs::read_to_string(file) {
        Ok(text) if !text.trim().is_empty() => crate::parse_jsonc(&text, file),
        _ => Ok(json!({})),
    }
}

/// Merge `patch` into the config file at `file` and write it back, after
/// checking the result still decodes. For the CLI, which edits the host
/// files directly; the server goes through its `PATCH /global/config`
/// writer, which also reloads its instances. Comments are not kept (as
/// `alforria mcp add`).
pub fn write_patch(file: &Path, patch: &Value) -> Result<Value, crate::CoreError> {
    let mut config = read_config(file)?;
    crate::merge_patch(&mut config, patch);
    crate::config::schema::decode_config(&config, file)?;
    let text = serde_json::to_string_pretty(&config).expect("a JSON value serializes");
    let io = |err: std::io::Error| crate::CoreError::Storage(format!("{}: {err}", file.display()));
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    std::fs::write(file, format!("{text}\n")).map_err(io)?;
    Ok(config)
}

/// The models an OpenAI-compatible server lists at `{base_url}/models`.
///
/// Blocking: the fetch runs on a plain thread with its own client, so it is
/// safe from sync code and (through `spawn_blocking`) from async handlers.
pub fn discover_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<CustomModel>, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let key = api_key.filter(|key| !key.is_empty()).map(String::from);
    let fetch_url = url.clone();
    let fetched = std::thread::spawn(move || -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|err| err.to_string())?;
        let mut request = client.get(&fetch_url);
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = request.send().map_err(|err| {
            if err.is_connect() {
                "could not connect".to_string()
            } else if err.is_timeout() {
                "timed out".to_string()
            } else {
                err.to_string()
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => format!("{status} (check the API key)"),
                _ => status.to_string(),
            });
        }
        response.text().map_err(|err| err.to_string())
    })
    .join()
    .unwrap_or_else(|_| Err("the request failed".to_string()));
    let text = fetched.map_err(|reason| format!("Could not list models at {url}: {reason}"))?;
    let models = parse_models(&text)
        .ok_or_else(|| format!("{url} did not answer with an OpenAI-style model list"))?;
    if models.is_empty() {
        return Err(format!("{url} lists no models"));
    }
    Ok(models)
}

/// An OpenAI-style `{ "data": [{ "id": … }] }` list (or a bare array, or
/// `{ "models": [...] }`), sorted and deduplicated. The context window is
/// read from whichever field the server uses for it.
fn parse_models(text: &str) -> Option<Vec<CustomModel>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let entries = value["data"]
        .as_array()
        .or_else(|| value["models"].as_array())
        .or_else(|| value.as_array())?;
    let mut models: Vec<CustomModel> = entries
        .iter()
        .filter_map(|entry| {
            let id = entry["id"]
                .as_str()
                .or_else(|| entry["model"].as_str())
                .or_else(|| entry["name"].as_str())
                .filter(|id| !id.is_empty())?;
            let context = [
                "context_length",
                "max_model_len",
                "context_window",
                "max_context_length",
            ]
            .iter()
            .find_map(|key| entry[*key].as_u64())
            .filter(|context| *context > 0);
            Some(CustomModel {
                id: id.to_string(),
                name: None,
                context,
            })
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_the_tui_rule() {
        for id in ["ollama", "my-gateway", "lm_studio", "1st"] {
            assert!(valid_id(id), "{id}");
        }
        for id in ["", "-x", "My", "a b", "a/b", "_x"] {
            assert!(!valid_id(id), "{id}");
        }
        assert_eq!(slug("  My Local  Gateway! "), "my-local-gateway");
        assert_eq!(slug("LM Studio (v1)"), "lm-studio-v1");
    }

    #[test]
    fn base_urls_are_trimmed_and_must_be_http() {
        assert_eq!(
            normalize_base_url(" http://localhost:11434/v1/ ").unwrap(),
            "http://localhost:11434/v1"
        );
        assert!(normalize_base_url("").is_err());
        assert!(normalize_base_url("localhost:1234").is_err());
        assert!(normalize_base_url("file:///etc").is_err());
    }

    #[test]
    fn model_lists_in_the_shapes_servers_use() {
        let openai =
            r#"{"object":"list","data":[{"id":"b"},{"id":"a","max_model_len":8192},{"id":"b"}]}"#;
        assert_eq!(
            parse_models(openai).unwrap(),
            vec![
                CustomModel {
                    id: "a".into(),
                    name: None,
                    context: Some(8192)
                },
                CustomModel::new("b"),
            ]
        );
        let router = r#"{"data":[{"id":"x/y","context_length":128000}]}"#;
        assert_eq!(parse_models(router).unwrap()[0].context, Some(128000));
        assert_eq!(
            parse_models(r#"{"models":[{"name":"llama3"}]}"#).unwrap(),
            vec![CustomModel::new("llama3")]
        );
        assert!(parse_models("<html>").is_none());
        assert!(parse_models(r#"{"error":"nope"}"#).is_none());
    }

    fn provider(models: &[&str]) -> CustomProvider {
        CustomProvider {
            id: "gw".into(),
            name: "Gateway".into(),
            base_url: "https://gw.example/v1".into(),
            models: models.iter().map(|id| CustomModel::new(*id)).collect(),
        }
    }

    #[test]
    fn a_new_provider_patch_is_a_complete_openai_compatible_entry() {
        let mut model = CustomModel::new("big");
        model.context = Some(8192);
        let mut p = provider(&["small"]);
        p.models.push(model);
        let patch = p.patch(None);
        assert_eq!(
            patch,
            json!({"provider": {"gw": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Gateway",
                "options": {"baseURL": "https://gw.example/v1"},
                "models": {
                    "small": {"name": "small", "tool_call": true},
                    "big": {"name": "big", "tool_call": true,
                            "limit": {"context": 8192, "output": 2048}},
                },
            }}})
        );
        // The patch decodes as a config, and reads back as the provider.
        let mut config = json!({});
        crate::merge_patch(&mut config, &patch);
        crate::config::schema::decode_config(&config, Path::new("opencode.jsonc")).unwrap();
        let back = &list(&config, |_| false)[0];
        assert_eq!(back.name, "Gateway");
        assert_eq!(back.base_url, "https://gw.example/v1");
        assert_eq!(
            back.models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["big", "small"]
        );
        assert_eq!(back.models[0].context, Some(8192));
    }

    #[test]
    fn an_edit_keeps_hand_written_settings_and_drops_removed_models() {
        let mut config = json!({"provider": {"gw": {
            "api": "https://old.example/v1",
            "options": {"timeout": 5000, "baseURL": "https://old.example/v1"},
            "headers": {"x-team": "a"},
            "models": {
                "kept": {"name": "Kept", "limit": {"context": 1000, "output": 100}},
                "gone": {"name": "gone"},
            },
        }}});
        let existing = config["provider"]["gw"].clone();
        let patch = provider(&["kept", "new"]).patch(Some(&existing));
        crate::merge_patch(&mut config, &patch);
        let entry = &config["provider"]["gw"];
        assert_eq!(entry["options"]["baseURL"], "https://gw.example/v1");
        assert_eq!(entry["options"]["timeout"], 5000);
        assert_eq!(entry["headers"]["x-team"], "a");
        assert!(entry.get("api").is_none());
        assert_eq!(entry["models"]["kept"]["name"], "Kept");
        assert_eq!(entry["models"]["kept"]["limit"]["context"], 1000);
        assert!(entry["models"].get("gone").is_none());
        assert_eq!(entry["models"]["new"]["tool_call"], true);
    }

    #[test]
    fn an_edit_keeps_another_protocol_and_writes_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config").join("opencode.jsonc");
        assert_eq!(read_config(&file).unwrap(), json!({}));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{
              // a hand-written proxy
              "model": "proxy/a",
              "provider": {"proxy": {"npm": "@ai-sdk/anthropic", "api": "https://p.example", "models": {"a": {}}}}
            }"#,
        )
        .unwrap();
        let config = read_config(&file).unwrap();
        let mut edited = list(&config, |_| false).remove(0);
        assert_eq!(edited.base_url, "https://p.example");
        edited.models.push(CustomModel::new("b"));
        let written = write_patch(&file, &edited.patch(config["provider"].get("proxy"))).unwrap();
        assert_eq!(written["provider"]["proxy"]["npm"], "@ai-sdk/anthropic");
        assert_eq!(read_config(&file).unwrap(), written);
        let removed = write_patch(&file, &removal_patch(&written, "proxy")).unwrap();
        assert_eq!(removed, json!({"provider": {}}));
        // A patch that breaks the schema is refused, and nothing is written.
        assert!(write_patch(&file, &json!({"provider": {"x": {"models": 3}}})).is_err());
        assert_eq!(read_config(&file).unwrap(), removed);
    }

    #[test]
    fn listing_skips_builtin_ids_and_url_less_overrides() {
        let config = json!({"provider": {
            "openai": {"options": {"baseURL": "https://proxy.example/v1"}},
            "anthropic": {"options": {"timeout": 1}},
            "local": {"api": "http://localhost:8080/v1", "models": {}},
        }});
        let ids: Vec<String> = list(&config, |id| id == "openai")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["local"]);
    }

    #[test]
    fn a_stored_key_is_lent_only_to_its_own_server() {
        let config = json!({"provider": {
            "gw": {"options": {"baseURL": "https://gw.example/v1"}},
            "openai": {"options": {"baseURL": "https://proxy.example/v1"}},
        }});
        let builtin = |id: &str| id == "openai";
        let key = || Some("sk".to_string());
        let lend = |id: &str, url: &str| lendable_key(&config, builtin, id, url, key);
        assert_eq!(lend("gw", "https://gw.example/v2"), Some("sk".into()));
        assert_eq!(lend("gw", "https://gw.example:443/v1"), Some("sk".into()));
        assert_eq!(lend("gw", "https://evil.example/v1"), None);
        assert_eq!(lend("gw", "http://gw.example/v1"), None);
        assert_eq!(lend("gw", "https://gw.example:8443/v1"), None);
        // A catalog provider, or an id with a key but no provider: never.
        assert_eq!(lend("openai", "https://proxy.example/v1"), None);
        assert_eq!(lend("stray", "https://gw.example/v1"), None);
    }

    #[test]
    fn removal_clears_defaults_that_point_at_the_provider() {
        let config = json!({"model": "gw/big", "small_model": "openai/mini"});
        assert_eq!(
            removal_patch(&config, "gw"),
            json!({"provider": {"gw": null}, "model": null})
        );
        assert_eq!(
            removal_patch(&json!({"model": "gwx/a"}), "gw"),
            json!({"provider": {"gw": null}})
        );
    }

    #[test]
    fn discovery_reads_a_live_server_and_sends_the_key() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"data":[{"id":"m1"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        let models =
            discover_models(&format!("http://127.0.0.1:{port}/v1/"), Some("sk-x")).unwrap();
        assert_eq!(models, vec![CustomModel::new("m1")]);
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /v1/models "), "{request}");
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer sk-x"),
            "{request}"
        );
    }

    #[test]
    fn discovery_failure_names_the_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = discover_models(&format!("http://127.0.0.1:{port}/v1"), None).unwrap_err();
        assert!(
            err.contains(&format!("http://127.0.0.1:{port}/v1/models")),
            "{err}"
        );
    }
}
