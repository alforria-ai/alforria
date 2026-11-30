//! Built-in LibertAI provider — LTAI_PRICING aggregate + `/v1/models` → catalog `Provider`.
//!
//! The provider id (`libertai`), api base and model list are known without
//! models.dev: the models come from the LTAI_PRICING Aleph aggregate, merged
//! with the OpenAI-compatible `/v1/models` list the API actually serves, with
//! a 24h disk cache (`<cache>/ltai-pricing.json`) and an embedded snapshot
//! fallback, so the provider is never empty. Every leg degrades — IO errors
//! and fetch failures fall through to the next source, never fail the call.

pub mod auth;
pub mod login;

use std::collections::BTreeMap;
use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::catalog::{Cost, Modalities, Modality, Model, ModelLimit, Provider};
use serde::{Deserialize, Serialize};

/// Built-in provider id (wire identity: `libertai/<model>`).
pub const LIBERTAI_PROVIDER_ID: &str = "libertai";

/// Default OpenAI-compatible inference base URL.
pub const LIBERTAI_API_BASE: &str = "https://api.libertai.io/v1";

/// Default LTAI_PRICING aggregate URL (`LIBERTAI_MODEL_CATALOG_URL` override;
/// empty string disables both network legs, the aggregate and `/v1/models`).
pub const DEFAULT_MODEL_CATALOG_URL: &str = "https://api2.aleph.im/api/v0/aggregates/0x238224C744F4b90b4494516e074D2676ECfC6803.json?keys=LTAI_PRICING";

/// The aggregate alias the API publishes for coding agents
/// (`coding-model` → the current coding model). New sessions on the built-in
/// provider default to it, so the target can move without an alforria
/// release.
pub const DEFAULT_MODEL_ALIAS: &str = "coding-model";

/// Base ids that also get a `{id}-thinking` entry when the live `/v1/models`
/// list is unavailable (it normally reports those variants itself).
const THINKING_VARIANTS: [&str; 2] = ["glm-5.3", "glm-5.3-flash"];

/// Disk cache file name inside `Global.Path.cache`.
const CACHE_FILE: &str = "ltai-pricing.json";

/// Freshness window of the disk cache.
const CACHE_TTL_SECS: u64 = 24 * 60 * 60;

/// Field required by the catalog `Model` type; no upstream data carries it.
/// Must stay empty: a fabricated date flows into `/config/providers`, where
/// the web model picker applies its "hide models with a valid release date
/// that are not the newest of their family" heuristic — with one uniform
/// date every non-first model of a family gets hidden. An empty string is
/// not a parsable date, so the picker defaults to visible (matching TS,
/// where config-only providers carry no release date at all).
const RELEASE_DATE: &str = "";

// ---------------------------------------------------------------------------
// LTAI_PRICING wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregateModel {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hf_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pricing: Option<AggregatePricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capabilities: Option<AggregateCapabilities>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregatePricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<AggregatePricingText>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregatePricingText {
    price_per_million_input_tokens: f64,
    price_per_million_output_tokens: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    price_per_million_cached_input_tokens: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregateCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<AggregateCapabilitiesText>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregateCapabilitiesText {
    #[serde(default)]
    vision: bool,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    function_calling: bool,
}

/// The aggregate `LTAI_PRICING` value.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LtaiPricing {
    #[serde(default)]
    models: Vec<AggregateModel>,
    /// Aliases the API accepts: `from` is served by the model `to`.
    #[serde(default)]
    redirections: Vec<AggregateRedirection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregateRedirection {
    from: String,
    to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<String>,
}

/// Dated ids the API serves for a model the aggregate lists under its plain
/// name: `(dated id, aggregate id, display name)`.
///
/// The live `/v1/models` list normally reports these, so this only fills the
/// gap when that leg is unavailable (offline, or the embedded snapshot).
/// The aggregate is the catalog of record: when it lists the plain id its
/// numbers are used for the dated ids too; only when it lists neither does
/// the fallback below apply.
const DATED_VARIANTS: [(&str, &str, &str); 1] = [(
    "deepseek-v4.1-flash-1017",
    "deepseek-v4.1-flash",
    "DeepSeek V4.1 Flash (1017)",
)];

/// The context window of [`DATED_VARIANTS`] when the aggregate lists neither
/// id (the size `/v1/models` advertises).
const DATED_FALLBACK_CONTEXT: u32 = 1_048_576;

// ---------------------------------------------------------------------------
// OpenAI-compatible `/v1/models` wire types
// ---------------------------------------------------------------------------

/// The `{api}/models` document.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiModels {
    #[serde(default)]
    data: Vec<ApiModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiModel {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_length: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    architecture: Option<ApiArchitecture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supported_parameters: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pricing: Option<ApiPricing>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiArchitecture {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_modalities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_modalities: Option<Vec<String>>,
}

/// Per-token prices, as strings in the live document; numbers are tolerated.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_cache_read: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// conversion
// ---------------------------------------------------------------------------

fn catalog_model(entry: &AggregateModel) -> Option<Model> {
    let pricing = entry.pricing.as_ref().and_then(|p| p.text.as_ref());
    let capabilities = entry.capabilities.as_ref().and_then(|c| c.text.as_ref());
    if pricing.is_none() && capabilities.is_none() {
        return None;
    }
    let vision = capabilities.map(|c| c.vision).unwrap_or(false);
    let mut input = vec![Modality::Text];
    if vision {
        input.push(Modality::Image);
    }
    let family = if entry.id == "glm-5.3-flash" {
        Some("glm-flash".to_string())
    } else {
        None
    };
    Some(Model {
        id: entry.id.clone(),
        name: entry.name.clone(),
        family,
        release_date: RELEASE_DATE.to_string(),
        attachment: vision,
        reasoning: capabilities.map(|c| c.reasoning).unwrap_or(false),
        temperature: true,
        tool_call: capabilities.map(|c| c.function_calling).unwrap_or(false),
        reasoning_options: None,
        interleaved: None,
        cost: pricing.map(|p| Cost {
            input: p.price_per_million_input_tokens,
            output: p.price_per_million_output_tokens,
            cache_read: p.price_per_million_cached_input_tokens,
            cache_write: None,
            tiers: None,
            context_over_200k: None,
        }),
        limit: ModelLimit {
            context: capabilities
                .and_then(|c| c.context_window)
                .map(f64::from)
                .unwrap_or(0.0),
            input: None,
            output: 32768.0,
        },
        modalities: Some(Modalities {
            input,
            output: vec![Modality::Text],
        }),
        experimental: None,
        status: None,
        provider: None,
    })
}

/// The aggregate → catalog conversion: text models only, plus the thinking
/// variants served by the API but not listed in the aggregate.
fn models_from_pricing(pricing: &LtaiPricing) -> BTreeMap<String, Model> {
    let mut models = BTreeMap::new();
    for entry in &pricing.models {
        if let Some(model) = catalog_model(entry) {
            models.insert(model.id.clone(), model);
        }
    }
    for base in THINKING_VARIANTS {
        let Some(model) = models.get(base) else {
            continue;
        };
        let mut thinking = model.clone();
        thinking.id = format!("{base}-thinking");
        thinking.name = format!("{} (thinking)", model.name);
        thinking.reasoning = true;
        models.insert(thinking.id.clone(), thinking);
    }
    for (dated, base, name) in DATED_VARIANTS {
        let mut model = match (models.get(dated), models.get(base)) {
            (Some(listed), _) => listed.clone(),
            (None, Some(base)) => {
                let mut model = base.clone();
                model.name = name.to_string();
                model
            }
            (None, None) => {
                let mut model = fallback_model(dated, name, 0.25, 1.75);
                model.limit.context = f64::from(DATED_FALLBACK_CONTEXT);
                model
            }
        };
        model.id = dated.to_string();
        models
            .entry(dated.to_string())
            .or_insert_with(|| model.clone());
        let thinking_id = format!("{dated}-thinking");
        models.entry(thinking_id.clone()).or_insert_with(|| {
            let mut thinking = model;
            thinking.name = format!("{} (thinking)", thinking.name);
            thinking.reasoning = true;
            thinking.id = thinking_id;
            thinking
        });
    }
    add_redirections(&mut models, pricing);
    models
}

/// Aliases: accepted under their own id, with everything else (limits, cost,
/// capabilities) the target's. The prompt follows the target too: an alias id
/// says nothing about the model behind it. Idempotent — a listed model is
/// never replaced — so it runs again after the live model list is merged.
fn add_redirections(models: &mut BTreeMap<String, Model>, pricing: &LtaiPricing) {
    for redirection in &pricing.redirections {
        if redirection
            .category
            .as_deref()
            .is_some_and(|category| category != "text")
        {
            continue;
        }
        let Some(target) = models.get(&redirection.to) else {
            continue;
        };
        if models.contains_key(&redirection.from) {
            continue;
        }
        let mut alias = target.clone();
        alias.id = redirection.from.clone();
        alias.name = format!("{} ({})", redirection.from, target.name);
        models.insert(alias.id.clone(), alias);
        crate::session::system::set_family_hint(
            LIBERTAI_PROVIDER_ID,
            &redirection.from,
            Some(&redirection.to),
        );
    }
}

/// A `/v1/models` entry → catalog `Model`, for the text models the API serves
/// but the aggregate does not list (`-thinking`, `-tee`, models added since
/// the aggregate was last written). Non-text entries (images, embeddings,
/// audio, search) carry no `architecture` and are skipped.
fn api_model(entry: &ApiModel) -> Option<Model> {
    let architecture = entry.architecture.as_ref()?;
    let inputs = architecture.input_modalities.as_deref()?;
    let outputs = architecture.output_modalities.as_deref()?;
    if !inputs.iter().any(|modality| modality == "text")
        || !outputs.iter().any(|modality| modality == "text")
    {
        return None;
    }
    let vision = inputs.iter().any(|modality| modality == "image");
    let parameters = entry.supported_parameters.as_deref().unwrap_or_default();
    let supports = |name: &str| parameters.iter().any(|parameter| parameter == name);
    let unlisted = parameters.is_empty();
    let mut input = vec![Modality::Text];
    if vision {
        input.push(Modality::Image);
    }
    Some(Model {
        id: entry.id.clone(),
        name: entry
            .name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| entry.id.clone()),
        family: None,
        release_date: RELEASE_DATE.to_string(),
        attachment: vision,
        reasoning: supports("reasoning"),
        temperature: unlisted || supports("temperature"),
        tool_call: unlisted || supports("tools") || supports("tool_choice"),
        reasoning_options: None,
        interleaved: None,
        cost: entry.pricing.as_ref().map(|pricing| Cost {
            input: per_million(pricing.prompt.as_ref()).unwrap_or(0.0),
            output: per_million(pricing.completion.as_ref()).unwrap_or(0.0),
            cache_read: per_million(pricing.input_cache_read.as_ref()),
            cache_write: None,
            tiers: None,
            context_over_200k: None,
        }),
        limit: ModelLimit {
            context: entry.context_length.map(f64::from).unwrap_or(0.0),
            input: None,
            output: 32768.0,
        },
        modalities: Some(Modalities {
            input,
            output: vec![Modality::Text],
        }),
        experimental: None,
        status: None,
        provider: None,
    })
}

/// Merge the live list over the aggregate-derived catalog. Aggregate entries
/// (and their pricing/capability data) always win; only ids the aggregate
/// does not know are added.
fn merge_api_models(models: &mut BTreeMap<String, Model>, api: &[ApiModel]) {
    for entry in api {
        if models.contains_key(&entry.id) {
            continue;
        }
        if let Some(model) = api_model(entry) {
            models.insert(model.id.clone(), model);
        }
    }
}

/// Per-million cost from a `/v1/models` per-token price (`"0.00000015"`).
fn per_million(value: Option<&serde_json::Value>) -> Option<f64> {
    let value = value?;
    let amount = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        serde_json::Value::String(text) => text.parse::<f64>().ok()?,
        _ => return None,
    };
    Some(amount * 1_000_000.0)
}

fn fallback_model(id: &str, name: &str, input: f64, output: f64) -> Model {
    Model {
        id: id.to_string(),
        name: name.to_string(),
        family: None,
        release_date: RELEASE_DATE.to_string(),
        attachment: false,
        reasoning: true,
        temperature: true,
        tool_call: true,
        reasoning_options: None,
        interleaved: None,
        cost: Some(Cost {
            input,
            output,
            cache_read: None,
            cache_write: None,
            tiers: None,
            context_over_200k: None,
        }),
        limit: ModelLimit {
            context: 262144.0,
            input: None,
            output: 32768.0,
        },
        modalities: Some(Modalities {
            input: vec![Modality::Text],
            output: vec![Modality::Text],
        }),
        experimental: None,
        status: None,
        provider: None,
    }
}

/// The last-resort pair when every other source is unavailable — the
/// provider is never empty.
fn fallback_models() -> BTreeMap<String, Model> {
    BTreeMap::from([
        (
            "glm-5.3".to_string(),
            fallback_model("glm-5.3", "GLM-5.3", 1.4, 4.4),
        ),
        (
            "glm-5.3-flash".to_string(),
            fallback_model("glm-5.3-flash", "GLM-5.3-Flash", 0.15, 0.5),
        ),
    ])
}

// ---------------------------------------------------------------------------
// cache / fetch
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
struct CacheFile {
    fetched_at_unix: u64,
    /// The aggregate URL this cache was built from; a different source (or a
    /// cache from before this field existed) is stale even inside the TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    catalog: LtaiPricing,
    /// The live `/v1/models` list merged when the cache was written; `None`
    /// for a cache from before that leg existed, or when its fetch failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_models: Option<Vec<ApiModel>>,
}

impl CacheFile {
    fn models(&self) -> BTreeMap<String, Model> {
        let mut models = models_from_pricing(&self.catalog);
        if let Some(api) = &self.api_models {
            merge_api_models(&mut models, api);
            add_redirections(&mut models, &self.catalog);
        }
        models
    }
}

fn api_base() -> String {
    env::var("LIBERTAI_API_BASE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| LIBERTAI_API_BASE.to_string())
}

/// The OpenAI-compatible model list for the configured api base.
fn api_models_url() -> String {
    format!("{}/models", api_base().trim_end_matches('/'))
}

fn catalog_url() -> Option<String> {
    match env::var("LIBERTAI_MODEL_CATALOG_URL") {
        Ok(url) if url.is_empty() => None,
        Ok(url) => Some(url),
        Err(_) => Some(DEFAULT_MODEL_CATALOG_URL.to_string()),
    }
}

/// Where the built-in provider's model list comes from: the disk cache
/// directory and the aggregate URL. Both are explicit so that a server
/// context reads and writes the cache under the paths it was built over,
/// and a fixture reaches neither a file nor the network.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LibertaiCatalog {
    /// The directory holding `ltai-pricing.json`; `None` keeps no cache.
    pub cache: Option<std::path::PathBuf>,
    /// The LTAI_PRICING aggregate. `None` (see [`LibertaiCatalog::offline`])
    /// reads and writes nothing; the live `/v1/models` leg follows it.
    pub url: Option<String>,
}

impl LibertaiCatalog {
    /// The embedded snapshot only: no file, no network. The default for
    /// every context that is not a process entry point.
    pub fn offline() -> LibertaiCatalog {
        LibertaiCatalog {
            cache: None,
            url: None,
        }
    }

    /// The production source: `cache` plus the env-resolved aggregate URL
    /// (`LIBERTAI_MODEL_CATALOG_URL`; empty disables both network legs).
    pub fn from_env(cache: &std::path::Path) -> LibertaiCatalog {
        LibertaiCatalog {
            cache: Some(cache.to_path_buf()),
            url: catalog_url(),
        }
    }

    /// The built-in `libertai` catalog provider.
    pub fn provider(&self) -> Provider {
        Provider {
            api: Some(api_base()),
            name: "LibertAI".to_string(),
            env: vec!["LIBERTAI_API_KEY".to_string()],
            id: LIBERTAI_PROVIDER_ID.to_string(),
            npm: Some("@ai-sdk/openai-compatible".to_string()),
            models: self.resolve_models(),
        }
    }

    /// Merge the built-in provider into a provider map — only when absent,
    /// a models.dev or opencode.json entry is never clobbered.
    pub fn merge(&self, providers: &mut crate::catalog::Providers) {
        if !providers.contains_key(LIBERTAI_PROVIDER_ID) {
            providers.insert(LIBERTAI_PROVIDER_ID.to_string(), self.provider());
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_pricing(text: &str) -> Option<LtaiPricing> {
    let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
    if let Some(pricing) = value
        .get("data")
        .and_then(|data| data.get("LTAI_PRICING"))
        .cloned()
    {
        return serde_json::from_value(pricing).ok();
    }
    serde_json::from_value(value).ok()
}

fn parse_api_models(text: &str) -> Option<Vec<ApiModel>> {
    serde_json::from_str::<ApiModels>(text)
        .ok()
        .map(|models| models.data)
}

/// The embedded snapshot, parsed once per call (tests call this a lot; it is
/// a few kilobytes). Used when neither network leg nor the cache answers.
fn embedded_pricing() -> LtaiPricing {
    serde_json::from_str(include_str!("libertai/snapshot.json")).expect("embedded snapshot parses")
}

/// Cache write is best-effort (`0o600` under unix) — IO errors never fail
/// the caller.
fn write_cache(path: &std::path::Path, cache: &CacheFile) {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(text) = serde_json::to_string(cache) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[cfg(unix)]
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()));
    #[cfg(not(unix))]
    let result = std::fs::write(path, &text);
    let _ = result;
}

fn http_get(client: &reqwest::blocking::Client, url: &str) -> Option<String> {
    client
        .get(url)
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .ok()
}

/// Fetch whichever legs were asked for. The blocking client owns a tokio
/// runtime; building or dropping it inside an async worker panics, so the
/// whole fetch runs on a plain thread. `builtin_provider` is called from
/// async request handlers.
fn fetch_sources(
    pricing_url: Option<String>,
    models_url: Option<String>,
) -> (Option<LtaiPricing>, Option<Vec<ApiModel>>) {
    std::thread::spawn(move || {
        let Ok(client) = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
        else {
            return (None, None);
        };
        let pricing = pricing_url
            .and_then(|url| http_get(&client, &url))
            .and_then(|text| parse_pricing(&text));
        let api = models_url
            .and_then(|url| http_get(&client, &url))
            .and_then(|text| parse_api_models(&text));
        (pricing, api)
    })
    .join()
    .unwrap_or((None, None))
}

impl LibertaiCatalog {
    /// Fresh 24h cache → fetch (rewrites the cache) → stale cache → embedded
    /// snapshot → hardcoded fallback pair. Result memoized per source for
    /// the process so at most one fetch attempt happens per TTL window. The
    /// memo lock is held only for the read/write — never across the fetch —
    /// so concurrent callers race the fetch instead of serializing behind it
    /// (both compute the same answer; the disk cache write is idempotent).
    fn resolve_models(&self) -> BTreeMap<String, Model> {
        type Memo = std::collections::HashMap<LibertaiCatalog, (u64, BTreeMap<String, Model>)>;
        static MEMO: std::sync::Mutex<Option<Memo>> = std::sync::Mutex::new(None);
        let now = now_unix();
        if let Ok(memo) = MEMO.lock() {
            if let Some((fetched_at, models)) = memo.as_ref().and_then(|memo| memo.get(self)) {
                if now.saturating_sub(*fetched_at) < CACHE_TTL_SECS {
                    return models.clone();
                }
            }
        }
        let models = self.compute_models();
        if let Ok(mut memo) = MEMO.lock() {
            memo.get_or_insert_with(Default::default)
                .insert(self.clone(), (now, models.clone()));
        }
        models
    }

    fn compute_models(&self) -> BTreeMap<String, Model> {
        let path = self.cache.as_ref().map(|cache| cache.join(CACHE_FILE));
        let cached = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<CacheFile>(&text).ok());
        let now = now_unix();

        if let Some(cached) = &cached {
            if now.saturating_sub(cached.fetched_at_unix) < CACHE_TTL_SECS
                && cached.source == self.url
            {
                if cached.api_models.is_some() {
                    let models = cached.models();
                    if !models.is_empty() {
                        return models;
                    }
                } else if self.url.is_some() {
                    // An aggregate-only cache from before the live list was
                    // merged: fetch just that leg, keeping the aggregate.
                    let (_, api) = fetch_sources(None, Some(api_models_url()));
                    if let Some(api) = api {
                        let mut updated = cached.clone();
                        updated.api_models = Some(api);
                        if let Some(path) = &path {
                            write_cache(path, &updated);
                        }
                        let models = updated.models();
                        if !models.is_empty() {
                            return models;
                        }
                    }
                }
                let models = models_from_pricing(&cached.catalog);
                if !models.is_empty() {
                    return models;
                }
            }
        }

        if let Some(url) = self.url.clone() {
            let (pricing, api) = fetch_sources(Some(url), Some(api_models_url()));
            if let Some(pricing) = pricing {
                let api =
                    api.or_else(|| cached.as_ref().and_then(|cached| cached.api_models.clone()));
                let mut models = models_from_pricing(&pricing);
                if let Some(api) = &api {
                    merge_api_models(&mut models, api);
                    add_redirections(&mut models, &pricing);
                }
                if !models.is_empty() {
                    if let Some(path) = &path {
                        write_cache(
                            path,
                            &CacheFile {
                                fetched_at_unix: now,
                                source: self.url.clone(),
                                catalog: pricing,
                                api_models: api,
                            },
                        );
                    }
                    return models;
                }
            } else if let Some(api) = &api {
                // The aggregate failed but the live list answered: keep the
                // aggregate we already had and add the models only it lists.
                let (mut models, pricing) = match &cached {
                    Some(cached) => (cached.models(), cached.catalog.clone()),
                    None => {
                        let pricing = embedded_pricing();
                        let models = models_from_pricing(&pricing);
                        (models, pricing)
                    }
                };
                merge_api_models(&mut models, api);
                add_redirections(&mut models, &pricing);
                if !models.is_empty() {
                    return models;
                }
            }
        }

        if let Some(cached) = cached {
            let models = cached.models();
            if !models.is_empty() {
                return models;
            }
        }
        let models = models_from_pricing(&embedded_pricing());
        if models.is_empty() {
            fallback_models()
        } else {
            models
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offline_catalog_is_the_snapshot_and_a_cache_is_read_where_it_was_put() {
        let offline = LibertaiCatalog::offline().provider();
        assert_eq!(offline.models, models_from_pricing(&snapshot_pricing()));

        // A fresh cache under the given directory wins over the snapshot,
        // and with no URL nothing is fetched or rewritten.
        let cache = tempfile::tempdir().unwrap();
        let pricing: LtaiPricing = serde_json::from_value(serde_json::json!({
            "models": [{ "id": "only-in-cache", "name": "Cached",
                "pricing": { "text": { "price_per_million_input_tokens": 1.0, "price_per_million_output_tokens": 2.0 } },
                "capabilities": { "text": { "vision": false, "reasoning": false, "context_window": 1000, "function_calling": true } } }],
        }))
        .unwrap();
        write_cache(
            &cache.path().join(CACHE_FILE),
            &CacheFile {
                fetched_at_unix: now_unix(),
                source: None,
                catalog: pricing.clone(),
                api_models: None,
            },
        );
        let before = std::fs::read(cache.path().join(CACHE_FILE)).unwrap();
        let source = LibertaiCatalog {
            cache: Some(cache.path().to_path_buf()),
            url: None,
        };
        assert!(source.provider().models.contains_key("only-in-cache"));
        assert_eq!(
            std::fs::read(cache.path().join(CACHE_FILE)).unwrap(),
            before
        );
        // A stale cache with no URL is still preferred to the snapshot,
        // and stays untouched.
        let stale = tempfile::tempdir().unwrap();
        std::fs::write(
            stale.path().join(CACHE_FILE),
            serde_json::to_string(&CacheFile {
                fetched_at_unix: 1,
                source: None,
                catalog: pricing,
                api_models: None,
            })
            .unwrap(),
        )
        .unwrap();
        let source = LibertaiCatalog {
            cache: Some(stale.path().to_path_buf()),
            url: None,
        };
        assert!(source.provider().models.contains_key("only-in-cache"));
    }

    fn snapshot_pricing() -> LtaiPricing {
        serde_json::from_str(include_str!("libertai/snapshot.json")).unwrap()
    }

    #[test]
    fn redirections_become_aliases_that_take_after_their_target() {
        let pricing: LtaiPricing = serde_json::from_value(serde_json::json!({
            "models": [
                { "id": "qwen3.6-35b-a3b", "name": "Qwen 3.6 35B",
                  "pricing": { "text": { "price_per_million_input_tokens": 0.1, "price_per_million_output_tokens": 0.4 } },
                  "capabilities": { "text": { "vision": true, "reasoning": true, "context_window": 131072, "function_calling": true } } },
                { "id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash",
                  "pricing": { "text": { "price_per_million_input_tokens": 0.25, "price_per_million_output_tokens": 1.75 } },
                  "capabilities": { "text": { "vision": false, "reasoning": true, "context_window": 262144, "function_calling": true } } },
            ],
            "redirections": [
                { "from": "claw-flash", "to": "qwen3.6-35b-a3b", "type": "INTERNAL", "category": "text" },
                { "from": "claw-deep", "to": "deepseek-v4.1-flash" },
                { "from": "claw-image", "to": "qwen3.6-35b-a3b", "category": "image" },
                { "from": "claw-lost", "to": "no-such-model", "category": "text" },
                { "from": "deepseek-v4.1-flash", "to": "qwen3.6-35b-a3b", "category": "text" },
            ],
        }))
        .unwrap();
        let models = models_from_pricing(&pricing);
        let alias = &models["claw-flash"];
        let target = &models["qwen3.6-35b-a3b"];
        assert_eq!(alias.id, "claw-flash");
        assert_eq!(alias.name, "claw-flash (Qwen 3.6 35B)");
        assert_eq!(alias.limit, target.limit);
        assert_eq!(alias.cost, target.cost);
        assert_eq!(
            (alias.attachment, alias.reasoning, alias.tool_call),
            (target.attachment, target.reasoning, target.tool_call)
        );
        // Image gating (`session::media`) reads these two: an alias takes
        // images exactly when the model behind it does, whatever its name
        // suggests.
        assert_eq!(alias.modalities, target.modalities);
        assert!(alias.attachment, "claw-flash is served by a vision model");
        let deep = &models["claw-deep"];
        assert_eq!(deep.modalities, models["deepseek-v4.1-flash"].modalities);
        assert!(!deep.attachment, "claw-deep is served by a text-only model");
        assert!(
            !deep
                .modalities
                .as_ref()
                .is_some_and(|modalities| modalities.input.contains(&Modality::Image)),
            "{:?}",
            deep.modalities
        );
        assert!(!models.contains_key("claw-image") && !models.contains_key("claw-lost"));
        // A listed model is never replaced by an alias of the same name.
        assert_eq!(models["deepseek-v4.1-flash"].name, "DeepSeek V4.1 Flash");
        // The prompt follows the target: a DeepSeek alias gets the DeepSeek prompt.
        use crate::session::system::{prompt_for, provider_for, PromptFamily};
        assert_eq!(
            provider_for("claw-deep", "claw-deep", LIBERTAI_PROVIDER_ID),
            vec![prompt_for(PromptFamily::DeepSeek).to_string()]
        );
        assert_eq!(
            provider_for("claw-flash", "claw-flash", LIBERTAI_PROVIDER_ID),
            vec![prompt_for(PromptFamily::Default).to_string()]
        );
    }

    #[test]
    fn dated_deepseek_ids_follow_the_aggregate_and_fall_back_to_the_api_size() {
        // The aggregate lists the plain id: its numbers win.
        let listed: LtaiPricing = serde_json::from_value(serde_json::json!({
            "models": [
                { "id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash",
                  "pricing": { "text": { "price_per_million_input_tokens": 0.25, "price_per_million_output_tokens": 1.75 } },
                  "capabilities": { "text": { "vision": false, "reasoning": true, "context_window": 262144, "function_calling": true } } },
            ],
        }))
        .unwrap();
        let models = models_from_pricing(&listed);
        for id in [
            "deepseek-v4.1-flash-1017",
            "deepseek-v4.1-flash-1017-thinking",
        ] {
            assert_eq!(models[id].id, id);
            assert_eq!(models[id].limit.context, 262_144.0, "{id}");
            assert_eq!(models[id].cost, models["deepseek-v4.1-flash"].cost, "{id}");
        }
        assert!(models["deepseek-v4.1-flash-1017-thinking"].reasoning);
        // It lists neither: the size /v1/models advertises.
        let empty: LtaiPricing =
            serde_json::from_value(serde_json::json!({ "models": [] })).unwrap();
        let models = models_from_pricing(&empty);
        for id in [
            "deepseek-v4.1-flash-1017",
            "deepseek-v4.1-flash-1017-thinking",
        ] {
            assert_eq!(models[id].limit.context, 1_048_576.0, "{id}");
        }
        // The shipped snapshot carries them, and the aliases.
        let models = models_from_pricing(&snapshot_pricing());
        assert_eq!(
            models["deepseek-v4.1-flash-1017"].limit.context,
            1_048_576.0
        );
        assert!(models.contains_key("deepseek-v4.1-flash-1017-thinking"));
        assert_eq!(models["claw-flash"].limit, models["qwen3.6-35b-a3b"].limit);
        assert!(models.contains_key("claw-core") && models.contains_key("deep-claw"));
    }

    #[test]
    fn converts_snapshot_models() {
        let models = models_from_pricing(&snapshot_pricing());
        let glm = &models["glm-5.3"];
        assert_eq!(glm.name, "GLM-5.3");
        assert_eq!(glm.family, None);
        let cost = glm.cost.as_ref().unwrap();
        assert_eq!(cost.input, 1.4);
        assert_eq!(cost.output, 4.4);
        assert_eq!(cost.cache_read, Some(0.26));
        assert_eq!(glm.limit.context, 262144.0);
        assert_eq!(glm.limit.output, 32768.0);
        assert!(!glm.attachment);
        assert!(glm.reasoning);
        assert!(glm.tool_call);
        assert!(glm.temperature);

        let flash = &models["glm-5.3-flash"];
        assert_eq!(flash.family.as_deref(), Some("glm-flash"));
        assert!(flash.attachment);
        assert_eq!(
            flash.modalities.as_ref().unwrap().input,
            vec![Modality::Text, Modality::Image]
        );
    }

    #[test]
    fn excludes_non_text_models() {
        let models = models_from_pricing(&snapshot_pricing());
        assert!(!models.contains_key("z-image-turbo"));
        assert!(!models.contains_key("search/duckduckgo"));
        assert!(!models.contains_key("bge-m3"));
        assert!(!models.contains_key("kokoro-82m"));
    }

    fn api_list() -> Vec<ApiModel> {
        serde_json::from_value(serde_json::json!([
            {
                "id": "glm-5.3",
                "name": "GLM-5.3",
                "context_length": 1024,
                "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] },
                "supported_parameters": ["temperature", "tools"]
            },
            {
                "id": "qwen3.8-27b-tee",
                "name": "Qwen3.8-27B (TEE)",
                "context_length": 1000000,
                "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] },
                "supported_parameters": ["temperature", "tools"]
            },
            {
                "id": "qwen3.8-27b-tee-thinking",
                "name": "Qwen3.8-27B (TEE) (Thinking)",
                "context_length": 1000000,
                "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] },
                "supported_parameters": ["temperature", "tools", "reasoning"],
                "pricing": {
                    "prompt": "0.00000015",
                    "completion": "0.0000005",
                    "input_cache_read": "0.00000003"
                }
            },
            {
                "id": "glm-5.3-flash-thinking",
                "name": "GLM-5.3-Flash (Thinking)",
                "context_length": 524288,
                "architecture": { "input_modalities": ["text", "image"], "output_modalities": ["text"] },
                "supported_parameters": ["temperature", "tools", "reasoning"]
            },
            { "id": "z-image-turbo", "name": "Z-Image Turbo" },
            {
                "id": "bge-m3",
                "name": "BGE-M3",
                "architecture": { "input_modalities": ["text"], "output_modalities": ["embeddings"] }
            }
        ]))
        .unwrap()
    }

    #[test]
    fn the_live_model_list_fills_what_the_aggregate_does_not() {
        let mut models = models_from_pricing(&snapshot_pricing());
        assert!(!models.contains_key("qwen3.8-27b-tee-thinking"));
        merge_api_models(&mut models, &api_list());

        // A variant the aggregate does not list is added from `/v1/models`.
        let thinking = &models["qwen3.8-27b-tee-thinking"];
        assert_eq!(thinking.name, "Qwen3.8-27B (TEE) (Thinking)");
        assert_eq!(thinking.limit.context, 1_000_000.0);
        assert!(!thinking.attachment && thinking.reasoning);
        assert!(thinking.tool_call && thinking.temperature);
        let cost = thinking.cost.as_ref().unwrap();
        assert_eq!(cost.input, 0.15);
        assert_eq!(cost.output, 0.5);
        assert_eq!(cost.cache_read, Some(0.03));

        let flash = &models["glm-5.3-flash-thinking"];
        assert!(flash.attachment && flash.reasoning);
        assert_eq!(flash.limit.context, 524_288.0);

        // The aggregate wins for a model it lists (context, cost, name).
        assert_eq!(models["glm-5.3"].limit.context, 262_144.0);
        assert_eq!(models["glm-5.3"].name, "GLM-5.3");
        assert_eq!(models["qwen3.8-27b-tee"].limit.context, 1_000_000.0);
        assert_eq!(models["qwen3.8-27b-tee"].cost.as_ref().unwrap().input, 0.15);
        // Non-text entries are skipped.
        assert!(!models.contains_key("z-image-turbo"));
        assert!(!models.contains_key("bge-m3"));
    }

    #[test]
    fn the_coding_model_alias_follows_its_redirect_target() {
        let models = models_from_pricing(&snapshot_pricing());
        let alias = &models[DEFAULT_MODEL_ALIAS];
        let target = &models["deepseek-v4.1-flash-1017-thinking"];
        assert_eq!(alias.id, DEFAULT_MODEL_ALIAS);
        assert!(alias.name.starts_with("coding-model ("), "{}", alias.name);
        assert!(alias.name.contains(&target.name), "{}", alias.name);
        assert_eq!(alias.limit, target.limit);
        assert_eq!(alias.cost, target.cost);
        assert!(alias.reasoning && alias.attachment);
        // The prompt follows the target, not the alias name.
        use crate::session::system::{provider_for, PromptFamily};
        assert_eq!(
            provider_for(
                DEFAULT_MODEL_ALIAS,
                DEFAULT_MODEL_ALIAS,
                LIBERTAI_PROVIDER_ID
            ),
            provider_for(
                "deepseek-v4.1-flash-1017-thinking",
                "deepseek-v4.1-flash-1017-thinking",
                LIBERTAI_PROVIDER_ID
            )
        );
        assert_eq!(
            provider_for(
                DEFAULT_MODEL_ALIAS,
                DEFAULT_MODEL_ALIAS,
                LIBERTAI_PROVIDER_ID
            ),
            vec![crate::session::system::prompt_for(PromptFamily::DeepSeek).to_string()]
        );
    }

    #[test]
    fn a_cached_live_list_is_part_of_the_catalog() {
        let cache = CacheFile {
            fetched_at_unix: now_unix(),
            source: None,
            catalog: snapshot_pricing(),
            api_models: Some(api_list()),
        };
        let models = cache.models();
        assert!(models.contains_key("qwen3.8-27b-tee"));
        assert!(models.contains_key("qwen3.8-27b-tee-thinking"));
        // The cache round-trips through its on-disk shape.
        let text = serde_json::to_string(&cache).unwrap();
        let parsed: CacheFile = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.models(), models);
    }

    #[test]
    fn synthesizes_thinking_variants() {
        let models = models_from_pricing(&snapshot_pricing());
        let thinking = &models["glm-5.3-thinking"];
        assert_eq!(thinking.name, "GLM-5.3 (thinking)");
        assert_eq!(thinking.cost, models["glm-5.3"].cost);
        assert_eq!(thinking.limit, models["glm-5.3"].limit);
        let flash = &models["glm-5.3-flash-thinking"];
        assert_eq!(flash.name, "GLM-5.3-Flash (thinking)");
        assert_eq!(flash.cost, models["glm-5.3-flash"].cost);
        assert!(flash.reasoning);
        // The Qwen thinking variants are not synthesized — `/v1/models`
        // supplies them.
        assert!(!models.contains_key("qwen3.8-27b-thinking"));
    }

    /// No model may carry a parsable release date: the web model picker
    /// hides valid-dated models that are not the newest of their family, so
    /// a fabricated uniform date hides everything but one model per family.
    #[test]
    fn release_dates_stay_empty() {
        let mut models = models_from_pricing(&snapshot_pricing());
        merge_api_models(&mut models, &api_list());
        assert!(!models.is_empty());
        for model in models.values() {
            assert_eq!(model.release_date, "", "{}", model.id);
        }
        for model in fallback_models().values() {
            assert_eq!(model.release_date, "", "{}", model.id);
        }
    }
}
