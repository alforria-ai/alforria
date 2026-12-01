//! cli/cmd/providers.ts port — the `providers`/`auth` command family:
//! `list`, `login` (well-known URL + API-key flows) and `logout`.

use std::path::Path;

use alforria_core::catalog::Provider;
use alforria_core::catalog::Providers;
use alforria_core::custom_provider::{self, CustomModel, CustomProvider};
use alforria_core::{CatalogService, ConfigLoader, GlobalPaths, LoadParams};
use clap::ArgMatches;
use serde_json::{json, Value};

use crate::error::{core_error, CliError, TypedError};
use crate::ui::{style, Ui};

use alforria_server::state::{AuthStore, FileAuthStore};

// ---------------------------------------------------------------------------
// Prompt frame — @clack/prompts intro/outro/log lines. The exact clack frame
// glyphs are not part of the pinned TS source (node_modules aren't vendored);
// `┌`/`│`/`└` mirror the documented clack layout.
// ---------------------------------------------------------------------------

fn intro(ui: &mut Ui, message: &str) {
    ui.println(&format!("┌ {message}"));
}

fn outro(ui: &mut Ui, message: &str) {
    ui.println(&format!("└ {message}"));
}

fn log_info(ui: &mut Ui, message: &str) {
    ui.println(&format!("│ {message}"));
}

fn log_success(ui: &mut Ui, message: &str) {
    ui.println(&format!("│ {message}"));
}

fn log_warn(ui: &mut Ui, message: &str) {
    ui.println(&format!("│ {message}"));
}

fn log_error(ui: &mut Ui, message: &str) {
    ui.println(&format!("│ {message}"));
}

fn server_error(err: alforria_server::ServerError) -> TypedError {
    match err {
        alforria_server::ServerError::Core(core) => core_error(core),
        alforria_server::ServerError::Api(api) => {
            TypedError::Cli(CliError::new(format!("{api:?}")))
        }
    }
}

// ---------------------------------------------------------------------------
// Seams
// ---------------------------------------------------------------------------

/// Interactive prompt seam (`@clack/prompts`): `select` over (label, value)
/// pairs, free-form `text`, and `password`. Cancellation maps to
/// `UICancelledError`.
pub trait Prompter {
    fn select(&mut self, message: &str, options: &[(String, String)])
        -> Result<String, TypedError>;
    fn text(&mut self, message: &str) -> Result<String, TypedError>;
    fn password(&mut self, message: &str) -> Result<String, TypedError>;

    /// `prompts.confirm` — the default answers come from [`Prompter::text`]
    /// (`y`/`yes`/`true`/`1` are true).
    fn confirm(&mut self, message: &str) -> Result<bool, TypedError> {
        Ok(matches!(
            self.text(message)?.to_lowercase().as_str(),
            "y" | "yes" | "true" | "1"
        ))
    }
}

/// The interactive fallback: prompts go to stderr, answers come from stdin.
pub struct StdinPrompter;

fn read_line(message: &str) -> Result<String, TypedError> {
    eprintln!("{message}");
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        return Err(TypedError::UiCancelled);
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

impl Prompter for StdinPrompter {
    fn select(
        &mut self,
        message: &str,
        options: &[(String, String)],
    ) -> Result<String, TypedError> {
        loop {
            let line = read_line(message)?;
            for (label, value) in options {
                if line == *value || line.eq_ignore_ascii_case(label) {
                    return Ok(value.clone());
                }
            }
        }
    }

    fn text(&mut self, message: &str) -> Result<String, TypedError> {
        read_line(message)
    }

    fn password(&mut self, message: &str) -> Result<String, TypedError> {
        read_line(message)
    }
}

/// The `{url}/.well-known/alforria` document (`auth.command` + `auth.env`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WellKnownAuth {
    pub command: Vec<String>,
    pub env: String,
}

/// Seam for the well-known URL login flow: HTTP metadata fetch + the auth
/// command runner (TS `fetch` + `Process.spawn`).
pub trait WellKnown {
    fn fetch(&self, url: &str) -> Result<WellKnownAuth, String>;
    /// Runs the auth command (stdout piped, stderr inherited) and returns its
    /// exit status plus captured stdout (the token).
    fn run(&self, command: &[String]) -> Result<(i32, String), String>;
}

struct HttpWellKnown;

impl WellKnown for HttpWellKnown {
    fn fetch(&self, url: &str) -> Result<WellKnownAuth, String> {
        let url = format!("{url}/.well-known/alforria");
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| err.to_string())?
                        .block_on(async {
                            let body = reqwest::get(&url)
                                .await
                                .map_err(|err| err.to_string())?
                                .text()
                                .await
                                .map_err(|err| err.to_string())?;
                            let value: Value =
                                serde_json::from_str(&body).map_err(|err| err.to_string())?;
                            let auth = value
                                .get("auth")
                                .ok_or_else(|| "missing auth".to_string())?;
                            let command = auth
                                .get("command")
                                .and_then(Value::as_array)
                                .ok_or_else(|| "missing auth.command".to_string())?
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect();
                            let env = auth
                                .get("env")
                                .and_then(Value::as_str)
                                .ok_or_else(|| "missing auth.env".to_string())?
                                .to_string();
                            Ok(WellKnownAuth { command, env })
                        })
                })
                .join()
                .map_err(|_| "fetch panicked".to_string())?
        })
    }

    fn run(&self, command: &[String]) -> Result<(i32, String), String> {
        let Some((head, args)) = command.split_first() else {
            return Err("empty command".to_string());
        };
        // shell_env: not routed. `alforria providers login <url>` is typed by the
        // user at their own terminal; the command comes from that URL's
        // `.well-known/opencode` (upstream's well-known auth) and prints the token
        // the user asked to store. It runs with the user's environment, as it
        // does upstream — no agent and no project config is involved.
        let child = std::process::Command::new(head)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|err| err.to_string())?;
        let output = child.wait_with_output().map_err(|err| err.to_string())?;
        Ok((
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

/// The `providers login` flag surface (providers.ts:304-319). `--method` is
/// plugin-auth only (spec non-goal N5): accepted on the CLI surface, never
/// carried.
#[derive(Debug, Clone, Default)]
pub struct LoginArgs {
    pub url: Option<String>,
    pub provider: Option<String>,
}

impl LoginArgs {
    pub fn from_matches(matches: &ArgMatches) -> Self {
        LoginArgs {
            url: matches.get_one::<String>("url").cloned(),
            provider: matches.get_one::<String>("provider").cloned(),
        }
    }
}

/// Injected collaborators for the `login` handler.
pub struct LoginDeps<'a> {
    pub auth: &'a FileAuthStore,
    pub catalog: &'a CatalogService,
    /// The LibertAI account endpoints and session sidecar a sign-in uses.
    pub endpoints: alforria_core::libertai::auth::Endpoints,
    /// The source of the built-in LibertAI model list.
    pub libertai: alforria_core::libertai::LibertaiCatalog,
    pub wellknown: &'a mut dyn WellKnown,
    pub prompter: &'a mut dyn Prompter,
    pub disabled_providers: Vec<String>,
    pub enabled_providers: Option<Vec<String>>,
}

/// providers.ts:371-379 — the fixed provider selection priority.
pub fn priority(id: &str) -> usize {
    match id {
        "alforria" => 0,
        "libertai" => 1,
        "openai" => 2,
        "github-copilot" => 3,
        "google" => 4,
        "anthropic" => 5,
        "openrouter" => 6,
        "vercel" => 7,
        _ => 99,
    }
}

/// providers.ts:261 — `<home>/…` display paths render as `~/…`.
fn display_path(auth_path: &Path, home: &Path) -> String {
    let path = auth_path.to_string_lossy();
    let home = home.to_string_lossy();
    if let Some(rest) = path.strip_prefix(home.as_ref()) {
        return format!("~{rest}");
    }
    path.into_owned()
}

/// The provider entries the `--provider` flag / select prompt match against,
/// in the fixed priority order (providers.ts:361-379): `(name, id)` pairs.
fn ordered_providers(deps: &LoginDeps, catalog: &Providers) -> Vec<(String, String)> {
    let disabled: Vec<&str> = deps.disabled_providers.iter().map(String::as_str).collect();
    let enabled = deps.enabled_providers.as_ref();
    let mut providers: Vec<&Provider> = catalog
        .values()
        .filter(|p| {
            enabled.is_none_or(|enabled| enabled.iter().any(|id| id == &p.id))
                && !disabled.contains(&p.id.as_str())
        })
        .collect();
    providers.sort_by_key(|p| (priority(&p.id), p.name.clone()));
    providers
        .iter()
        .map(|p| (p.name.clone(), p.id.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// list (providers.ts:248-297)
// ---------------------------------------------------------------------------

pub fn list(
    ui: &mut Ui,
    auth: &FileAuthStore,
    catalog: &Providers,
    auth_file: &Path,
    home: &Path,
) -> Result<(), TypedError> {
    ui.empty();
    intro(
        ui,
        &format!(
            "Credentials {}{}{}",
            style::TEXT_DIM,
            display_path(auth_file, home),
            style::TEXT_NORMAL
        ),
    );
    let credentials = auth.all().map_err(server_error)?;
    for (key, info) in &credentials {
        let name = catalog
            .get(key)
            .map(|p| p.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| key.clone());
        let ty = info.get("type").and_then(Value::as_str).unwrap_or_default();
        log_info(
            ui,
            &format!("{name} {}{ty}{}", style::TEXT_DIM, style::TEXT_NORMAL),
        );
    }
    outro(ui, &format!("{} credentials", credentials.len()));

    let mut active_env_vars = Vec::new();
    for (provider_id, provider) in catalog {
        for env_var in &provider.env {
            if std::env::var(env_var).is_ok_and(|value| !value.is_empty()) {
                let name = if provider.name.is_empty() {
                    provider_id.clone()
                } else {
                    provider.name.clone()
                };
                active_env_vars.push((name, env_var.clone()));
            }
        }
    }
    if !active_env_vars.is_empty() {
        ui.empty();
        intro(ui, "Environment");
        for (provider, env_var) in &active_env_vars {
            log_info(ui, &format!("{provider} {}{env_var}", style::TEXT_DIM));
        }
        let plural = if active_env_vars.len() == 1 { "" } else { "s" };
        outro(
            ui,
            &format!("{} environment variable{plural}", active_env_vars.len()),
        );
    }
    Ok(())
}

/// The custom providers section of `providers list` (alforria extension):
/// nothing when there are none.
fn list_custom(ui: &mut Ui, customs: &[CustomProvider], file: &Path, home: &Path) {
    if customs.is_empty() {
        return;
    }
    ui.empty();
    intro(
        ui,
        &format!(
            "Custom providers {}{}{}",
            style::TEXT_DIM,
            display_path(file, home),
            style::TEXT_NORMAL
        ),
    );
    for provider in customs {
        let count = provider.models.len();
        let plural = if count == 1 { "" } else { "s" };
        log_info(
            ui,
            &format!(
                "{} {}{} · {} · {count} model{plural}{}",
                provider.name,
                style::TEXT_DIM,
                provider.id,
                provider.base_url,
                style::TEXT_NORMAL
            ),
        );
    }
    let plural = if customs.len() == 1 { "" } else { "s" };
    outro(ui, &format!("{} custom provider{plural}", customs.len()));
}

// ---------------------------------------------------------------------------
// login (providers.ts:299-489)
// ---------------------------------------------------------------------------

fn prompt_provider_id(prompter: &mut dyn Prompter) -> Result<String, TypedError> {
    loop {
        let value = prompter.text("Enter provider id")?;
        if value
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == '-')
            && !value.is_empty()
        {
            return Ok(value.strip_prefix("@ai-sdk/").unwrap_or(&value).to_string());
        }
    }
}

/// The "other" entry degrades to the plain API-key store path (spec STOP:
/// plugin providers are non-goal N5).
fn login_api_key_flow(ui: &mut Ui, deps: &mut LoginDeps, provider: &str) -> Result<(), TypedError> {
    if provider == "amazon-bedrock" {
        log_info(
            ui,
            "Amazon Bedrock authentication priority:\n  1. Bearer token (AWS_BEARER_TOKEN_BEDROCK or /connect)\n  2. AWS credential chain (profile, access keys, IAM roles, EKS IRSA)\n\nConfigure via opencode.json options (profile, region, endpoint) or\nAWS environment variables (AWS_PROFILE, AWS_REGION, AWS_ACCESS_KEY_ID, AWS_WEB_IDENTITY_TOKEN_FILE).",
        );
    }
    if provider == "alforria" {
        log_info(ui, "Create an api key at https://opencode.ai/auth");
    }
    if provider == "libertai" {
        log_info(ui, "Create an API key at https://console.libertai.io");
    }
    if provider == "vercel" {
        log_info(
            ui,
            "You can create an api key at https://vercel.link/ai-gateway-token",
        );
    }
    if provider == "cloudflare" || provider == "cloudflare-ai-gateway" {
        log_info(
            ui,
            "Cloudflare AI Gateway can be configured with CLOUDFLARE_GATEWAY_ID, CLOUDFLARE_ACCOUNT_ID, and CLOUDFLARE_API_TOKEN environment variables. Read more: https://opencode.ai/docs/providers/#cloudflare-ai-gateway",
        );
    }
    let api_key = deps.prompter.password("Enter your API key")?;
    deps.auth
        .set(provider, json!({"type": "api", "key": api_key}))
        .map_err(server_error)?;
    outro(ui, "Done");
    Ok(())
}

/// `libertai` browser-SSO: PKCE + loopback against console.libertai.io,
/// key minted against the account API, stored like any API key. Falls back
/// to the manual API-key flow when SSO fails — unless the stdin race was
/// armed (its orphaned reader would eat the fallback prompt's first line,
/// so the user gets a re-run hint instead).
fn login_libertai_flow(ui: &mut Ui, deps: &mut LoginDeps) -> Result<(), TypedError> {
    let result = login_libertai_sso(ui, deps);
    let (error, stdin_armed) = match result {
        Ok(()) => return Ok(()),
        Err((err, stdin_armed)) => (err, stdin_armed),
    };
    if stdin_armed {
        log_warn(
            ui,
            &format!(
                "Browser sign-in failed: {error:?}.\nRun `alforria auth login -p libertai` to retry, or log in with an API key.",
            ),
        );
        return Err(TypedError::Cli(CliError::new("browser sign-in failed")));
    }
    log_warn(
        ui,
        &format!("Browser sign-in failed: {error:?}. Falling back to API key."),
    );
    login_api_key_flow(ui, deps, "libertai")
}

fn login_libertai_sso(ui: &mut Ui, deps: &mut LoginDeps) -> Result<(), (TypedError, bool)> {
    use alforria_core::libertai::auth;

    let pkce = auth::Pkce::generate();
    let server = auth::CallbackServer::bind().map_err(|err| (cli_error(err.to_string()), false))?;
    let redirect_uri = server.redirect_uri();
    let url = deps
        .endpoints
        .authorize_url(&pkce, "Alforria", &redirect_uri);
    log_info(ui, "Opening your browser to sign in…");
    log_info(ui, &format!("If it doesn't open, visit:\n  {url}"));
    auth::open_browser(&url);

    let (code, returned_state, stdin_armed) = collect_libertai_code(ui, server, pkce.state.clone())
        .map_err(|err| (cli_error(err), true))?;
    // The loopback leg always carries `state` and a mismatch aborts; a
    // bare pasted code carries none, and the PKCE verifier alone guards
    // the exchange.
    if returned_state
        .as_deref()
        .is_some_and(|state| state != pkce.state)
    {
        return Err((
            cli_error("login state mismatch — aborting (possible interference)"),
            stdin_armed,
        ));
    }

    let created = deps
        .endpoints
        .complete_login(&code, &pkce.verifier)
        .map_err(|err| (cli_error(err), stdin_armed))?;

    deps.auth
        .set("libertai", json!({"type": "api", "key": created.full_key}))
        .map_err(|err| (server_error(err), stdin_armed))?;
    log_info(
        ui,
        &format!("Logged in. Key: {}", mask_key(&created.full_key)),
    );
    if let Some(expires_at) = &created.expires_at {
        let date = expires_at.split('T').next().unwrap_or(expires_at);
        log_info(ui, &format!("Key expires {date}"));
    }
    Ok(())
}

/// Race the loopback callback against a code pasted by hand (the
/// remote-browser fallback). Whichever source produces input first wins.
/// Returns `(code, state?, stdin_armed)` — the reader thread outlives this
/// call whenever the callback wins, which is why callers must not prompt
/// for more stdin after it.
fn collect_libertai_code(
    ui: &mut Ui,
    server: alforria_core::libertai::auth::CallbackServer,
    state: String,
) -> Result<(String, Option<String>, bool), String> {
    enum Msg {
        Callback(Result<alforria_core::libertai::auth::Callback, String>),
        Manual(String),
    }
    let (tx, rx) = std::sync::mpsc::channel();

    let tx_callback = tx.clone();
    std::thread::spawn(move || {
        let _ = tx_callback.send(Msg::Callback(
            server.wait(alforria_core::libertai::auth::CALLBACK_TIMEOUT, &state),
        ));
    });

    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin());
    if interactive {
        ui.empty();
        log_info(
            ui,
            "If your browser is on a different machine it can't reach this terminal's\n\
             local callback. Sign in there, then paste the code from the address bar\n\
             (the value after `code=`, or the whole redirect URL).",
        );
        std::thread::spawn(move || {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(Msg::Manual(line));
            }
        });
    } else {
        drop(tx);
    }

    match rx.recv_timeout(alforria_core::libertai::auth::CALLBACK_TIMEOUT) {
        Ok(Msg::Callback(result)) => {
            result.map(|callback| (callback.code, Some(callback.state), interactive))
        }
        Ok(Msg::Manual(line)) => {
            alforria_core::libertai::auth::parse_manual_code(&line)
                .map(|(code, state)| (code, state, interactive))
        }
        .ok_or_else(|| "could not find a login code in the pasted text".to_string()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("timed out waiting for sign-in".to_string())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("sign-in aborted before a code was received".to_string())
        }
    }
}

fn mask_key(key: &str) -> String {
    if key.len() <= 8 {
        return "*".repeat(key.chars().count());
    }
    // Guard byte-slices on non-ASCII keys (char boundaries, 4+4 max).
    let head = key.char_indices().nth(4).map(|(i, _)| i).unwrap_or(0);
    let tail = key
        .char_indices()
        .rev()
        .nth(3)
        .map(|(i, _)| i)
        .unwrap_or(key.len());
    if tail <= head {
        return "*".repeat(key.chars().count());
    }
    format!("{}****{}", &key[..head], &key[tail..])
}

fn cli_error(message: impl Into<String>) -> TypedError {
    TypedError::Cli(CliError::new(message.into()))
}

fn login_url(ui: &mut Ui, deps: &mut LoginDeps, raw_url: &str) -> Result<(), TypedError> {
    let url = raw_url.trim_end_matches('/').to_string();
    let wellknown = deps.wellknown.fetch(&url).map_err(|err| {
        TypedError::Cli(CliError::new(format!(
            "Failed to load auth provider metadata from {url}: {err}"
        )))
    })?;
    log_info(ui, &format!("Running `{}`", wellknown.command.join(" ")));
    match deps.wellknown.run(&wellknown.command) {
        Err(err) => Err(TypedError::Cli(CliError::new(format!(
            "Failed to run auth provider command: {err}"
        )))),
        Ok((0, token)) => {
            deps.auth
                .set(
                    &url,
                    json!({
                        "type": "wellknown",
                        "key": wellknown.env,
                        "token": token.trim(),
                    }),
                )
                .map_err(server_error)?;
            log_success(ui, &format!("Logged into {url}"));
            outro(ui, "Done");
            Ok(())
        }
        Ok(_) => {
            log_error(ui, "Failed");
            outro(ui, "Done");
            Ok(())
        }
    }
}

fn login_provider(ui: &mut Ui, deps: &mut LoginDeps, args: &LoginArgs) -> Result<(), TypedError> {
    // `Effect.ignore(modelsDev.refresh(true))` — refresh errors are swallowed.
    deps.catalog.refresh(true);
    let mut catalog = deps.catalog.get().map_err(core_error)?;
    deps.libertai.merge(&mut catalog);
    let providers = ordered_providers(deps, &catalog);
    let provider = match &args.provider {
        Some(input) => {
            let matched = providers.iter().find(|(_, id)| id == input).or_else(|| {
                providers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(input))
            });
            match matched {
                Some((_, id)) => id.clone(),
                None => {
                    return Err(TypedError::Cli(CliError::new(format!(
                        "Unknown provider \"{input}\""
                    ))))
                }
            }
        }
        None => {
            let mut options = providers;
            options.push(("Other".to_string(), "other".to_string()));
            let value = deps.prompter.select("Select provider", &options)?;
            if value == "other" {
                let id = prompt_provider_id(deps.prompter)?;
                log_warn(
                    ui,
                    &format!("This only stores a credential for {id}. To add an OpenAI-compatible endpoint (a local server, a gateway), run `alforria providers add {id}` instead."),
                );
                id
            } else {
                value
            }
        }
    };
    if provider == "libertai" {
        login_libertai_flow(ui, deps)
    } else {
        login_api_key_flow(ui, deps, &provider)
    }
}

pub fn login(ui: &mut Ui, args: &LoginArgs, deps: &mut LoginDeps) -> Result<(), TypedError> {
    ui.empty();
    intro(ui, "Add credential");
    if let Some(url) = args.url.as_deref() {
        login_url(ui, deps, url)
    } else {
        login_provider(ui, deps, args)
    }
}

// ---------------------------------------------------------------------------
// logout (providers.ts:491-534)
// ---------------------------------------------------------------------------

pub fn logout(
    ui: &mut Ui,
    auth: &FileAuthStore,
    catalog: &CatalogService,
    prompter: &mut dyn Prompter,
    libertai: &alforria_core::libertai::auth::Endpoints,
    arg: Option<&str>,
) -> Result<(), TypedError> {
    ui.empty();
    let credentials = auth.all().map_err(server_error)?;
    intro(ui, "Remove credential");
    if credentials.is_empty() {
        log_error(ui, "No credentials found");
        return Ok(());
    }
    let database = catalog.get().map_err(core_error)?;
    let provider = match arg {
        Some(input) => credentials
            .keys()
            .find(|key| {
                key.as_str() == input
                    || database
                        .get(key.as_str())
                        .is_some_and(|p| p.name.eq_ignore_ascii_case(input))
            })
            .cloned(),
        None => {
            let options: Vec<(String, String)> = credentials
                .iter()
                .map(|(key, info)| {
                    let name = database
                        .get(key)
                        .map(|p| p.name.clone())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| key.clone());
                    let ty = info.get("type").and_then(Value::as_str).unwrap_or_default();
                    (format!("{name}{} ({ty})", style::TEXT_DIM), key.clone())
                })
                .collect();
            Some(prompter.select("Select provider", &options)?)
        }
    };
    let Some(provider) = provider else {
        return Err(TypedError::Cli(CliError::new(format!(
            "Unknown configured provider \"{}\"",
            arg.unwrap_or_default()
        ))));
    };
    if provider == "libertai" {
        libertai.logout();
    }
    auth.remove(&provider).map_err(server_error)?;
    outro(ui, "Logout successful");
    Ok(())
}

// ---------------------------------------------------------------------------
// add / remove — custom providers (alforria extension; no TS counterpart).
// The entry is `alforria_core::custom_provider`'s, the one the web settings
// and the TUI write through the server.
// ---------------------------------------------------------------------------

/// The `providers add` flag surface.
#[derive(Debug, Clone, Default)]
pub struct AddArgs {
    pub id: Option<String>,
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// `--model a,b --model c` → `[a, b, c]`.
    pub models: Vec<String>,
}

impl AddArgs {
    pub fn from_matches(matches: &ArgMatches) -> Self {
        AddArgs {
            id: matches.get_one::<String>("id").cloned(),
            name: matches.get_one::<String>("name").cloned(),
            base_url: matches.get_one::<String>("base-url").cloned(),
            api_key: matches.get_one::<String>("api-key").cloned(),
            models: split_models(
                matches
                    .get_many::<String>("model")
                    .into_iter()
                    .flatten()
                    .map(String::as_str),
            ),
        }
    }
}

fn split_models<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in values.flat_map(|value| value.split(',')).map(str::trim) {
        if !id.is_empty() && !out.iter().any(|known| known == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// `{base_url}/models` → the models listed there (`custom_provider::discover_models`).
pub type Discover<'a> = &'a dyn Fn(&str, Option<&str>) -> Result<Vec<CustomModel>, String>;

/// Injected collaborators for `add` and `remove`.
pub struct CustomDeps<'a> {
    pub auth: &'a FileAuthStore,
    /// Whether the catalog (models.dev, LibertAI) already has an id.
    pub builtin: &'a dyn Fn(&str) -> bool,
    /// The global config directory (`GlobalPaths::config`).
    pub config_dir: &'a Path,
    pub prompter: &'a mut dyn Prompter,
    /// Stdin is a terminal: ask for what the flags leave out.
    pub interactive: bool,
    pub discover: Discover<'a>,
}

fn stored_api_key(auth: &FileAuthStore, id: &str) -> Option<String> {
    let all = auth.all().ok()?;
    let info = all.get(id)?;
    (info["type"] == "api")
        .then(|| info["key"].as_str().map(String::from))
        .flatten()
}

fn listed(ids: &[String], limit: usize) -> String {
    let shown = ids
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > limit {
        format!("{shown} and {} more", ids.len() - limit)
    } else {
        shown
    }
}

pub fn add(ui: &mut Ui, args: &AddArgs, deps: &mut CustomDeps) -> Result<(), TypedError> {
    ui.empty();
    intro(ui, "Add custom provider");
    let builtin_hint = |id: &str| {
        format!("{id} is already a catalog provider: connect it with `alforria providers login -p {id}`, or pick another id")
    };
    let prompted_id = args.id.is_none();
    let id = match &args.id {
        Some(id) => {
            custom_provider::check_id(id).map_err(cli_error)?;
            id.clone()
        }
        None if deps.interactive => loop {
            let id = deps
                .prompter
                .text("Provider id (lowercase, e.g. ollama or my-gateway)")?
                .trim()
                .to_string();
            if let Err(message) = custom_provider::check_id(&id) {
                log_warn(ui, &message);
            } else if (deps.builtin)(&id) {
                log_warn(ui, &builtin_hint(&id));
            } else {
                break id;
            }
        },
        None => {
            return Err(cli_error(
                "A provider id is required: alforria providers add <id> --base-url <url>",
            ))
        }
    };
    if (deps.builtin)(&id) {
        return Err(cli_error(builtin_hint(&id)));
    }
    let file = custom_provider::global_config_file(deps.config_dir);
    let config = custom_provider::read_config(&file).map_err(core_error)?;
    let existing = config["provider"].get(&id);
    let current = existing.and_then(|entry| CustomProvider::from_entry(&id, entry));
    if current.is_some() {
        log_info(ui, &format!("Editing {id}"));
    }

    let name = match &args.name {
        Some(name) => name.trim().to_string(),
        None if prompted_id && deps.interactive => deps
            .prompter
            .text(&format!(
                "Display name (empty: {})",
                current.as_ref().map(|c| c.name.as_str()).unwrap_or(&id)
            ))?
            .trim()
            .to_string(),
        None => String::new(),
    };
    let name = Some(name)
        .filter(|name| !name.is_empty())
        .or_else(|| current.as_ref().map(|c| c.name.clone()))
        .unwrap_or_else(|| id.clone());

    let base_url = match &args.base_url {
        Some(url) => custom_provider::normalize_base_url(url).map_err(cli_error)?,
        None if deps.interactive => loop {
            let hint = match &current {
                Some(current) => format!("Base URL (empty: {})", current.base_url),
                None => "Base URL (OpenAI-compatible, e.g. http://localhost:11434/v1)".to_string(),
            };
            let input = deps.prompter.text(&hint)?;
            let input = match (&current, input.trim().is_empty()) {
                (Some(current), true) => current.base_url.clone(),
                _ => input,
            };
            match custom_provider::normalize_base_url(&input) {
                Ok(url) => break url,
                Err(message) => log_warn(ui, &message),
            }
        },
        None => match &current {
            Some(current) => current.base_url.clone(),
            None => return Err(cli_error("A base URL is required: --base-url <url>")),
        },
    };

    let stored = stored_api_key(deps.auth, &id);
    let api_key = match &args.api_key {
        Some(key) => Some(key.trim().to_string()),
        None if deps.interactive => Some(
            deps.prompter
                .password(if stored.is_some() {
                    "API key (empty: keep the stored one)"
                } else {
                    "API key (empty: none)"
                })?
                .trim()
                .to_string(),
        ),
        None => None,
    }
    .filter(|key| !key.is_empty());

    let models: Vec<CustomModel> = if !args.models.is_empty() {
        args.models.iter().map(CustomModel::new).collect()
    } else {
        log_info(ui, &format!("Listing models at {base_url}/models"));
        // The stored key goes only to the server it was saved for.
        let lent = current
            .as_ref()
            .filter(|current| custom_provider::same_origin(&current.base_url, &base_url))
            .and(stored);
        let key = api_key.clone().or(lent);
        match (deps.discover)(&base_url, key.as_deref()) {
            Ok(models) => models,
            Err(message) if deps.interactive => {
                log_warn(ui, &message);
                loop {
                    let ids = split_models(std::iter::once(
                        deps.prompter.text("Model ids, comma-separated")?.as_str(),
                    ));
                    if !ids.is_empty() {
                        break ids.into_iter().map(CustomModel::new).collect();
                    }
                }
            }
            Err(message) => {
                return Err(cli_error(format!(
                    "{message}. Name the models with --model <id>."
                )))
            }
        }
    };
    let provider = CustomProvider {
        id: id.clone(),
        name: name.clone(),
        base_url: base_url.clone(),
        models,
    };
    custom_provider::write_patch(&file, &provider.patch(existing)).map_err(core_error)?;
    if let Some(key) = api_key {
        deps.auth
            .set(&id, json!({"type": "api", "key": key}))
            .map_err(server_error)?;
        log_success(ui, &format!("API key stored ({})", mask_key(&key)));
    }
    let ids: Vec<String> = provider
        .models
        .iter()
        .map(|model| format!("{id}/{}", model.id))
        .collect();
    log_success(ui, &format!("Models: {}", listed(&ids, 8)));
    log_info(
        ui,
        &format!(
            "Config {}{}{}",
            style::TEXT_DIM,
            file.display(),
            style::TEXT_NORMAL
        ),
    );
    let verb = if current.is_some() {
        "Updated"
    } else {
        "Added"
    };
    let plural = if ids.len() == 1 { "" } else { "s" };
    outro(
        ui,
        &format!("{verb} {name} with {} model{plural}", ids.len()),
    );
    Ok(())
}

pub fn remove(ui: &mut Ui, arg: Option<&str>, deps: &mut CustomDeps) -> Result<(), TypedError> {
    ui.empty();
    intro(ui, "Remove custom provider");
    let file = custom_provider::global_config_file(deps.config_dir);
    let config = custom_provider::read_config(&file).map_err(core_error)?;
    let customs = custom_provider::list(&config, deps.builtin);
    if customs.is_empty() {
        log_error(ui, "No custom providers");
        return Ok(());
    }
    let id = match arg {
        Some(id) => id.to_string(),
        None if deps.interactive => {
            let options: Vec<(String, String)> = customs
                .iter()
                .map(|p| {
                    (
                        format!("{}{} {}", p.name, style::TEXT_DIM, p.id),
                        p.id.clone(),
                    )
                })
                .collect();
            deps.prompter.select("Select provider", &options)?
        }
        None => {
            return Err(cli_error(
                "Name the provider: alforria providers remove <id>",
            ))
        }
    };
    let Some(provider) = customs.iter().find(|p| p.id == id) else {
        return Err(cli_error(format!("No custom provider \"{id}\"")));
    };
    custom_provider::write_patch(&file, &custom_provider::removal_patch(&config, &id))
        .map_err(core_error)?;
    if deps.auth.has(&id) {
        deps.auth.remove(&id).map_err(server_error)?;
        log_info(ui, "Stored API key removed");
    }
    outro(ui, &format!("Removed {}", provider.name));
    Ok(())
}

// ---------------------------------------------------------------------------
// Command entry
// ---------------------------------------------------------------------------

/// `instance: (args) => !args.url` — the provider form bootstraps the project
/// config; the URL form must not (a stale token would crash the bootstrap).
fn config_provider_filters(
    args: &LoginArgs,
) -> Result<(Vec<String>, Option<Vec<String>>), TypedError> {
    if args.url.is_some() {
        return Ok((Vec::new(), None));
    }
    let directory = std::env::current_dir().map_err(|err| TypedError::Unknown {
        raw: err.to_string(),
    })?;
    let (config, _) = ConfigLoader::new()
        // The CLI entry point: the process's own directories.
        .load(&LoadParams::new(directory, GlobalPaths::from_env()))
        .map_err(core_error)?;
    Ok((
        config.disabled_providers.clone().unwrap_or_default(),
        config.enabled_providers.clone(),
    ))
}

pub fn run(matches: &ArgMatches, ui: &mut Ui) -> Result<(), TypedError> {
    // `alforria auth …` entry point: the process's own directories, handed
    // to everything below.
    let paths = GlobalPaths::from_env();
    let endpoints = alforria_core::libertai::auth::Endpoints::from_env_in(&paths);
    let auth = FileAuthStore::new(paths.data.join("auth.json"));
    let catalog = crate::catalog::catalog_service_in(&paths);
    let libertai = alforria_core::libertai::LibertaiCatalog::from_env(&paths.cache);
    match matches.subcommand_name() {
        Some("list") => {
            let mut providers = catalog.get().map_err(core_error)?;
            libertai.merge(&mut providers);
            list(
                ui,
                &auth,
                &providers,
                &paths.data.join("auth.json"),
                &paths.home,
            )?;
            let file = custom_provider::global_config_file(&paths.config);
            // A config that does not parse is the loader's to report.
            let config = custom_provider::read_config(&file).unwrap_or_default();
            let customs = custom_provider::list(&config, |id| providers.contains_key(id));
            list_custom(ui, &customs, &file, &paths.home);
            Ok(())
        }
        Some(sub @ ("add" | "remove")) => {
            let sub_matches = matches.subcommand_matches(sub).expect("subcommand");
            let mut providers = catalog.get().map_err(core_error)?;
            libertai.merge(&mut providers);
            let builtin = |id: &str| providers.contains_key(id);
            let discover =
                |url: &str, key: Option<&str>| custom_provider::discover_models(url, key);
            let mut prompter = StdinPrompter;
            let mut deps = CustomDeps {
                auth: &auth,
                builtin: &builtin,
                config_dir: &paths.config,
                prompter: &mut prompter,
                interactive: std::io::IsTerminal::is_terminal(&std::io::stdin()),
                discover: &discover,
            };
            if sub == "add" {
                add(ui, &AddArgs::from_matches(sub_matches), &mut deps)
            } else {
                let id = sub_matches.get_one::<String>("provider").cloned();
                remove(ui, id.as_deref(), &mut deps)
            }
        }
        Some("login") => {
            let args = LoginArgs::from_matches(matches.subcommand_matches("login").expect("login"));
            let (disabled_providers, enabled_providers) = config_provider_filters(&args)?;
            let mut wellknown: Box<dyn WellKnown> = Box::new(HttpWellKnown);
            let mut prompter: Box<dyn Prompter> = Box::new(StdinPrompter);
            let mut deps = LoginDeps {
                auth: &auth,
                catalog: &catalog,
                endpoints: endpoints.clone(),
                libertai,
                wellknown: &mut *wellknown,
                prompter: &mut *prompter,
                disabled_providers,
                enabled_providers,
            };
            login(ui, &args, &mut deps)
        }
        Some("logout") => {
            let logout_matches = matches.subcommand_matches("logout").expect("logout");
            let arg = logout_matches.get_one::<String>("provider").cloned();
            let mut prompter: Box<dyn Prompter> = Box::new(StdinPrompter);
            logout(
                ui,
                &auth,
                &catalog,
                &mut *prompter,
                &endpoints,
                arg.as_deref(),
            )
        }
        _ => unreachable!("providers requires a subcommand"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // ------------------------------------------------------------------
    // Fakes
    // ------------------------------------------------------------------

    struct ScriptPrompter {
        select_result: String,
        text_result: String,
        password_result: String,
        selects: AtomicUsize,
    }

    impl ScriptPrompter {
        fn new(select: &str, text: &str, password: &str) -> Self {
            ScriptPrompter {
                select_result: select.to_string(),
                text_result: text.to_string(),
                password_result: password.to_string(),
                selects: AtomicUsize::new(0),
            }
        }
    }

    impl Prompter for ScriptPrompter {
        fn select(
            &mut self,
            _message: &str,
            _options: &[(String, String)],
        ) -> Result<String, TypedError> {
            self.selects.fetch_add(1, Ordering::SeqCst);
            Ok(self.select_result.clone())
        }

        fn text(&mut self, _message: &str) -> Result<String, TypedError> {
            Ok(self.text_result.clone())
        }

        fn password(&mut self, _message: &str) -> Result<String, TypedError> {
            Ok(self.password_result.clone())
        }
    }

    struct ScriptWellKnown {
        fetch_result: Result<WellKnownAuth, String>,
        run_result: (i32, String),
        fetched: Mutex<Vec<String>>,
        commands: Mutex<Vec<Vec<String>>>,
    }

    impl ScriptWellKnown {
        fn ok(command: Vec<&str>, env: &str, token: &str) -> Self {
            ScriptWellKnown {
                fetch_result: Ok(WellKnownAuth {
                    command: command.iter().map(|s| s.to_string()).collect(),
                    env: env.to_string(),
                }),
                run_result: (0, token.to_string()),
                fetched: Mutex::new(Vec::new()),
                commands: Mutex::new(Vec::new()),
            }
        }

        fn fail_run() -> Self {
            ScriptWellKnown {
                fetch_result: Ok(WellKnownAuth {
                    command: vec!["alforria".to_string(), "auth".to_string()],
                    env: "MY_TOKEN".to_string(),
                }),
                run_result: (1, String::new()),
                fetched: Mutex::new(Vec::new()),
                commands: Mutex::new(Vec::new()),
            }
        }

        fn fail_fetch() -> Self {
            ScriptWellKnown {
                fetch_result: Err("fetch failed".to_string()),
                run_result: (0, String::new()),
                fetched: Mutex::new(Vec::new()),
                commands: Mutex::new(Vec::new()),
            }
        }
    }

    impl WellKnown for ScriptWellKnown {
        fn fetch(&self, url: &str) -> Result<WellKnownAuth, String> {
            self.fetched.lock().unwrap().push(url.to_string());
            self.fetch_result.clone()
        }

        fn run(&self, command: &[String]) -> Result<(i32, String), String> {
            self.commands.lock().unwrap().push(command.to_vec());
            Ok(self.run_result.clone())
        }
    }

    struct FixtureFetcher {
        text: String,
    }

    impl alforria_core::catalog::Fetcher for FixtureFetcher {
        fn get(
            &self,
            _url: &str,
            _user_agent: &str,
        ) -> Result<String, alforria_core::catalog::FetchError> {
            Ok(self.text.clone())
        }
    }

    fn fixture_catalog(dir: &Path) -> Arc<CatalogService> {
        // The built-in libertai provider is deterministic here: the tests
        // pass `LibertaiCatalog::offline()` (the embedded snapshot).
        let fixture = dir.join("models.json");
        std::fs::write(&fixture, FIXTURE).unwrap();
        let cfg = alforria_core::CatalogConfig {
            models_path_override: Some(fixture),
            ..alforria_core::CatalogConfig::from_env()
        };
        Arc::new(CatalogService::new(
            dir.join("cache"),
            cfg,
            Arc::new(alforria_core::catalog::SystemClock),
            Arc::new(FixtureFetcher {
                text: FIXTURE.to_string(),
            }),
        ))
    }

    fn auth_store(dir: &Path) -> FileAuthStore {
        FileAuthStore::new(dir.join("auth.json"))
    }

    fn login_deps<'a>(
        auth: &'a FileAuthStore,
        catalog: &'a CatalogService,
        wellknown: &'a mut dyn WellKnown,
        prompter: &'a mut dyn Prompter,
    ) -> LoginDeps<'a> {
        LoginDeps {
            auth,
            catalog,
            endpoints: alforria_core::libertai::auth::Endpoints::offline(std::path::PathBuf::new()),
            libertai: alforria_core::libertai::LibertaiCatalog::offline(),
            wellknown,
            prompter,
            disabled_providers: Vec::new(),
            enabled_providers: None,
        }
    }

    // ------------------------------------------------------------------
    // list
    // ------------------------------------------------------------------

    /// `std::env` is process-global; the env-var assertions below must
    /// not interleave (the C6 chunk fixed the pre-existing race).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn list_prints_credentials_and_path() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("OCPROVIDERS_TEST_ENV_KEY");
        let dir = tempfile::tempdir().unwrap();
        let paths = GlobalPaths::resolve_with(PathBuf::from(dir.path()).join("home"), |_| None);
        let auth = FileAuthStore::new(paths.data.join("auth.json"));
        auth.set("anthropic", serde_json::json!({"type": "api", "key": "sk"}))
            .unwrap();
        auth.set(
            "https://example.com",
            serde_json::json!({"type": "wellknown", "key": "MY_TOKEN", "token": "tok"}),
        )
        .unwrap();
        let catalog = fixture_catalog(dir.path());
        let providers = catalog.get().unwrap();

        let (mut ui, captured) = Ui::capture(false);
        list(
            &mut ui,
            &auth,
            &providers,
            &paths.data.join("auth.json"),
            &paths.home,
        )
        .unwrap();
        let stderr = captured.stderr().replace('\\', "/");
        assert_eq!(
            stderr,
            format!(
                "{reset}\n┌ Credentials {dim}~{auth_file}{normal}\n│ Anthropic {dim}api{normal}\n│ https://example.com {dim}wellknown{normal}\n└ 2 credentials\n",
                reset = style::TEXT_NORMAL,
                dim = style::TEXT_DIM,
                normal = style::TEXT_NORMAL,
                auth_file = "/.local/share/alforria/auth.json",
            )
        );
    }

    #[test]
    fn list_falls_back_to_key_for_unknown_providers() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        auth.set(
            "not-a-provider",
            serde_json::json!({"type": "api", "key": "k"}),
        )
        .unwrap();
        let catalog = fixture_catalog(dir.path());
        let (mut ui, captured) = Ui::capture(false);
        list(
            &mut ui,
            &auth,
            &catalog.get().unwrap(),
            &dir.path().join("auth.json"),
            Path::new("/nope"),
        )
        .unwrap();
        let stderr = captured.stderr();
        assert!(
            stderr.contains(&format!("│ not-a-provider {}api", style::TEXT_DIM)),
            "{stderr}"
        );
        assert!(stderr.contains("└ 1 credentials"), "{stderr}");
        assert_eq!(captured.stdout(), "");
    }

    #[test]
    fn list_prints_environment_section_for_set_env_vars() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        std::env::set_var("OCPROVIDERS_TEST_ENV_KEY", "1");
        let catalog = fixture_catalog(dir.path());
        let (mut ui, captured) = Ui::capture(false);
        let result = list(
            &mut ui,
            &auth,
            &catalog.get().unwrap(),
            &dir.path().join("auth.json"),
            Path::new("/nope"),
        );
        std::env::remove_var("OCPROVIDERS_TEST_ENV_KEY");
        result.unwrap();
        let stderr = captured.stderr();
        assert!(
            stderr.contains(&format!(
                "│ Acme {}OCPROVIDERS_TEST_ENV_KEY",
                style::TEXT_DIM
            )),
            "{stderr}"
        );
        assert!(stderr.contains("└ 1 environment variable\n"), "{stderr}");
    }

    #[test]
    fn list_without_env_vars_has_no_environment_section() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("OCPROVIDERS_TEST_ENV_KEY");
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let (mut ui, captured) = Ui::capture(false);
        list(
            &mut ui,
            &auth,
            &catalog.get().unwrap(),
            &dir.path().join("auth.json"),
            Path::new("/nope"),
        )
        .unwrap();
        assert!(!captured.stderr().contains("Environment"));
    }

    #[test]
    fn display_path_replaces_home_prefix_only() {
        assert_eq!(
            display_path(
                Path::new("/home/user/.local/share/opencode/auth.json"),
                Path::new("/home/user")
            ),
            "~/.local/share/opencode/auth.json"
        );
        assert_eq!(
            display_path(Path::new("/elsewhere/auth.json"), Path::new("/home/user")),
            "/elsewhere/auth.json"
        );
    }

    // ------------------------------------------------------------------
    // login — well-known URL flow
    // ------------------------------------------------------------------

    #[test]
    fn login_url_stores_wellknown_token() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown =
            ScriptWellKnown::ok(vec!["alforria", "auth"], "MY_TOKEN", "  secret \n");
        let mut prompter = ScriptPrompter::new("", "", "");
        let args = LoginArgs {
            url: Some("https://example.com".to_string()),
            provider: None,
        };
        let (mut ui, captured) = Ui::capture(false);
        login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap();
        let stored = auth.all().unwrap();
        assert_eq!(
            stored["https://example.com"],
            serde_json::json!({"type": "wellknown", "key": "MY_TOKEN", "token": "secret"})
        );
        let stderr = captured.stderr();
        assert!(stderr.contains("│ Running `alforria auth`"), "{stderr}");
        assert!(
            stderr.contains("│ Logged into https://example.com"),
            "{stderr}"
        );
        assert!(stderr.ends_with("└ Done\n"), "{stderr}");
        // metadata fetch goes to the normalized URL
        let fetched = wellknown.fetched.lock().unwrap().clone();
        assert_eq!(fetched, vec!["https://example.com".to_string()]);
    }

    #[test]
    fn login_url_trims_trailing_slashes() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::ok(vec!["cmd"], "MY_TOKEN", "tok");
        let mut prompter = ScriptPrompter::new("", "", "");
        let args = LoginArgs {
            url: Some("https://example.com//".to_string()),
            provider: None,
        };
        let (mut ui, _captured) = Ui::capture(false);
        login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap();
        let stored = auth.all().unwrap();
        assert!(stored.contains_key("https://example.com"));
        assert_eq!(stored.len(), 1);
    }

    #[test]
    fn login_url_failed_command_prints_failed() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("", "", "");
        let args = LoginArgs {
            url: Some("https://example.com".to_string()),
            provider: None,
        };
        let (mut ui, captured) = Ui::capture(false);
        login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap();
        let stderr = captured.stderr();
        assert!(stderr.contains("│ Failed\n"), "{stderr}");
        assert!(stderr.ends_with("└ Done\n"), "{stderr}");
        assert!(auth.all().unwrap().is_empty());
    }

    #[test]
    fn login_url_metadata_failure_is_a_cli_error() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_fetch();
        let mut prompter = ScriptPrompter::new("", "", "");
        let args = LoginArgs {
            url: Some("https://example.com".to_string()),
            provider: None,
        };
        let (mut ui, _captured) = Ui::capture(false);
        let err = login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap_err();
        assert_eq!(
            crate::error::format_error(&err),
            Some(
                "Failed to load auth provider metadata from https://example.com: fetch failed"
                    .to_string()
            )
        );
        assert_eq!(err.exit_code(), 1);
    }

    // ------------------------------------------------------------------
    // login — provider flow
    // ------------------------------------------------------------------

    #[test]
    fn login_provider_matches_by_id_and_name() {
        for input in ["anthropic", "Anthropic", "ANTHROPIC"] {
            let dir = tempfile::tempdir().unwrap();
            let auth = auth_store(dir.path());
            let catalog = fixture_catalog(dir.path());
            let mut wellknown = ScriptWellKnown::fail_run();
            let mut prompter = ScriptPrompter::new("", "", "sk-test");
            let args = LoginArgs {
                url: None,
                provider: Some(input.to_string()),
            };
            let (mut ui, _captured) = Ui::capture(false);
            login(
                &mut ui,
                &args,
                &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
            )
            .unwrap();
            let stored = auth.all().unwrap();
            assert_eq!(
                stored["anthropic"],
                serde_json::json!({"type": "api", "key": "sk-test"}),
                "{input}"
            );
        }
    }

    #[test]
    fn login_unknown_provider_fails() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("", "", "sk-test");
        let args = LoginArgs {
            url: None,
            provider: Some("nope".to_string()),
        };
        let (mut ui, _captured) = Ui::capture(false);
        let err = login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap_err();
        assert_eq!(
            crate::error::format_error(&err),
            Some("Unknown provider \"nope\"".to_string())
        );
        assert!(auth.all().unwrap().is_empty());
    }

    #[test]
    fn login_filters_disabled_and_enabled_providers() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("", "", "sk");
        let mut deps = login_deps(&auth, &catalog, &mut wellknown, &mut prompter);
        deps.disabled_providers = vec!["anthropic".to_string()];
        let all = catalog.get().unwrap();
        let providers = ordered_providers(&deps, &all);
        let ids: Vec<&str> = providers.iter().map(|(_, id)| id.as_str()).collect();
        assert!(!ids.contains(&"anthropic"));

        let mut deps = login_deps(&auth, &catalog, &mut wellknown, &mut prompter);
        deps.enabled_providers = Some(vec!["acme".to_string()]);
        let providers = ordered_providers(&deps, &all);
        assert_eq!(providers, vec![("Acme".to_string(), "acme".to_string())]);
    }

    #[test]
    fn login_provider_order_follows_priority_map() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("", "", "sk");
        let deps = login_deps(&auth, &catalog, &mut wellknown, &mut prompter);
        let providers = ordered_providers(&deps, &catalog.get().unwrap());
        let ids: Vec<&str> = providers.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(ids, vec!["alforria", "openai", "anthropic", "acme"]);
    }

    #[test]
    fn login_provider_hints() {
        for (provider, hint) in [
            ("alforria", "Create an api key at https://opencode.ai/auth"),
            (
                "libertai",
                "Create an API key at https://console.libertai.io",
            ),
            (
                "vercel",
                "You can create an api key at https://vercel.link/ai-gateway-token",
            ),
            (
                "cloudflare",
                "Cloudflare AI Gateway can be configured with CLOUDFLARE_GATEWAY_ID",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let auth = auth_store(dir.path());
            let catalog = fixture_catalog(dir.path());
            let mut wellknown = ScriptWellKnown::fail_run();
            let mut prompter = ScriptPrompter::new("", "", "sk");
            let mut deps = login_deps(&auth, &catalog, &mut wellknown, &mut prompter);
            deps.disabled_providers = Vec::new();
            let (mut ui, captured) = Ui::capture(false);
            login_api_key_flow(&mut ui, &mut deps, provider).unwrap();
            assert!(captured.stderr().contains(hint), "{provider}");
        }
    }

    #[test]
    fn login_bedrock_hint_lists_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("", "", "sk");
        let (mut ui, captured) = Ui::capture(false);
        login_api_key_flow(
            &mut ui,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
            "amazon-bedrock",
        )
        .unwrap();
        let stderr = captured.stderr();
        assert!(
            stderr.contains("Amazon Bedrock authentication priority:"),
            "{stderr}"
        );
        assert!(
            stderr.contains("AWS_BEARER_TOKEN_BEDROCK or /connect"),
            "{stderr}"
        );
    }

    #[test]
    fn login_selects_provider_via_prompter() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("anthropic", "", "sk-test");
        let args = LoginArgs::default();
        let (mut ui, _captured) = Ui::capture(false);
        login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap();
        assert_eq!(prompter.selects.load(Ordering::SeqCst), 1);
        assert_eq!(
            auth.all().unwrap()["anthropic"],
            serde_json::json!({"type": "api", "key": "sk-test"})
        );
    }

    #[test]
    fn login_other_degrades_to_api_key_flow() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut wellknown = ScriptWellKnown::fail_run();
        let mut prompter = ScriptPrompter::new("other", "acme-custom", "sk-test");
        let args = LoginArgs::default();
        let (mut ui, captured) = Ui::capture(false);
        login(
            &mut ui,
            &args,
            &mut login_deps(&auth, &catalog, &mut wellknown, &mut prompter),
        )
        .unwrap();
        let stored = auth.all().unwrap();
        assert_eq!(
            stored["acme-custom"],
            serde_json::json!({"type": "api", "key": "sk-test"})
        );
        assert!(
            captured
                .stderr()
                .contains("This only stores a credential for acme-custom"),
            "{}",
            captured.stderr()
        );
    }

    // ------------------------------------------------------------------
    // logout
    // ------------------------------------------------------------------

    #[test]
    fn logout_removes_credential_by_id_and_name() {
        for input in ["anthropic", "Anthropic"] {
            let dir = tempfile::tempdir().unwrap();
            let auth = auth_store(dir.path());
            auth.set("anthropic", serde_json::json!({"type": "api", "key": "sk"}))
                .unwrap();
            let catalog = fixture_catalog(dir.path());
            let mut prompter = ScriptPrompter::new("", "", "");
            let (mut ui, captured) = Ui::capture(false);
            logout(
                &mut ui,
                &auth,
                &catalog,
                &mut prompter,
                &alforria_core::libertai::auth::Endpoints::offline(std::path::PathBuf::new()),
                Some(input),
            )
            .unwrap();
            assert!(auth.all().unwrap().is_empty(), "{input}");
            assert!(captured.stderr().contains("└ Logout successful"), "{input}");
        }
    }

    #[test]
    fn logout_unknown_provider_fails() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        auth.set("anthropic", serde_json::json!({"type": "api", "key": "sk"}))
            .unwrap();
        let catalog = fixture_catalog(dir.path());
        let mut prompter = ScriptPrompter::new("", "", "");
        let (mut ui, _captured) = Ui::capture(false);
        let err = logout(
            &mut ui,
            &auth,
            &catalog,
            &mut prompter,
            &alforria_core::libertai::auth::Endpoints::offline(std::path::PathBuf::new()),
            Some("nope"),
        )
        .unwrap_err();
        assert_eq!(
            crate::error::format_error(&err),
            Some("Unknown configured provider \"nope\"".to_string())
        );
        assert!(!auth.all().unwrap().is_empty());
    }

    #[test]
    fn logout_without_credentials_prints_no_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let catalog = fixture_catalog(dir.path());
        let mut prompter = ScriptPrompter::new("", "", "");
        let (mut ui, captured) = Ui::capture(false);
        logout(
            &mut ui,
            &auth,
            &catalog,
            &mut prompter,
            &alforria_core::libertai::auth::Endpoints::offline(std::path::PathBuf::new()),
            Some("anthropic"),
        )
        .unwrap();
        let stderr = captured.stderr();
        assert!(stderr.contains("│ No credentials found"), "{stderr}");
        assert!(!stderr.contains("└ Logout successful"), "{stderr}");
    }

    #[test]
    fn logout_without_argument_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        auth.set("anthropic", serde_json::json!({"type": "api", "key": "sk"}))
            .unwrap();
        let catalog = fixture_catalog(dir.path());
        let mut prompter = ScriptPrompter::new("anthropic", "", "");
        let (mut ui, _captured) = Ui::capture(false);
        logout(
            &mut ui,
            &auth,
            &catalog,
            &mut prompter,
            &alforria_core::libertai::auth::Endpoints::offline(std::path::PathBuf::new()),
            None,
        )
        .unwrap();
        assert!(auth.all().unwrap().is_empty());
        assert_eq!(prompter.selects.load(Ordering::SeqCst), 1);
    }

    static FIXTURE: &str = r#"{
      "anthropic": {
        "name": "Anthropic",
        "env": ["ANTHROPIC_API_KEY"],
        "id": "anthropic",
        "models": {
          "claude-3-7": {
            "id": "claude-3-7",
            "name": "Claude 3.7",
            "release_date": "2025-02-24",
            "attachment": true,
            "reasoning": true,
            "temperature": true,
            "tool_call": true,
            "limit": {"context": 200000, "output": 8192}
          }
        }
      },
      "alforria": {
        "name": "alforria",
        "env": ["OPENCODE_API_KEY"],
        "id": "alforria",
        "models": {
          "grok-code": {
            "id": "grok-code",
            "name": "Grok Code",
            "release_date": "2025-08-01",
            "attachment": false,
            "reasoning": true,
            "temperature": true,
            "tool_call": true,
            "limit": {"context": 200000, "output": 8192}
          }
        }
      },
      "openai": {
        "name": "OpenAI",
        "env": ["OCPROVIDERS_TEST_OPENAI_KEY"],
        "id": "openai",
        "models": {
          "gpt-5.1": {
            "id": "gpt-5.1",
            "name": "GPT-5.1",
            "release_date": "2025-08-07",
            "attachment": true,
            "reasoning": true,
            "temperature": true,
            "tool_call": true,
            "limit": {"context": 400000, "output": 8192}
          }
        }
      },
      "acme": {
        "name": "Acme",
        "env": ["OCPROVIDERS_TEST_ENV_KEY"],
        "id": "acme",
        "models": {
          "acme-1": {
            "id": "acme-1",
            "name": "Acme One",
            "release_date": "2025-09-01",
            "attachment": false,
            "reasoning": false,
            "temperature": false,
            "tool_call": true,
            "limit": {"context": 100000, "output": 4096}
          }
        }
      }
    }"#;

    // ------------------------------------------------------------------
    // add / remove (custom providers)
    // ------------------------------------------------------------------

    /// Answers prompts in order; `select` answers come from the same queue.
    struct QueuePrompter(std::collections::VecDeque<String>, Vec<String>);

    impl QueuePrompter {
        fn new(answers: &[&str]) -> Self {
            QueuePrompter(answers.iter().map(|a| a.to_string()).collect(), Vec::new())
        }
        fn next(&mut self, message: &str) -> Result<String, TypedError> {
            self.1.push(message.to_string());
            self.0.pop_front().ok_or(TypedError::UiCancelled)
        }
    }

    impl Prompter for QueuePrompter {
        fn select(
            &mut self,
            message: &str,
            _options: &[(String, String)],
        ) -> Result<String, TypedError> {
            self.next(message)
        }
        fn text(&mut self, message: &str) -> Result<String, TypedError> {
            self.next(message)
        }
        fn password(&mut self, message: &str) -> Result<String, TypedError> {
            self.next(message)
        }
    }

    fn discovered(url: &str, key: Option<&str>) -> Result<Vec<CustomModel>, String> {
        match url {
            "http://localhost:8000/v1" => {
                assert_eq!(key, Some("sk-local-123456"));
                let mut big = CustomModel::new("qwen");
                big.context = Some(65536);
                Ok(vec![CustomModel::new("llama"), big])
            }
            _ => Err(format!(
                "Could not list models at {url}/models: could not connect"
            )),
        }
    }

    fn custom_deps<'a>(
        auth: &'a FileAuthStore,
        config_dir: &'a Path,
        prompter: &'a mut dyn Prompter,
        interactive: bool,
    ) -> CustomDeps<'a> {
        CustomDeps {
            auth,
            builtin: &|id: &str| id == "openai",
            config_dir,
            prompter,
            interactive,
            discover: &discovered,
        }
    }

    fn config_at(dir: &Path) -> Value {
        custom_provider::read_config(&custom_provider::global_config_file(dir)).unwrap()
    }

    #[test]
    fn add_with_flags_writes_the_entry_and_stores_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let config_dir = dir.path().join("config");
        let mut prompter = QueuePrompter::new(&[]);
        let args = AddArgs {
            id: Some("local".into()),
            name: Some("Local vLLM".into()),
            base_url: Some("http://localhost:8000/v1/".into()),
            api_key: Some("sk-local-123456".into()),
            models: Vec::new(),
        };
        let (mut ui, captured) = Ui::capture(false);
        add(
            &mut ui,
            &args,
            &mut custom_deps(&auth, &config_dir, &mut prompter, false),
        )
        .unwrap();

        let config = config_at(&config_dir);
        let entry = &config["provider"]["local"];
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "Local vLLM");
        assert_eq!(entry["options"]["baseURL"], "http://localhost:8000/v1");
        assert_eq!(entry["models"]["qwen"]["limit"]["context"], 65536);
        assert_eq!(entry["models"]["llama"]["tool_call"], true);
        assert_eq!(
            auth.all().unwrap()["local"],
            json!({"type": "api", "key": "sk-local-123456"})
        );
        let out = captured.stderr();
        assert!(out.contains("Models: local/llama, local/qwen"), "{out}");
        assert!(out.contains("Added Local vLLM with 2 models"), "{out}");
        assert!(!out.contains("sk-local-123456"), "the key is masked: {out}");
        assert!(prompter.1.is_empty(), "no prompts without a terminal");

        // Listed under its own section.
        let (mut ui, captured) = Ui::capture(false);
        let customs = custom_provider::list(&config, |_| false);
        list_custom(
            &mut ui,
            &customs,
            &custom_provider::global_config_file(&config_dir),
            dir.path(),
        );
        let out = captured.stderr();
        assert!(out.contains("Custom providers"), "{out:?}");
        let shown = format!(
            "~{sep}config{sep}opencode.jsonc",
            sep = std::path::MAIN_SEPARATOR
        );
        assert!(out.contains(&shown), "{out:?}");
        assert!(out.contains("http://localhost:8000/v1 · 2 models"), "{out}");

        // Removing it drops the entry and the key.
        let (mut ui, _) = Ui::capture(false);
        remove(
            &mut ui,
            Some("local"),
            &mut custom_deps(&auth, &config_dir, &mut prompter, false),
        )
        .unwrap();
        assert!(config_at(&config_dir)["provider"].get("local").is_none());
        assert!(!auth.has("local"));
        let (mut ui, captured) = Ui::capture(false);
        remove(
            &mut ui,
            Some("local"),
            &mut custom_deps(&auth, &config_dir, &mut prompter, false),
        )
        .unwrap();
        assert!(captured.stderr().contains("No custom providers"));
    }

    #[test]
    fn add_asks_for_what_is_missing_on_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let config_dir = dir.path().join("config");
        // A bad id, a catalog id, then a good one; a bad URL, then one that
        // lists nothing, so the model ids are asked for.
        let mut prompter = QueuePrompter::new(&[
            "Bad Id",
            "openai",
            "gateway",
            "",
            "not a url",
            "https://gw.example/v1",
            "",
            " ",
            "m1, m2,m1",
        ]);
        let (mut ui, captured) = Ui::capture(false);
        add(
            &mut ui,
            &AddArgs::default(),
            &mut custom_deps(&auth, &config_dir, &mut prompter, true),
        )
        .unwrap();
        let entry = &config_at(&config_dir)["provider"]["gateway"];
        assert_eq!(entry["name"], "gateway");
        assert_eq!(entry["options"]["baseURL"], "https://gw.example/v1");
        assert_eq!(
            entry["models"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["m1", "m2"]
        );
        assert!(!auth.has("gateway"), "an empty key stores nothing");
        let out = captured.stderr();
        assert!(
            out.contains("openai is already a catalog provider"),
            "{out}"
        );
        assert!(
            out.contains("Could not list models at https://gw.example/v1/models"),
            "{out}"
        );
        assert!(prompter.0.is_empty(), "every answer was used");

        // Editing: the URL is kept from the entry, the models replaced.
        let mut prompter = QueuePrompter::new(&["", ""]);
        let args = AddArgs {
            id: Some("gateway".into()),
            models: vec!["m3".into()],
            ..AddArgs::default()
        };
        let (mut ui, captured) = Ui::capture(false);
        add(
            &mut ui,
            &args,
            &mut custom_deps(&auth, &config_dir, &mut prompter, true),
        )
        .unwrap();
        let entry = &config_at(&config_dir)["provider"]["gateway"];
        assert_eq!(entry["options"]["baseURL"], "https://gw.example/v1");
        assert_eq!(
            entry["models"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["m3"]
        );
        assert!(captured.stderr().contains("Updated gateway with 1 model"));
    }

    #[test]
    fn add_without_a_terminal_names_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_store(dir.path());
        let config_dir = dir.path().join("config");
        let mut prompter = QueuePrompter::new(&[]);
        let cases = [
            (AddArgs::default(), "A provider id is required"),
            (
                AddArgs {
                    id: Some("openai".into()),
                    ..AddArgs::default()
                },
                "alforria providers login -p openai",
            ),
            (
                AddArgs {
                    id: Some("x".into()),
                    ..AddArgs::default()
                },
                "A base URL is required",
            ),
            (
                AddArgs {
                    id: Some("x".into()),
                    base_url: Some("http://down.example/v1".into()),
                    ..AddArgs::default()
                },
                "Name the models with --model",
            ),
        ];
        for (args, expected) in cases {
            let (mut ui, _) = Ui::capture(false);
            let err = add(
                &mut ui,
                &args,
                &mut custom_deps(&auth, &config_dir, &mut prompter, false),
            )
            .unwrap_err();
            let TypedError::Cli(err) = err else {
                panic!("{err:?}")
            };
            assert!(format!("{err:?}").contains(expected), "{err:?}");
        }
        assert!(!custom_provider::global_config_file(&config_dir).exists());
    }
}
