//! alforria extension — custom providers (`alforria_core::custom_provider`):
//! an OpenAI-compatible endpoint the operator adds from the web settings or
//! the TUI, written to the global config like `PATCH /global/config` does,
//! with its API key in auth.json like `PUT /auth/{providerID}`.
//!
//! * `GET /provider/custom` — the custom providers the global config defines;
//! * `POST /provider/discover` — the models a URL lists (before saving);
//! * `PUT /provider/custom/{providerID}` — add or edit one;
//! * `DELETE /provider/custom/{providerID}` — remove one and its key.
//!
//! None of these is in a scope table, so each needs `admin`
//! (`middleware/scope.rs`): they write the host config and its credentials.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as PathParam, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};

use alforria_core::custom_provider::{self, CustomModel, CustomProvider};

use crate::error::{ApiError, ServerError};
use crate::provider::load_catalog;
use crate::routes::v1::global_control::{patch_global_config, read_global_config};
use crate::routes::v1::util::{defect, json_ok};
use crate::state::ServerContext;

pub fn register(router: Router<Arc<ServerContext>>) -> Router<Arc<ServerContext>> {
    router
        .route("/provider/custom", get(list))
        .route("/provider/discover", post(discover))
        .route("/provider/custom/{providerID}", put(save).delete(remove))
}

fn invalid(message: impl Into<String>, field: &str) -> ServerError {
    ServerError::Api(ApiError::InvalidRequest {
        message: message.into(),
        kind: None,
        field: Some(field.to_string()),
    })
}

/// Discovery failed: `UpstreamError` with `service: "models"`, which a
/// client answers by asking for the model ids.
fn unreachable_models(message: String) -> ServerError {
    ServerError::Api(ApiError::Upstream {
        message,
        service: Some("models".to_string()),
        status: None,
    })
}

fn parse<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ServerError> {
    serde_json::from_slice(body).map_err(|err| invalid(format!("Invalid payload: {err}"), "body"))
}

/// Whether the catalog (models.dev and LibertAI) already has `id`: that one
/// is connected from the provider list, not redefined.
fn builtin_ids(ctx: &ServerContext) -> Result<impl Fn(&str) -> bool, ServerError> {
    let catalog = load_catalog(&ctx.catalog)?;
    Ok(move |id: &str| catalog.contains_key(id))
}

/// The provider as the clients show it, with whether a key is stored.
fn summary(ctx: &ServerContext, provider: &CustomProvider) -> Value {
    let mut value = serde_json::to_value(provider).expect("serializable");
    value["key"] = json!(ctx.auth_store.has(&provider.id));
    value
}

/// The stored API key for `id`, if it is an `api` credential.
fn stored_key(ctx: &ServerContext, id: &str) -> Option<String> {
    let all = ctx.auth_store.all().ok()?;
    let info = all.get(id)?;
    (info["type"] == "api")
        .then(|| info["key"].as_str().map(String::from))
        .flatten()
}

/// The stored key a model listing of `id` at `base_url` may send
/// (`custom_provider::lendable_key`): a custom provider's own, to its own
/// server — never another provider's, never to another host.
fn lendable_key(
    ctx: &ServerContext,
    id: &str,
    base_url: &str,
) -> Result<Option<String>, ServerError> {
    let config = read_global_config(ctx)?;
    let builtin = builtin_ids(ctx)?;
    Ok(custom_provider::lendable_key(
        &config,
        builtin,
        id,
        base_url,
        || stored_key(ctx, id),
    ))
}

async fn discover_blocking(
    base_url: String,
    key: Option<String>,
) -> Result<Vec<CustomModel>, ServerError> {
    tokio::task::spawn_blocking(move || custom_provider::discover_models(&base_url, key.as_deref()))
        .await
        .map_err(defect)?
        .map_err(unreachable_models)
}

async fn list(State(ctx): State<Arc<ServerContext>>) -> Result<Response, ServerError> {
    let config = read_global_config(&ctx)?;
    let builtin = builtin_ids(&ctx)?;
    let providers: Vec<Value> = custom_provider::list(&config, builtin)
        .iter()
        .map(|provider| summary(&ctx, provider))
        .collect();
    Ok(json_ok(providers))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoverBody {
    #[serde(rename = "baseURL")]
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    /// Edit form: with no key typed, use the one stored for this provider —
    /// only when it is a custom provider and `baseURL` is on its saved server.
    #[serde(default, rename = "providerID")]
    provider_id: Option<String>,
}

async fn discover(
    State(ctx): State<Arc<ServerContext>>,
    body: Bytes,
) -> Result<Response, ServerError> {
    let body: DiscoverBody = parse(&body)?;
    let base_url =
        custom_provider::normalize_base_url(&body.base_url).map_err(|m| invalid(m, "baseURL"))?;
    let key = match body.api_key.filter(|key| !key.trim().is_empty()) {
        Some(key) => Some(key),
        None => match body.provider_id.as_deref() {
            Some(id) => lendable_key(&ctx, id, &base_url)?,
            None => None,
        },
    };
    let models = discover_blocking(base_url, key).await?;
    Ok(json_ok(json!({ "models": models })))
}

/// A model as a request names it: an id, or `{ id, name?, context? }`.
#[derive(Deserialize)]
#[serde(untagged)]
enum ModelInput {
    Id(String),
    Model(CustomModel),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "baseURL")]
    base_url: String,
    /// Stored in auth.json. Absent or empty keeps the stored key.
    #[serde(default)]
    api_key: Option<String>,
    /// Absent or empty: the models the server lists.
    #[serde(default)]
    models: Option<Vec<ModelInput>>,
}

async fn save(
    State(ctx): State<Arc<ServerContext>>,
    PathParam(provider_id): PathParam<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ServerError> {
    let body: SaveBody = parse(&body)?;
    custom_provider::check_id(&provider_id).map_err(|m| invalid(m, "id"))?;
    if builtin_ids(&ctx)?(&provider_id) {
        return Err(invalid(
            format!(
                "{provider_id} is already a catalog provider: connect it from the provider list, or pick another id"
            ),
            "id",
        ));
    }
    let base_url =
        custom_provider::normalize_base_url(&body.base_url).map_err(|m| invalid(m, "baseURL"))?;
    let api_key = body
        .api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());

    let mut models: Vec<CustomModel> = Vec::new();
    for model in body.models.unwrap_or_default() {
        let model = match model {
            ModelInput::Id(id) => CustomModel::new(id.trim()),
            ModelInput::Model(model) => CustomModel {
                id: model.id.trim().to_string(),
                ..model
            },
        };
        if model.id.is_empty() {
            continue;
        }
        if !models.iter().any(|known| known.id == model.id) {
            models.push(model);
        }
    }
    if models.is_empty() {
        let key = match api_key.clone() {
            Some(key) => Some(key),
            None => lendable_key(&ctx, &provider_id, &base_url)?,
        };
        models = discover_blocking(base_url.clone(), key).await?;
    }

    let config = read_global_config(&ctx)?;
    let name = body
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            config["provider"][&provider_id]["name"]
                .as_str()
                .map(String::from)
        })
        .unwrap_or_else(|| provider_id.clone());
    let provider = CustomProvider {
        id: provider_id.clone(),
        name,
        base_url,
        models,
    };
    let patch = provider.patch(config["provider"].get(&provider_id));
    // The key first: a provider that reloads without it would list as
    // connected yet fail its first request.
    if let Some(key) = api_key {
        ctx.auth_store.audit(&format!(
            "PUT /provider/custom/{provider_id:?} {}",
            crate::routes::v1::global_control::client_of(&headers)
        ));
        ctx.auth_store
            .set(&provider_id, json!({ "type": "api", "key": key }))?;
    }
    let merged = patch_global_config(&ctx, &patch)?;
    let saved = CustomProvider::from_entry(&provider_id, &merged["provider"][&provider_id])
        .unwrap_or(provider);
    Ok(json_ok(summary(&ctx, &saved)))
}

async fn remove(
    State(ctx): State<Arc<ServerContext>>,
    PathParam(provider_id): PathParam<String>,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let config = read_global_config(&ctx)?;
    let builtin = builtin_ids(&ctx)?;
    if !custom_provider::list(&config, builtin)
        .iter()
        .any(|provider| provider.id == provider_id)
    {
        return Err(ServerError::Api(ApiError::not_found(format!(
            "No custom provider {provider_id}"
        ))));
    }
    patch_global_config(&ctx, &custom_provider::removal_patch(&config, &provider_id))?;
    if ctx.auth_store.has(&provider_id) {
        ctx.auth_store.audit(&format!(
            "DELETE /provider/custom/{provider_id:?} {}",
            crate::routes::v1::global_control::client_of(&headers)
        ));
        ctx.auth_store.remove(&provider_id)?;
    }
    Ok(json_ok(true))
}
