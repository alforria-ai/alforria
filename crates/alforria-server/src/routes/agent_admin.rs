//! Agent authoring (alforria extension): the Markdown files the config
//! loader discovers under `agent/` and `agents/`.
//!
//! - `GET    /agent/files` — the custom agent files for this directory;
//! - `GET    /agent/file?name=…` — one file's Markdown and frontmatter;
//! - `PUT    /agent/file` — write one (creating or overwriting);
//! - `DELETE /agent/file?name=…[&scope=…]` — remove one.
//!
//! The frozen `GET /agent` remains the registry's view (built-ins, config
//! agents and files merged). These routes are about the files themselves,
//! so the web editor can show and change what a loader will read next.
//! They sit outside the v1/v2 tables. Reads are open to chat clients like
//! the registry view; writes need `admin`.
//!
//! Writes go through the same two places the loader does: a project's
//! `.opencode/` at its worktree, or the global config directory. A write
//! keeps every frontmatter key the editor does not manage, and disposes the
//! instances the changed scope affects so the next read rebuilds the
//! registry from what is now on disk. A frozen host snapshot is updated in
//! place for a global save, like `PATCH /global/config`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use yaml_rust::{Yaml, YamlEmitter, YamlLoader};

use crate::error::{ApiError, ServerError};
use crate::middleware::directory::RequestDirectory;
use crate::state::ServerContext;
use alforria_core::config::HostSnapshot;

pub fn register(router: Router<Arc<ServerContext>>) -> Router<Arc<ServerContext>> {
    router
        .route("/agent/files", get(list))
        .route("/agent/file", get(read).put(save).delete(remove))
}

fn invalid(message: impl Into<String>, field: &str) -> ServerError {
    ServerError::Api(ApiError::InvalidRequest {
        message: message.into(),
        kind: None,
        field: Some(field.to_string()),
    })
}

fn conflict(message: impl Into<String>) -> ServerError {
    ServerError::Api(ApiError::Conflict {
        message: message.into(),
        resource: None,
    })
}

fn storage(error: impl std::fmt::Display) -> ServerError {
    ServerError::Core(alforria_core::CoreError::Storage(error.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Project,
    Global,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::Project => "project",
            Scope::Global => "global",
        }
    }

    fn parse(value: &str) -> Result<Scope, ServerError> {
        match value {
            "project" => Ok(Scope::Project),
            "global" => Ok(Scope::Global),
            other => Err(invalid(
                format!("unknown agent scope \"{other}\": use project or global"),
                "scope",
            )),
        }
    }
}

/// One directory a loader reads agents from, and which scope it belongs to.
#[derive(Debug, Clone)]
struct AgentRoot {
    /// The directory that contains `agent/` and `agents/`.
    base: PathBuf,
    scope: Scope,
}

impl AgentRoot {
    fn dirs(&self) -> [PathBuf; 2] {
        [self.base.join("agent"), self.base.join("agents")]
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentFileInfo {
    name: String,
    scope: &'static str,
    path: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentFrontmatter {
    description: Option<String>,
    mode: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    temperature: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentFile {
    name: String,
    scope: &'static str,
    path: String,
    content: String,
    prompt: String,
    fields: AgentFrontmatter,
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    name: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveRequest {
    name: String,
    scope: String,
    description: String,
    mode: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    temperature: Option<f64>,
    prompt: String,
    #[serde(default)]
    overwrite: bool,
}

/// The directories this request may read agent files from, in the loader's
/// order (the last reading of a name wins).
struct Roots {
    search: Vec<AgentRoot>,
    project_base: Option<PathBuf>,
    global_base: PathBuf,
    worktree: PathBuf,
}

fn roots(ctx: &ServerContext, directory: &Path) -> Roots {
    let worktree = ctx
        .instances
        .load(directory)
        .ok()
        .and_then(|services| services.instance_location())
        .map(|location| location.worktree)
        .filter(|worktree| worktree.is_dir() && worktree != Path::new("/"))
        .unwrap_or_else(|| directory.to_path_buf());

    let mut search = Vec::new();

    // The loader's own order: the global config directory, then the
    // project's `.opencode` directories from the request's directory up to
    // the worktree, then `~/.opencode`. Later sources override earlier ones,
    // so the last match is the reading in force.
    let global_base = ctx.global_paths().config.clone();
    push_root(&mut search, global_base.clone(), Scope::Global);

    let inside_worktree = directory.starts_with(&worktree);
    let mut current = directory.to_path_buf();
    loop {
        push_root(&mut search, current.join(".opencode"), Scope::Project);
        if current == worktree || !inside_worktree {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        let parent = parent.to_path_buf();
        if parent == current || parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    push_root(&mut search, worktree.join(".opencode"), Scope::Project);

    let home = ctx.global_paths().home.clone();
    if !home.as_os_str().is_empty() {
        push_root(&mut search, home.join(".opencode"), Scope::Global);
    }

    let project_base = (worktree != Path::new("/")).then(|| worktree.join(".opencode"));
    Roots {
        search,
        project_base,
        global_base,
        worktree,
    }
}

fn push_root(search: &mut Vec<AgentRoot>, base: PathBuf, scope: Scope) {
    if !search.iter().any(|root| root.base == base) {
        search.push(AgentRoot { base, scope });
    }
}

/// `[A-Za-z0-9._-]` per path segment, no leading dot, no `.` or `..`.
/// Agents are named in `@` mentions and the task tool, so the name is a
/// slug, not an arbitrary file name.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment.starts_with('.')
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
}

fn file_name(name: &str) -> String {
    format!("{name}.md")
}

fn agent_dirs(roots: &Roots) -> Vec<PathBuf> {
    roots
        .search
        .iter()
        .flat_map(AgentRoot::dirs)
        .filter_map(|dir| dir.canonicalize().ok())
        .collect()
}

fn scan_dir(
    base: &Path,
    scope: Scope,
    allowed: &[PathBuf],
    out: &mut BTreeMap<String, AgentFileInfo>,
) {
    if !base.is_dir() {
        return;
    }
    let mut builder = ignore::WalkBuilder::new(base);
    builder
        .hidden(true)
        .follow_links(true)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .require_git(false);
    for entry in builder.build().flatten() {
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file()
            || entry.path().extension().and_then(|ext| ext.to_str()) != Some("md")
        {
            continue;
        }
        let Ok(canonical) = entry.path().canonicalize() else {
            continue;
        };
        if !allowed.iter().any(|dir| canonical.starts_with(dir)) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(base) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let name = relative
            .strip_suffix(".md")
            .unwrap_or(&relative)
            .to_string();
        // The loader merges in order; a later directory or `agents/` file
        // replaces an earlier one of the same name.
        out.insert(
            name.clone(),
            AgentFileInfo {
                name,
                scope: scope.as_str(),
                path: canonical.to_string_lossy().into_owned(),
            },
        );
    }
}

fn list_files(roots: &Roots) -> Vec<AgentFileInfo> {
    let allowed = agent_dirs(roots);
    let mut found = BTreeMap::new();
    for root in &roots.search {
        for dir in root.dirs() {
            scan_dir(&dir, root.scope, &allowed, &mut found);
        }
    }
    found.into_values().collect()
}

/// The file the loader reads for `name`: the last match in its order, with a
/// symlink resolved to its target.
fn find_file(roots: &Roots, name: &str) -> Option<AgentFileInfo> {
    let allowed = agent_dirs(roots);
    let mut found = None;
    for root in &roots.search {
        for dir in root.dirs() {
            let path = dir.join(file_name(name));
            if !path.is_file() {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !allowed.iter().any(|dir| canonical.starts_with(dir)) {
                continue;
            }
            found = Some(AgentFileInfo {
                name: name.to_string(),
                scope: root.scope.as_str(),
                path: canonical.to_string_lossy().into_owned(),
            });
        }
    }
    found
}

struct Document {
    frontmatter: Yaml,
    body: String,
}

fn parse_document(content: &str) -> Result<Document, String> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return Ok(Document {
            frontmatter: Yaml::Hash(Default::default()),
            body: content.trim_end().to_string(),
        });
    }
    let rest = trimmed.strip_prefix("---").expect("checked");
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if text == "---" {
            let yaml_text = &rest[..offset];
            let body = &rest[offset + line.len()..];
            let docs = YamlLoader::load_from_str(yaml_text).map_err(|err| err.to_string())?;
            let frontmatter = match docs.into_iter().next() {
                Some(value @ Yaml::Hash(_)) => value,
                None | Some(Yaml::Null) => Yaml::Hash(Default::default()),
                Some(_) => return Err("frontmatter is not a mapping".to_string()),
            };
            return Ok(Document {
                frontmatter,
                body: body.trim_start_matches(['\r', '\n']).trim_end().to_string(),
            });
        }
        offset += line.len();
    }
    Err("frontmatter has no closing ---".to_string())
}

fn yaml_string(frontmatter: &Yaml, key: &str) -> Option<String> {
    match frontmatter.as_hash()?.get(&Yaml::String(key.to_string()))? {
        Yaml::String(value) | Yaml::Real(value) => Some(value.clone()),
        Yaml::Integer(value) => Some(value.to_string()),
        Yaml::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn yaml_number(frontmatter: &Yaml, key: &str) -> Option<f64> {
    match frontmatter.as_hash()?.get(&Yaml::String(key.to_string()))? {
        Yaml::Real(value) => value.parse().ok(),
        Yaml::Integer(value) => Some(*value as f64),
        _ => None,
    }
}

fn fields_of(frontmatter: &Yaml) -> AgentFrontmatter {
    AgentFrontmatter {
        description: yaml_string(frontmatter, "description"),
        mode: yaml_string(frontmatter, "mode")
            .filter(|mode| matches!(mode.as_str(), "primary" | "subagent" | "all")),
        model: yaml_string(frontmatter, "model"),
        variant: yaml_string(frontmatter, "variant"),
        temperature: yaml_number(frontmatter, "temperature"),
    }
}

fn set_string(frontmatter: &mut yaml_rust::yaml::Hash, key: &str, value: Option<&str>) {
    let key = Yaml::String(key.to_string());
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            frontmatter.insert(key, Yaml::String(value.to_string()));
        }
        None => {
            frontmatter.remove(&key);
        }
    }
}

fn render(request: &SaveRequest, existing: Option<&str>) -> Result<String, ServerError> {
    let description = request.description.trim();
    if description.is_empty() {
        return Err(invalid("description is required", "description"));
    }
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return Err(invalid("prompt is required", "prompt"));
    }
    let mode = match request.mode.as_str() {
        "primary" | "subagent" | "all" => request.mode.as_str(),
        other => {
            return Err(invalid(
                format!("unknown agent mode \"{other}\": use primary, subagent or all"),
                "mode",
            ))
        }
    };
    if let Some(model) = request
        .model
        .as_deref()
        .filter(|model| !model.trim().is_empty())
    {
        let (provider, model_id) = model.split_once('/').unwrap_or((model, ""));
        if provider.is_empty() || model_id.is_empty() {
            return Err(invalid("model must be provider/model", "model"));
        }
    }
    if let Some(temperature) = request.temperature {
        if !(0.0..=2.0).contains(&temperature) {
            return Err(invalid(
                "temperature must be between 0 and 2",
                "temperature",
            ));
        }
    }

    let mut frontmatter = match existing {
        Some(content) => match parse_document(content) {
            Ok(document) => match document.frontmatter {
                Yaml::Hash(hash) => hash,
                _ => unreachable!("parse_document only returns a mapping"),
            },
            Err(err) => {
                return Err(invalid(
                    format!("could not parse the existing agent file: {err}"),
                    "file",
                ))
            }
        },
        None => Default::default(),
    };
    frontmatter.insert(
        Yaml::String("description".to_string()),
        Yaml::String(description.to_string()),
    );
    frontmatter.insert(
        Yaml::String("mode".to_string()),
        Yaml::String(mode.to_string()),
    );
    set_string(&mut frontmatter, "model", request.model.as_deref());
    set_string(&mut frontmatter, "variant", request.variant.as_deref());
    match request.temperature {
        Some(temperature) => {
            frontmatter.insert(
                Yaml::String("temperature".to_string()),
                Yaml::Real(temperature.to_string()),
            );
        }
        None => {
            frontmatter.remove(&Yaml::String("temperature".to_string()));
        }
    }

    let mut yaml = String::new();
    {
        let mut emitter = YamlEmitter::new(&mut yaml);
        emitter.dump(&Yaml::Hash(frontmatter)).map_err(|err| {
            invalid(
                format!("could not serialize agent frontmatter: {err}"),
                "file",
            )
        })?;
    }
    let yaml = yaml
        .strip_prefix("---\n")
        .or_else(|| yaml.strip_prefix("---\r\n"))
        .unwrap_or(&yaml)
        .trim_end();
    Ok(format!("---\n{yaml}\n---\n\n{prompt}\n"))
}

fn target_path(roots: &Roots, scope: Scope, name: &str) -> Result<PathBuf, ServerError> {
    let base = match scope {
        Scope::Project => roots
            .project_base
            .clone()
            .ok_or_else(|| invalid("there is no project directory for a project agent", "scope"))?,
        Scope::Global => roots.global_base.clone(),
    };
    for dir in [&base, &base.join("agent")] {
        if dir
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(invalid(
                format!(
                    "{} is a symlink; edit the target directly rather than writing through it",
                    dir.display()
                ),
                "scope",
            ));
        }
    }
    Ok(base.join("agent").join(file_name(name)))
}

fn write_atomic(path: &Path, content: &str) -> Result<(), ServerError> {
    let parent = path
        .parent()
        .ok_or_else(|| ServerError::Api(ApiError::not_found("agent file has no directory")))?;
    std::fs::create_dir_all(parent).map_err(storage)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temp, content).map_err(storage)?;
    std::fs::rename(&temp, path).map_err(storage)
}

fn refresh_snapshot(ctx: &ServerContext) {
    let dir = ctx.global_paths().config.clone();
    let Some(snapshot) = HostSnapshot::of(&dir) else {
        return;
    };
    if !snapshot.is_frozen() {
        return;
    }
    if let Ok(value) = alforria_core::config::agent::load_agents(&dir) {
        snapshot.apply_source((dir, "agents"), value);
    }
}

fn refresh_instances(ctx: &ServerContext, scope: Scope, roots: &Roots, directory: &Path) {
    match scope {
        Scope::Global => ctx.instances.dispose_all(),
        Scope::Project => {
            let directories: Vec<PathBuf> = ctx
                .instances
                .cached()
                .into_iter()
                .filter_map(|services| services.instance_location())
                .filter(|location| location.worktree == roots.worktree)
                .map(|location| location.directory)
                .collect();
            for dir in directories {
                ctx.instances.dispose_directory(&dir);
            }
            ctx.instances.dispose_directory(directory);
        }
    }
}

async fn list(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
) -> Result<Json<Vec<AgentFileInfo>>, ServerError> {
    let roots = roots(&ctx, &directory.0);
    Ok(Json(list_files(&roots)))
}

async fn read(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Query(query): Query<FileQuery>,
) -> Result<Json<AgentFile>, ServerError> {
    let name = query
        .name
        .filter(|name| valid_name(name))
        .ok_or_else(|| invalid("name is required", "name"))?;
    let roots = roots(&ctx, &directory.0);
    let found = find_file(&roots, &name).ok_or_else(|| {
        ServerError::Api(ApiError::not_found(format!("no agent file named {name}")))
    })?;
    let content = std::fs::read_to_string(&found.path).map_err(storage)?;
    let document = parse_document(&content)
        .map_err(|err| invalid(format!("could not parse {}: {err}", found.path), "file"))?;
    Ok(Json(AgentFile {
        name: found.name,
        scope: found.scope,
        path: found.path,
        fields: fields_of(&document.frontmatter),
        prompt: document.body,
        content,
    }))
}

async fn save(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Json(request): Json<SaveRequest>,
) -> Result<Json<AgentFileInfo>, ServerError> {
    if !valid_name(&request.name) {
        return Err(invalid(
            "agent names use letters, digits, '-', '_', '.' or '/' between segments",
            "name",
        ));
    }
    let scope = Scope::parse(&request.scope)?;
    let roots = roots(&ctx, &directory.0);
    let found = find_file(&roots, &request.name);
    let path = match &found {
        Some(file) if file.scope == scope.as_str() => {
            if !request.overwrite {
                return Err(conflict(format!(
                    "an agent file named {} already exists",
                    request.name
                )));
            }
            PathBuf::from(&file.path)
        }
        _ => {
            let target = target_path(&roots, scope, &request.name)?;
            if target.exists() && !request.overwrite {
                return Err(conflict(format!(
                    "an agent file named {} already exists",
                    request.name
                )));
            }
            target
        }
    };
    let existing = if path.exists() {
        Some(std::fs::read_to_string(&path).map_err(storage)?)
    } else {
        None
    };
    let content = render(&request, existing.as_deref())?;
    write_atomic(&path, &content)?;
    if scope == Scope::Global {
        refresh_snapshot(&ctx);
    }
    refresh_instances(&ctx, scope, &roots, &directory.0);
    Ok(Json(AgentFileInfo {
        name: request.name,
        scope: scope.as_str(),
        path: path.to_string_lossy().into_owned(),
    }))
}

async fn remove(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Query(query): Query<FileQuery>,
) -> Result<Json<serde_json::Value>, ServerError> {
    let name = query
        .name
        .filter(|name| valid_name(name))
        .ok_or_else(|| invalid("name is required", "name"))?;
    let wanted = query.scope.as_deref().map(Scope::parse).transpose()?;
    let roots = roots(&ctx, &directory.0);
    let Some(file) = find_file(&roots, &name) else {
        return Err(ServerError::Api(ApiError::not_found(format!(
            "no agent file named {name}"
        ))));
    };
    if wanted.is_some_and(|scope| scope.as_str() != file.scope) {
        return Err(ServerError::Api(ApiError::not_found(format!(
            "no {} agent file named {name}",
            wanted.expect("checked").as_str()
        ))));
    }
    std::fs::remove_file(&file.path).map_err(storage)?;
    if file.scope == Scope::Global.as_str() {
        refresh_snapshot(&ctx);
    }
    let scope = if file.scope == Scope::Global.as_str() {
        Scope::Global
    } else {
        Scope::Project
    };
    refresh_instances(&ctx, scope, &roots, &directory.0);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> SaveRequest {
        SaveRequest {
            name: "designer".to_string(),
            scope: "project".to_string(),
            description: "A product designer.".to_string(),
            mode: "subagent".to_string(),
            model: Some("anthropic/claude".to_string()),
            variant: None,
            temperature: Some(0.4),
            prompt: "You design things.\n".to_string(),
            overwrite: false,
        }
    }

    #[test]
    fn names_are_slugs_with_optional_segments() {
        assert!(valid_name("designer"));
        assert!(valid_name("design/critic"));
        assert!(valid_name("a.b_c-1"));
        assert!(!valid_name(""));
        assert!(!valid_name("../escape"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a//b"));
        assert!(!valid_name("a\\b"));
        assert!(!valid_name("has space"));
    }

    #[test]
    fn markdown_has_frontmatter_and_body() {
        let content = render(&request(), None).unwrap();
        assert!(content.starts_with("---\n"));
        assert!(content.contains("description: A product designer."));
        assert!(content.contains("mode: subagent"));
        assert!(content.contains("model: anthropic/claude"));
        assert!(content.contains("temperature: 0.4"));
        assert!(content.ends_with("You design things.\n"));
    }

    #[test]
    fn an_overwrite_keeps_frontmatter_the_editor_does_not_manage() {
        let existing = "---\ndescription: Old.\nmode: all\npermission:\n  edit: deny\n  bash: deny\ntools:\n  write: false\n---\n\nOld prompt.\n";
        let content = render(&request(), Some(existing)).unwrap();
        assert!(content.contains("permission:"));
        assert!(content.contains("edit: deny"));
        assert!(content.contains("tools:"));
        assert!(content.contains("write: false"));
        assert!(content.contains("description: A product designer."));
        assert!(content.contains("You design things."));
        assert!(!content.contains("Old prompt."));
    }

    #[test]
    fn invalid_input_is_refused() {
        let mut req = request();
        req.mode = "primary-ish".to_string();
        assert!(render(&req, None).is_err());
        let mut req = request();
        req.description = "  ".to_string();
        assert!(render(&req, None).is_err());
        let mut req = request();
        req.prompt = "".to_string();
        assert!(render(&req, None).is_err());
        let mut req = request();
        req.model = Some("anthropic".to_string());
        assert!(render(&req, None).is_err());
        let mut req = request();
        req.temperature = Some(3.0);
        assert!(render(&req, None).is_err());
    }
}
