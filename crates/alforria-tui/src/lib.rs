//! ratatui TUI — a stateless HTTP+SSE client of the alforria server (M8).
//!
//! TS reference: `packages/tui` (whole package is ground truth; see
//! `scratchpad/specs/M8.md`). Elm-style model: one `update()`, full redraw
//! per change. This crate is transport-first: everything above
//! `transport::api` is testable against a `FakeApi` + fake event source.
//!
//! The terminal runtime (this file) owns the three long-lived task
//! families of spec §2.2: the SSE loop (`transport::events`), the input
//! pump (crossterm) and the 40 ms tick; effects returned by `update`
//! execute as spawned tasks (spec §2.1) — the driver executor.

pub mod app;
pub mod attention;
pub mod browser;
pub mod clipboard;
pub mod command;
pub mod config;
pub mod editor;
pub mod keymap;
pub mod log;
pub mod paste_burst;
pub mod state;
pub mod transcript;
pub mod transport;
pub mod ui;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::clipboard::Clipboard as _;
use crate::state::local::McpAction;
use crate::state::route::Route;
use crate::state::sync::object_of;
use crate::state::{App, Args, Effect, Msg, Toast, ToastVariant};
use crate::transport::api::{
    HttpClientConfig, HttpServerApi, Location, MoveSession, MoveSessionDestination, ServerApi,
};
use crate::transport::events::{spawn_event_loop, EventSource, SseEventSource, TokioClock};
use crate::ui::view;

/// `TuiInput` (`app.tsx:142-152`): the CLI handoff.
#[derive(Debug, Clone, Default)]
pub struct TuiInput {
    pub url: String,
    pub directory: Option<String>,
    pub headers: Vec<(String, String)>,
    pub args: Args,
    pub config: config::TuiConfig,
    pub state_dir: Option<PathBuf>,
    /// The transport under `url`: `None` is real HTTP; `Some` is the
    /// in-process server router (plain `alforria`, no listener).
    pub backend: Option<transport::backend::SharedBackend>,
    /// Where warnings go while the TUI owns the terminal.
    pub log_file: Option<PathBuf>,
}

/// `run()`'s result (`app.tsx:188, 354`).
#[derive(Debug, Default)]
pub struct Exit {
    pub epilogue: Option<String>,
    pub reason: Option<String>,
}

pub fn run(input: TuiInput) -> Result<Exit> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run_inner(input))
}

/// Build the forked route prompt from the message parts
/// (`dialog-message.tsx:38-51`): text input + stripped file parts.
fn prompt_info_from_parts(
    parts: &Vec<alforria_schema::session_v1::V1Part>,
) -> crate::state::route::PromptInfo {
    let mut input = String::new();
    let mut file_parts = Vec::new();
    for part in parts {
        match part {
            alforria_schema::session_v1::V1Part::Text {
                text,
                synthetic: Some(false),
                ..
            } => {
                input.push_str(text);
            }
            alforria_schema::session_v1::V1Part::File { .. } => {
                if let Ok(value) = serde_json::to_value(part) {
                    file_parts.push(value);
                }
            }
            _ => {}
        }
    }
    crate::state::route::PromptInfo {
        input,
        mode: None,
        parts: file_parts,
    }
}

async fn run_inner(input: TuiInput) -> Result<Exit> {
    // The `system` theme's palette: ask the terminal (OSC 10/11/4) before
    // anything else reads stdin, so the startup theme mode sees it.
    ui::theme::probe::probe_and_install(Duration::from_millis(100));
    if let Some(file) = &input.log_file {
        log::init(file);
    }
    let _guard = TerminalGuard::enter(input.config.mouse)?;

    let http_config = HttpClientConfig {
        base_url: input.url.clone(),
        directory: input.directory.clone(),
        headers: input.headers.clone(),
    };
    let backend: Arc<dyn transport::backend::Backend> = match &input.backend {
        Some(backend) => Arc::clone(&backend.0),
        None => Arc::new(transport::backend::ReqwestBackend::new()?),
    };
    let api: Arc<dyn ServerApi> = Arc::new(HttpServerApi::with_backend(
        http_config.clone(),
        Arc::clone(&backend),
    ));
    let source: Arc<dyn EventSource> = Arc::new(SseEventSource::with_backend(http_config, backend));

    let mut app = App::new(
        input.config.clone(),
        input.args.clone(),
        input.state_dir.as_deref(),
    );
    app::apply_args(&mut app);
    let app = Arc::new(tokio::sync::Mutex::new(app));

    let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
    term::set_wake(msg_tx.clone());
    spawn_sse(source, msg_tx.clone());
    spawn_input_pump(msg_tx.clone());
    spawn_signals(msg_tx.clone());
    // crossterm only reports resizes (SIGWINCH) — the terminal size at
    // startup has to be fed to the app explicitly, or the layout stays
    // at the 80x1 default until the user resizes.
    if let Ok((columns, rows)) = crossterm::terminal::size() {
        let _ = msg_tx.send(Msg::Resize(columns, rows));
    }

    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
    let exit = event_loop(&app, api, msg_rx, &mut terminal).await;
    // `kv.set` writes run in the background; land them before exiting.
    state::kv::flush_writes();

    // §6 N6: `docs.open` prints the URL instead of opening a browser —
    // after the alternate screen is gone.
    let app = app.lock().await;
    let mut app = app;
    let opened_urls = std::mem::take(&mut app.ui.opened_urls);
    drop(_guard);
    for url in opened_urls {
        println!("{url}");
    }
    drop(app);

    let exit = exit?;
    print_exit(&exit);
    Ok(exit)
}

/// The driver loop. Effects run as spawned tasks (spec §2.1 — "a
/// driver executor turns each into a task"): a turn that blocks on a
/// permission/question reply keeps the message pump running, exactly
/// like the TS fire-and-forget `sdk.client.*` calls.
///
/// Every queued message is applied before the next draw, a frame is
/// drawn only after something was applied, and the loop sleeps until
/// the next message, finished effect or timer ([`state::next_tick_in`]): an idle TUI does
/// no work between keystrokes beyond the cursor blink.
async fn event_loop(
    app: &Arc<tokio::sync::Mutex<App>>,
    api: Arc<dyn ServerApi>,
    mut messages: tokio::sync::mpsc::UnboundedReceiver<Msg>,
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
) -> Result<Exit> {
    let title_disabled = app::terminal_title_disabled_from_env();
    let mut last_title: Option<String> = None;
    let mut pending = vec![Effect::Bootstrap { fatal: true }, Effect::PromptsRefresh];
    let start = Instant::now();
    let now_ms = || start.elapsed().as_millis() as u64;
    // What an effect brought back is drawn at once: with a dialog open no
    // cursor blinks, and nothing else would wake the loop.
    let finished = Arc::new(tokio::sync::Notify::new());

    loop {
        for effect in pending.drain(..) {
            let app = Arc::clone(app);
            let api = Arc::clone(&api);
            let finished = Arc::clone(&finished);
            tokio::spawn(async move {
                execute_effect(&app, api, effect).await;
                finished.notify_one();
            });
        }
        let wait_ms = {
            let mut app = app.lock().await;
            if app.ui.exit {
                break;
            }
            // Only reached after something was applied.
            draw(&mut app, terminal)?;
            apply_title(&app, title_disabled, &mut last_title)?;
            state::next_tick_in(&app, now_ms())
        };

        let timer = async {
            match wait_ms {
                Some(wait_ms) => tokio::time::sleep(Duration::from_millis(wait_ms)).await,
                None => std::future::pending().await,
            }
        };
        let first = tokio::select! {
            msg = messages.recv() => msg,
            () = timer => Some(Msg::Tick(start.elapsed())),
            () = finished.notified() => Some(Msg::Tick(start.elapsed())),
        };
        let Some(first) = first else {
            app.lock().await.exit(None);
            break;
        };
        let mut batch = vec![first];
        while batch.len() < 512 {
            match messages.try_recv() {
                Ok(msg) => batch.push(msg),
                Err(_) => break,
            }
        }
        let mut app = app.lock().await;
        // Timers (leader timeout, toasts) see the current time before any
        // key or event in the batch, ticking or not.
        if !matches!(batch[0], Msg::Tick(_)) {
            pending.extend(state::update(&mut app, Msg::Tick(start.elapsed())));
        }
        for msg in batch {
            pending.extend(state::update(&mut app, msg));
        }
    }

    let app = app.lock().await;
    Ok(Exit {
        epilogue: app::epilogue(&app),
        reason: app.ui.exit_reason.clone(),
    })
}

/// One frame — skipped while a child process owns the terminal; cleared
/// first when it just gave it back.
fn draw(
    app: &mut App,
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
) -> Result<()> {
    let _drawing = term::begin_draw();
    if term::suspended() {
        return Ok(());
    }
    if term::take_needs_clear() {
        // Not `terminal.clear()`: it queries the cursor position, which
        // can time out and abort. Clear the screen and drop the last
        // frame so the next draw repaints every cell.
        crossterm::execute!(
            io::stdout(),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
        )?;
        terminal.swap_buffers();
    }
    let completed = terminal.draw(|frame| {
        view(app, frame);
        app.ui.selection.paint(frame.buffer_mut());
    })?;
    // Keep the frame a selection copies from (only while one can exist).
    if app.ui.selection.tracking() {
        app.ui.selection.screen = Some(completed.buffer.clone());
    }
    Ok(())
}

/// One `provider.oauth.callback` outcome. Success refreshes providers
/// and models (`sync.bootstrap()`, `dialog-provider.tsx:278-279`; no
/// `instance.dispose()` — the server's provider runtime picks up new
/// credentials itself), then offers the model picker if the sign-in was
/// still on screen. A failed wait goes back to the method list; a
/// rejected paste only flags the dialog.
async fn oauth_settled(
    app: &Arc<tokio::sync::Mutex<App>>,
    api: Arc<dyn ServerApi>,
    provider_id: &str,
    flow: u64,
    result: Result<bool>,
    pasted: bool,
) {
    let offer_models = {
        let mut app = app.lock().await;
        match result {
            Ok(_) => {
                match crate::ui::dialogs::model::oauth_succeeded(&mut app, provider_id, flow) {
                    Some(offer_models) => offer_models,
                    // Already settled — a paste and the wait both succeed.
                    None => return,
                }
            }
            Err(error) => {
                if pasted {
                    crate::ui::dialogs::model::oauth_rejected(&mut app, flow);
                } else {
                    crate::ui::dialogs::model::oauth_failed(
                        &mut app,
                        provider_id,
                        flow,
                        &error,
                        false,
                    );
                }
                return;
            }
        }
    };
    Box::pin(execute_effect(app, api, Effect::Bootstrap { fatal: false })).await;
    let mut app = app.lock().await;
    if offer_models && app.ui.dialogs.is_empty() {
        crate::ui::dialogs::open(&mut app, crate::state::PendingDialog::Model);
    }
}

/// The formatted transcript of the route session — the
/// `session.copy`/`session.export` input (`session/index.tsx:923-1014`).
fn route_transcript(app: &App, options: &transcript::TranscriptOptions) -> Option<String> {
    let Route::Session { session_id, .. } = &app.state.route.data else {
        return None;
    };
    let session = app.state.sync.session(session_id)?;
    let messages = app
        .state
        .sync
        .message
        .get(session_id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let messages = messages
        .iter()
        .map(|info| {
            let parts = app
                .state
                .sync
                .part
                .get(match info {
                    alforria_schema::session_v1::V1Message::User { id, .. }
                    | alforria_schema::session_v1::V1Message::Assistant { id, .. } => id,
                })
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            transcript::MessageParts {
                info: info.clone(),
                parts: parts.to_vec(),
            }
        })
        .collect::<Vec<_>>();
    Some(transcript::format_transcript(
        session,
        &messages,
        options,
        &app.state.sync.provider,
    ))
}

/// `session.copy` (`session/index.tsx:916-947`): clipboard write of the
/// formatted transcript with the fixed success/failure toasts.
async fn copy_transcript(
    app: &Arc<tokio::sync::Mutex<App>>,
    options: transcript::TranscriptOptions,
) {
    let (text, clipboard) = {
        let app = app.lock().await;
        (
            route_transcript(&app, &options),
            clipboard::system_clipboard(),
        )
    };
    let copied = text.is_some_and(|text| clipboard.write(&text).is_ok());
    let mut app = app.lock().await;
    app.show_toast(Toast {
        title: None,
        variant: if copied {
            ToastVariant::Success
        } else {
            ToastVariant::Error
        },
        message: if copied {
            "Session transcript copied to clipboard!".to_string()
        } else {
            "Failed to copy session transcript".to_string()
        },
        duration_ms: 5000,
    });
}

/// `session.export` (`session/index.tsx:946-1020`): the export-options
/// confirm — `writeExport` + the `$EDITOR` open (the renderer suspends
/// around the child process).
async fn export_transcript(
    app: &Arc<tokio::sync::Mutex<App>>,
    filename: String,
    options: transcript::TranscriptOptions,
    open_without_saving: bool,
) {
    let text = {
        let app = app.lock().await;
        route_transcript(&app, &options)
    };
    let Some(text) = text else {
        return;
    };
    // `paths.cwd` — the export directory.
    let export_dir = std::env::current_dir()
        .ok()
        .unwrap_or_else(|| PathBuf::from("."));
    let cwd = {
        let app = app.lock().await;
        app.state
            .project
            .instance_path
            .worktree
            .clone()
            .filter(|worktree| worktree != "/")
            .or_else(|| app.state.project.instance_path.directory.clone())
    };
    let cwd = cwd
        .filter(|cwd| Path::new(cwd).exists())
        .map(PathBuf::from)
        .unwrap_or_else(|| export_dir.clone());

    if open_without_saving {
        let _ = edit_suspended(text, Some(cwd)).await;
        return;
    }

    let filename = filename.trim().to_string();
    let filepath = export_dir.join(&filename);
    let write_result = std::fs::write(&filepath, &text);
    let edited = edit_suspended(text, Some(cwd)).await;
    let mut app = app.lock().await;
    if write_result.is_err() {
        app.show_toast(Toast {
            title: None,
            variant: ToastVariant::Error,
            message: "Failed to export session".to_string(),
            duration_ms: 5000,
        });
        return;
    }
    if let Some(edited) = edited {
        let _ = std::fs::write(&filepath, edited);
    }
    app.show_toast(Toast {
        title: None,
        variant: ToastVariant::Success,
        message: format!("Session exported to {filename}"),
        duration_ms: 5000,
    });
}

/// `openEditor` with the terminal handed over (`editor.ts:40` suspends
/// the renderer): runs on a blocking thread so the runtime keeps going.
async fn edit_suspended(text: String, cwd: Option<PathBuf>) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        term::suspend(|| editor::open_editor(&text, cwd.as_deref()))
    })
    .await
    .ok()
    .flatten()
}

/// Where to read workflow runs from: the worktree, so a project's runs show
/// whichever subdirectory they were started in.
fn workflow_runs_location(app: &App) -> Location {
    let project = &app.state.project.instance_path;
    Location {
        directory: project
            .worktree
            .clone()
            .filter(|worktree| worktree != "/")
            .or_else(|| project.directory.clone()),
        workspace: None,
    }
}

fn workflow_error_toast(app: &mut App, error: impl std::fmt::Display) {
    app.show_toast(Toast {
        title: None,
        variant: ToastVariant::Error,
        message: error.to_string(),
        duration_ms: 5000,
    });
}

/// Execute one effect against the server seam. Effects that can block
/// on a user reply (the submit pipeline) release the app lock across
/// their awaits; the rest hold it for the duration.
pub async fn execute_effect(
    app: &Arc<tokio::sync::Mutex<App>>,
    api: Arc<dyn ServerApi>,
    effect: Effect,
) {
    match effect {
        Effect::Bootstrap { fatal } => {
            // Fetch, then apply under short locks: the UI and the live
            // events keep running while a slow endpoint answers.
            if let Err(error) = state::sync::bootstrap_shared(&**app, api.as_ref(), fatal).await {
                if fatal {
                    app.lock().await.exit(Some(format!("{error:#}")));
                }
            }
        }
        Effect::PromptsRefresh => {
            // The lock is released across the requests: the live events
            // keep flowing, and the reconcile accounts for them.
            let loc = {
                let mut app = app.lock().await;
                state::sync::prompts_fetch_begin(&mut app.state.sync);
                Location {
                    directory: None,
                    workspace: app.state.project.workspace.current.clone(),
                }
            };
            let (permissions, questions) =
                tokio::join!(api.permission_list(&loc), api.question_list(&loc));
            let effects = state::sync::prompts_fetched(
                &mut app.lock().await.state,
                permissions.ok(),
                questions.ok(),
            );
            for effect in effects {
                Box::pin(execute_effect(app, Arc::clone(&api), effect)).await;
            }
        }
        Effect::PermissionAutoReply {
            request_id,
            reply,
            metadata,
        } => {
            let loc = Location {
                directory: metadata.directory,
                workspace: metadata.workspace,
            };
            let _ = api.permission_reply(&loc, &request_id, reply, None).await;
        }
        Effect::LspStatusRefetch { workspace } => {
            let loc = Location {
                directory: None,
                workspace,
            };
            if let Ok(status) = api.lsp_status(&loc).await {
                let mut app = app.lock().await;
                app.state.sync.lsp = match status {
                    serde_json::Value::Array(items) => items,
                    _ => Vec::new(),
                };
            }
        }
        Effect::SessionFork {
            session_id,
            navigate,
        } => {
            let result = api
                .session_fork(&Location::default(), &session_id, None)
                .await;
            let mut app = app.lock().await;
            match result {
                Ok(session) => {
                    if navigate {
                        app.state.route.navigate(Route::Session {
                            session_id: session.id.clone(),
                            prompt: None,
                        });
                    }
                }
                Err(_) => {
                    app.show_toast(Toast {
                        title: None,
                        variant: ToastVariant::Error,
                        message: "Failed to fork session".to_string(),
                        duration_ms: 5000,
                    });
                }
            }
        }
        Effect::SuspendTerminal => {
            let _ = tokio::task::spawn_blocking(|| term::suspend(term::stop_process)).await;
        }
        Effect::SessionShare { session_id } => {
            let result = api.session_share(&Location::default(), &session_id).await;
            let mut app = app.lock().await;
            match result {
                Ok(session) => {
                    if let Some(share) = session.share {
                        // `copy()` (`session/index.tsx:468-473`): the
                        // toast reflects the clipboard result.
                        let toast = match clipboard::system_clipboard().write(&share.url) {
                            Ok(()) => Toast {
                                title: None,
                                variant: ToastVariant::Success,
                                message: "Share URL copied to clipboard!".to_string(),
                                duration_ms: 5000,
                            },
                            Err(_) => Toast {
                                title: None,
                                variant: ToastVariant::Error,
                                message: "Failed to copy URL to clipboard".to_string(),
                                duration_ms: 5000,
                            },
                        };
                        app.show_toast(toast);
                    }
                }
                Err(_) => {
                    app.show_toast(Toast {
                        title: None,
                        variant: ToastVariant::Error,
                        message: "Failed to share session".to_string(),
                        duration_ms: 5000,
                    });
                }
            }
        }
        Effect::SessionUnshare { session_id } => {
            let result = api.session_unshare(&Location::default(), &session_id).await;
            let mut app = app.lock().await;
            app.show_toast(match result {
                Ok(_) => Toast {
                    title: None,
                    variant: ToastVariant::Success,
                    message: "Session unshared successfully".to_string(),
                    duration_ms: 5000,
                },
                Err(_) => Toast {
                    title: None,
                    variant: ToastVariant::Error,
                    message: "Failed to unshare session".to_string(),
                    duration_ms: 5000,
                },
            });
        }
        Effect::SessionSummarize {
            session_id,
            provider_id,
            model_id,
        } => {
            let _ = api
                .session_summarize(&Location::default(), &session_id, &provider_id, &model_id)
                .await;
        }
        Effect::SessionAbort { session_id } => {
            let _ = api.session_abort(&Location::default(), &session_id).await;
        }
        Effect::SessionRevert {
            session_id,
            message_id,
        } => {
            let _ = api
                .session_revert(&Location::default(), &session_id, &message_id, None)
                .await;
        }
        Effect::SessionUnrevert { session_id } => {
            let _ = api
                .session_unrevert(&Location::default(), &session_id)
                .await;
        }
        Effect::PermissionReply {
            request_id,
            reply,
            message,
        } => {
            // `workspace: project.workspace.current()` on every reply
            // (permission.tsx:172, 185; question.tsx:48-62).
            let workspace = app.lock().await.state.project.workspace.current.clone();
            let loc = Location {
                directory: None,
                workspace,
            };
            let _ = api
                .permission_reply(&loc, &request_id, reply, message.as_deref())
                .await;
        }
        Effect::QuestionReply {
            request_id,
            answers,
        } => {
            let workspace = app.lock().await.state.project.workspace.current.clone();
            let loc = Location {
                directory: None,
                workspace,
            };
            let _ = api.question_reply(&loc, &request_id, answers).await;
        }
        Effect::QuestionReject { request_id } => {
            let workspace = app.lock().await.state.project.workspace.current.clone();
            let loc = Location {
                directory: None,
                workspace,
            };
            let _ = api.question_reject(&loc, &request_id).await;
        }
        Effect::SessionRename { session_id, title } => {
            let error = api
                .session_rename(&Location::default(), &session_id, &title)
                .await
                .err();
            if let Some(error) = error {
                let mut app = app.lock().await;
                app.show_toast(Toast {
                    title: None,
                    variant: ToastVariant::Error,
                    message: format!("{error:#}"),
                    duration_ms: 5000,
                });
            }
        }
        Effect::AuthSet { provider_id, key } => {
            let result = api.auth_set(&Location::default(), &provider_id, &key).await;
            {
                let mut app = app.lock().await;
                app.show_toast(match result {
                    Ok(_) => Toast {
                        title: None,
                        variant: ToastVariant::Success,
                        message: format!("Saved credential for {provider_id}"),
                        duration_ms: 5000,
                    },
                    Err(error) => Toast {
                        title: None,
                        variant: ToastVariant::Error,
                        message: format!("{error:#}"),
                        duration_ms: 5000,
                    },
                });
            }
            // `instance.dispose()` + `sync.bootstrap()`
            // (`dialog-provider.tsx:406-407`) — the connected-provider
            // state is credential-derived. Box::pin: the recursive async
            // call needs indirection.
            Box::pin(execute_effect(app, api, Effect::Bootstrap { fatal: false })).await;
        }
        Effect::CustomProviderSave {
            provider_id,
            base_url,
            api_key,
            models,
        } => {
            let mut body = serde_json::json!({ "baseURL": base_url });
            if let Some(key) = &api_key {
                body["apiKey"] = serde_json::json!(key);
            }
            if !models.is_empty() {
                body["models"] = serde_json::json!(models);
            }
            let result = api
                .custom_provider_save(&Location::default(), &provider_id, body)
                .await;
            let saved = crate::ui::dialogs::model::custom_provider_saved(
                &mut *app.lock().await,
                &provider_id,
                &base_url,
                api_key,
                result,
            );
            if saved {
                // The server reloaded its instances: the provider list, the
                // connected set and the models all moved.
                Box::pin(execute_effect(app, api, Effect::Bootstrap { fatal: false })).await;
            }
        }
        Effect::CustomProviderRemove { provider_id } => {
            let result = api
                .custom_provider_remove(&Location::default(), &provider_id)
                .await;
            {
                let mut app = app.lock().await;
                app.show_toast(match &result {
                    Ok(_) => Toast {
                        title: None,
                        variant: ToastVariant::Success,
                        message: format!("Removed {provider_id}"),
                        duration_ms: 5000,
                    },
                    Err(error) => Toast {
                        title: None,
                        variant: ToastVariant::Error,
                        message: format!("{error:#}"),
                        duration_ms: 5000,
                    },
                });
            }
            if result.is_ok() {
                Box::pin(execute_effect(app, api, Effect::Bootstrap { fatal: false })).await;
            }
        }
        Effect::AuthRemove { provider_id } => {
            let result = api.auth_remove(&Location::default(), &provider_id).await;
            let ok = result.is_ok();
            crate::ui::dialogs::model::signed_out(&mut *app.lock().await, &provider_id, &result);
            if ok {
                // The connected set and the model list are credential-derived.
                Box::pin(execute_effect(app, api, Effect::Bootstrap { fatal: false })).await;
            }
        }
        Effect::ProviderOauthAuthorize {
            provider_id,
            method,
            title,
        } => {
            let loc = Location::default();
            let flow = crate::ui::dialogs::model::oauth_begin(&mut *app.lock().await);
            let authorization = match api
                .provider_oauth_authorize(&loc, &provider_id, method)
                .await
            {
                Ok(authorization) => authorization,
                Err(error) => {
                    let mut app = app.lock().await;
                    crate::ui::dialogs::model::oauth_failed(
                        &mut app,
                        &provider_id,
                        flow,
                        &error,
                        true,
                    );
                    return;
                }
            };
            {
                let mut app = app.lock().await;
                let Some(url) = crate::ui::dialogs::model::oauth_authorized(
                    &mut app,
                    &provider_id,
                    method,
                    flow,
                    &title,
                    &authorization,
                ) else {
                    return;
                };
                app.browser.open(&url);
            }
            // `AutoMethod` onMount (`dialog-provider.tsx:263-282`): wait
            // for the provider's redirect. This task holds no lock while
            // it waits, so the UI (and a pasted code) stays live.
            let result = api
                .provider_oauth_callback(&loc, &provider_id, method, None)
                .await;
            oauth_settled(app, api, &provider_id, flow, result, false).await;
        }
        Effect::ProviderOauthCallback {
            provider_id,
            method,
            flow,
            code,
        } => {
            let result = api
                .provider_oauth_callback(&Location::default(), &provider_id, method, Some(&code))
                .await;
            oauth_settled(app, api, &provider_id, flow, result, true).await;
        }
        Effect::SessionDelete { session_id } => {
            let error = api
                .session_delete(&Location::default(), &session_id)
                .await
                .err();
            if let Some(error) = error {
                let mut app = app.lock().await;
                app.show_toast(Toast {
                    title: None,
                    variant: ToastVariant::Error,
                    message: format!("{error:#}"),
                    duration_ms: 5000,
                });
            }
        }
        Effect::McpToggle { name } => {
            // `dialog-mcp.tsx:49-66`: toggle then refresh the MCP
            // status from the server. A connect can take as long as the
            // MCP server does; the lock is not held across it.
            let action = {
                let mut app = app.lock().await;
                let app = &mut *app;
                app.state.local.mcp_toggle(&app.state.sync, &name)
            };
            let result = match &action {
                McpAction::Connect(name) => api.mcp_connect(&Location::default(), name).await,
                McpAction::Disconnect(name) => api.mcp_disconnect(&Location::default(), name).await,
            };
            if result.is_ok() {
                if let Ok(status) = api.mcp_status(&Location::default()).await {
                    app.lock().await.state.sync.mcp = object_of(status);
                }
            }
        }
        Effect::GlobalUpgrade { target } => {
            let _ = api.global_upgrade(&Location::default(), &target).await;
        }
        Effect::SessionMove {
            session_id,
            directory,
        } => {
            let _ = api
                .experimental_move_session(
                    &Location::default(),
                    MoveSession {
                        session_id: session_id.clone(),
                        destination: MoveSessionDestination {
                            directory: directory.clone(),
                        },
                        move_changes: None,
                    },
                )
                .await;
        }
        Effect::ProjectDirectories { project_id } => {
            // `dialog-move-session.tsx:60-78`.
            if let Ok(value) = api
                .project_directories(&Location::default(), &project_id)
                .await
            {
                let directories = match value {
                    serde_json::Value::Array(items) => items,
                    _ => Vec::new(),
                };
                let mut app = app.lock().await;
                app.ui.move_directories = Some(directories);
            }
        }

        Effect::SessionForkFromMessage {
            session_id,
            message_id,
            seed_prompt,
        } => {
            let result = api
                .session_fork(&Location::default(), &session_id, message_id.as_deref())
                .await;
            let mut app = app.lock().await;
            match result {
                Ok(forked) => {
                    // Seed the prompt from the forked message parts
                    // (dialog-message.tsx:38-51).
                    let prompt = if seed_prompt {
                        message_id
                            .as_deref()
                            .and_then(|id| app.state.sync.part.get(id))
                            .map(prompt_info_from_parts)
                    } else {
                        None
                    };
                    app.state.route.navigate(Route::Session {
                        session_id: forked.id.clone(),
                        prompt,
                    });
                }
                Err(error) => app.show_toast(Toast {
                    title: None,
                    variant: ToastVariant::Error,
                    message: format!("{error:#}"),
                    duration_ms: 5000,
                }),
            }
        }
        Effect::SessionExport {
            filename,
            thinking,
            tool_details,
            assistant_metadata,
            open_without_saving,
        } => {
            export_transcript(
                app,
                filename,
                transcript::TranscriptOptions {
                    thinking,
                    tool_details,
                    assistant_metadata,
                },
                open_without_saving,
            )
            .await;
        }
        Effect::SessionRefresh => {
            let query = {
                let app = app.lock().await;
                state::sync::session_list_query(&app.state.kv, &app.state.project)
            };
            let sessions =
                state::sync::fetch_sessions(api.as_ref(), &Location::default(), query).await;
            app.lock().await.state.sync.session = sessions;
        }
        Effect::SessionBackground { session_id } => {
            let _ = api
                .experimental_session_background(&Location::default(), &session_id)
                .await;
        }
        Effect::SessionCopyTranscript {
            thinking,
            tool_details,
            assistant_metadata,
        } => {
            copy_transcript(
                app,
                transcript::TranscriptOptions {
                    thinking,
                    tool_details,
                    assistant_metadata,
                },
            )
            .await;
        }
        Effect::SessionMount {
            session_id,
            previous_workspace,
        } => {
            // `createEffect` (`session/index.tsx:286-324`).
            let info = api.session_get(&Location::default(), &session_id).await;
            match info {
                Ok(info) => {
                    if info.workspace_id != previous_workspace {
                        app.lock().await.state.project.workspace.current =
                            info.workspace_id.clone();
                        // Non-fatal: the workspace may no longer exist —
                        // the session still renders, non-interactive.
                        let _ = state::sync::bootstrap_shared(&**app, api.as_ref(), false).await;
                    }
                    let _ =
                        state::sync::session_sync_shared(&**app, api.as_ref(), &session_id).await;
                    // `scroll.scrollBy(100_000)` — snap to bottom.
                    app.lock().await.ui.session_scroll.snap_to_bottom();
                    let goal = Effect::GoalRefresh {
                        session_id: session_id.clone(),
                    };
                    Box::pin(execute_effect(app, Arc::clone(&api), goal)).await;
                    let shells = Effect::ShellsRefresh {
                        session_id: session_id.clone(),
                        shell: None,
                    };
                    Box::pin(execute_effect(app, Arc::clone(&api), shells)).await;
                    // `Task`'s `onMount` sync (`session/index.tsx:2215-2328`).
                    let children = state::sync::unsynced_task_children(
                        &app.lock().await.state.sync,
                        &session_id,
                    );
                    futures::future::join_all(children.iter().map(|child| {
                        state::sync::session_sync_shared(&**app, api.as_ref(), child)
                    }))
                    .await;
                }
                Err(_) => {
                    let mut app = app.lock().await;
                    app.show_toast(Toast {
                        title: None,
                        variant: ToastVariant::Error,
                        message: format!("Session not found: {session_id}"),
                        duration_ms: 5000,
                    });
                    app.state.route.navigate(Route::Home { prompt: None });
                }
            }
        }
        Effect::SessionSearch { query } => {
            let filter = {
                let app = app.lock().await;
                state::sync::session_list_query(&app.state.kv, &app.state.project)
            };
            let list_query = state::session_search::list_query(&query, filter);
            if let Ok(mut sessions) = api.session_list(&Location::default(), list_query).await {
                sessions.sort_by(|a, b| a.id.cmp(&b.id));
                state::session_search::found(&mut *app.lock().await, &query, sessions);
            }
        }
        Effect::FindFiles { query, workspace } => {
            let loc = Location {
                directory: None,
                workspace,
            };
            let Ok(found) = api.fs_find(&loc, &query, 20).await else {
                return;
            };
            let directory = found
                .pointer("/location/directory")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let entries = found
                .get("data")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            Some(crate::state::prompt::FoundEntry {
                                path: item.get("path")?.as_str()?.to_string(),
                                is_directory: item.get("type").and_then(serde_json::Value::as_str)
                                    == Some("directory"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut app = app.lock().await;
            crate::state::prompt::files_found(&mut app, &query, &directory, entries);
        }
        Effect::ReviewCommits { location } => {
            let commits = api.vcs_commits(&location).await.unwrap_or_default();
            crate::state::prompt::review_commits_found(&mut *app.lock().await, &location, commits);
        }
        Effect::SessionStatusRefresh => {
            let workspace = app.lock().await.state.project.workspace.current.clone();
            let loc = Location {
                directory: None,
                workspace,
            };
            if let Ok(status) = api.session_status(&loc).await {
                app.lock().await.state.sync.session_status = status;
            }
        }
        Effect::SessionResync { session_id } => {
            app.lock().await.state.sync.full_synced.remove(&session_id);
            let _ = state::sync::session_sync_shared(&**app, api.as_ref(), &session_id).await;
        }
        Effect::GoalRefresh { session_id } => {
            // A failed read keeps what is shown: the next signal retries.
            if let Ok(goal) = api.session_goal(&Location::default(), &session_id).await {
                let goals = &mut app.lock().await.state.sync.goal;
                match goal {
                    Some(goal) => goals.insert(session_id, goal),
                    None => goals.remove(&session_id),
                };
            }
        }
        Effect::ShellsRefresh { session_id, shell } => {
            // As for the goal: a failed read keeps what is shown.
            let location = Location::default();
            let Ok(mut shells) = api.background_shells(&location, &session_id).await else {
                return;
            };
            if let Some(shell) = shell {
                if let Ok(read) = api.background_shell(&location, &session_id, &shell).await {
                    if let Some(slot) = shells.iter_mut().find(|item| item.id == read.id) {
                        *slot = read;
                    }
                }
            }
            let mut app = app.lock().await;
            ui::session::shells::apply(&mut app, session_id, shells);
        }
        Effect::ApprovalsRefresh => {
            let project = app.lock().await.state.project.project_id.clone();
            let read = match project {
                Some(project) => api.approvals(&project).await,
                None => Ok(Vec::new()),
            };
            let mut app = app.lock().await;
            match read {
                Ok(approvals) => {
                    app.state.sync.approvals = approvals;
                    app.version += 1;
                }
                Err(error) => app.show_toast(state::Toast {
                    title: None,
                    variant: state::ToastVariant::Error,
                    message: format!("Could not read the remembered approvals: {error}"),
                    duration_ms: 5000,
                }),
            }
        }
        Effect::ApprovalForget { id } => {
            if let Err(error) = api.approval_forget(&Location::default(), &id).await {
                app.lock().await.show_toast(state::Toast {
                    title: None,
                    variant: state::ToastVariant::Error,
                    message: format!("Could not forget the approval: {error}"),
                    duration_ms: 5000,
                });
            }
            Box::pin(execute_effect(app, api, Effect::ApprovalsRefresh)).await;
        }
        Effect::ShellKill {
            session_id,
            shell_id,
        } => {
            let killed = api
                .background_shell_kill(&Location::default(), &session_id, &shell_id)
                .await;
            if let Err(error) = killed {
                app.lock().await.show_toast(state::Toast {
                    title: None,
                    variant: state::ToastVariant::Error,
                    message: format!("Could not stop the background shell: {error}"),
                    duration_ms: 5000,
                });
            }
            let refresh = Effect::ShellsRefresh {
                session_id,
                shell: None,
            };
            Box::pin(execute_effect(app, api, refresh)).await;
        }
        Effect::WorkflowsRefresh { definitions } => {
            let location = workflow_runs_location(&*app.lock().await);
            let runs = api
                .workflow_runs(&location)
                .await
                .map_err(|error| error.to_string());
            let saved = if definitions {
                api.workflow_list(&Location::default()).await.ok()
            } else {
                None
            };
            let attention = ui::workflows::apply(&mut *app.lock().await, runs, saved);
            for effect in attention {
                Box::pin(execute_effect(app, Arc::clone(&api), effect)).await;
            }
        }
        Effect::WorkflowStart { name, script, args } => {
            let body = serde_json::json!({ "name": name, "script": script, "args": args });
            match api.workflow_start(&Location::default(), body).await {
                Ok(run) => {
                    {
                        let mut app = app.lock().await;
                        ui::workflows::open(&mut app, Some(&run.id));
                    }
                    let refresh = Effect::WorkflowsRefresh { definitions: false };
                    Box::pin(execute_effect(app, api, refresh)).await;
                }
                Err(error) => workflow_error_toast(&mut *app.lock().await, error),
            }
        }
        Effect::WorkflowAbort { run_id } => {
            if let Err(error) = api.workflow_abort(&Location::default(), &run_id).await {
                workflow_error_toast(&mut *app.lock().await, error);
            }
            let refresh = Effect::WorkflowsRefresh { definitions: false };
            Box::pin(execute_effect(app, api, refresh)).await;
        }
        Effect::WorkflowDelete { name } => {
            if let Err(error) = api.workflow_delete(&Location::default(), &name).await {
                workflow_error_toast(&mut *app.lock().await, error);
            }
            let refresh = Effect::WorkflowsRefresh { definitions: true };
            Box::pin(execute_effect(app, api, refresh)).await;
        }
        Effect::WorkflowEdit {
            name,
            original,
            scope,
            overwrite,
        } => {
            let Some(editor) = editor::configured_editor() else {
                workflow_error_toast(&mut *app.lock().await, "Set $EDITOR to edit workflows");
                return;
            };
            let cwd = {
                let app = app.lock().await;
                app.state
                    .project
                    .instance_path
                    .worktree
                    .clone()
                    .or_else(|| app.state.project.instance_path.directory.clone())
            };
            let seed = original.clone();
            let edited = tokio::task::spawn_blocking(move || {
                term::suspend(|| {
                    editor::open_file_with(&seed, &editor, cwd.map(PathBuf::from).as_deref(), "js")
                })
            })
            .await
            .ok()
            .flatten();
            let Some(script) = edited.filter(|script| *script != original) else {
                return;
            };
            let body = serde_json::json!({
                "name": name,
                "script": script,
                "scope": scope,
                "overwrite": overwrite,
            });
            match api.workflow_save(&Location::default(), body).await {
                Ok(saved) => {
                    let mut app = app.lock().await;
                    app.ui.workflows.selected = Some(ui::workflows::Selected::Saved(saved.name));
                    app.ui.workflows.focus = ui::workflows::Focus::List;
                }
                Err(error) => workflow_error_toast(&mut *app.lock().await, error),
            }
            let refresh = Effect::WorkflowsRefresh { definitions: true };
            Box::pin(execute_effect(app, api, refresh)).await;
        }
        Effect::SessionHydrate { session_id } => {
            let _ = state::sync::session_sync_shared(&**app, api.as_ref(), &session_id).await;
        }
        Effect::ClipboardWrite {
            text,
            success,
            failure,
        } => match clipboard::system_clipboard().write(&text) {
            Ok(()) => {
                if let Some(toast) = success {
                    let mut app = app.lock().await;
                    app.show_toast(toast);
                }
            }
            Err(_) => {
                if let Some(toast) = failure {
                    let mut app = app.lock().await;
                    app.show_toast(toast);
                }
            }
        },
        Effect::OpenUrl { url } => {
            // §6 N6: no browser from a TUI — the URL prints on exit.
            let mut app = app.lock().await;
            app.ui.opened_urls.push(url);
        }
        Effect::PromptPaste => {
            let pasted = crate::clipboard::system_clipboard().read();
            let mut app = app.lock().await;
            match pasted {
                Ok(crate::clipboard::ClipboardContent::Text(text)) => {
                    crate::state::prompt::paste_input_text(&mut app, &text);
                }
                Ok(crate::clipboard::ClipboardContent::Image { mime, data }) => {
                    crate::state::prompt::paste_attachment(
                        &mut app,
                        &crate::state::prompt::Attachment {
                            filename: Some("clipboard".to_string()),
                            filepath: None,
                            mime,
                            content: data,
                        },
                    );
                }
                Ok(crate::clipboard::ClipboardContent::Pdf { data }) => {
                    crate::state::prompt::paste_attachment(
                        &mut app,
                        &crate::state::prompt::Attachment {
                            filename: Some("clipboard".to_string()),
                            filepath: None,
                            mime: "application/pdf".to_string(),
                            content: data,
                        },
                    );
                }
                Err(_) => {}
            }
        }
        Effect::OpenPromptEditor { value } => {
            // `openEditor` suspends the renderer around the child
            // process (`editor.ts:40`).
            let cwd = {
                let app = app.lock().await;
                app.state
                    .project
                    .instance_path
                    .worktree
                    .clone()
                    .or_else(|| app.state.project.instance_path.directory.clone())
            };
            let edited = edit_suspended(value, cwd.map(PathBuf::from)).await;
            if let Some(content) = edited {
                let normalized = editor::normalize_prompt_content(&content);
                let mut app = app.lock().await;
                crate::state::prompt::apply_editor_content(&mut app, &normalized);
            }
        }
        Effect::PromptSubmit { payload } => {
            crate::state::prompt::run_submit(app, api.as_ref(), *payload).await;
        }
        Effect::Attention {
            title,
            message,
            notification,
            bell,
        } => {
            let app = app.lock().await;
            crate::attention::notify(
                &crate::attention::NotifyRequest {
                    title,
                    message,
                    notification,
                    bell,
                },
                &app.config.attention,
                app.attention.as_ref(),
            );
        }
    }
}

/// Text safe to place inside an OSC sequence. Session titles come from the
/// model and from other clients; a BEL or ESC in one would end the sequence
/// early and let the rest be read as terminal commands.
fn osc_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The terminal title effect (`app.tsx:455-478`): set on change, cleared
/// when disabled (OSC 2).
fn apply_title(app: &App, env_disabled: bool, last_title: &mut Option<String>) -> Result<()> {
    let title = app::terminal_title(app, env_disabled);
    if title == *last_title {
        return Ok(());
    }
    let sequence = match &title {
        Some(title) => format!("\x1b]2;{}\x07", osc_text(title)),
        None => "\x1b]2;\x07".to_string(),
    };
    write_ansi(&sequence)?;
    *last_title = title;
    Ok(())
}

fn write_ansi(sequence: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(sequence.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// `app.tsx:357-364`: reason → stderr + exit code 1; epilogue → stdout.
fn print_exit(exit: &Exit) {
    if let Some(reason) = &exit.reason {
        eprintln!("{reason}");
    }
    if let Some(epilogue) = &exit.epilogue {
        println!("{epilogue}");
    }
    if exit.reason.is_some() {
        // TS sets `process.exitCode = 1` and lets the process end; the
        // process is fully torn down here.
        std::process::exit(1);
    }
}

fn spawn_sse(source: Arc<dyn EventSource>, messages: tokio::sync::mpsc::UnboundedSender<Msg>) {
    let (bus_tx, mut bus_rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_event_loop(source, Arc::new(TokioClock::new()), bus_tx);
    tokio::spawn(async move {
        while let Some(batch) = bus_rx.recv().await {
            if messages.send(Msg::Bus(batch)).is_err() {
                return;
            }
        }
    });
}

/// The crossterm reader. It polls instead of blocking in `read` so it can
/// park while a child process (`$EDITOR`, a shell after ctrl+z) owns the
/// terminal: otherwise it would steal the child's keystrokes.
fn spawn_input_pump(messages: tokio::sync::mpsc::UnboundedSender<Msg>) {
    std::thread::spawn(move || {
        let mut pending = None;
        let mut long_burst_end = None;
        loop {
            if messages.is_closed() {
                return;
            }
            if term::park_if_paused() {
                continue;
            }
            let event = match pending.take() {
                Some(event) => event,
                None => {
                    match crossterm::event::poll(Duration::from_millis(50)) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(_) => return,
                    }
                    if term::paused() {
                        continue;
                    }
                    match crossterm::event::read() {
                        Ok(event) => event,
                        Err(_) => return,
                    }
                }
            };
            let msgs = match event {
                crossterm::event::Event::Key(key) if paste_burst::is_text(&key) => {
                    let Ok((burst, next)) = gather_burst(key) else {
                        return;
                    };
                    pending = next;
                    let continuing = long_burst_end
                        .is_some_and(|end: Instant| end.elapsed() < paste_burst::CONTINUATION);
                    long_burst_end = paste_burst::is_long(burst.len())
                        .then(Instant::now)
                        .or(long_burst_end.filter(|_| continuing));
                    match paste_burst::resolve(burst, continuing) {
                        paste_burst::Burst::Keys(keys) => keys.into_iter().map(Msg::Key).collect(),
                        paste_burst::Burst::Paste(text) => vec![Msg::Paste(text)],
                        paste_burst::Burst::Ignore => Vec::new(),
                    }
                }
                crossterm::event::Event::Key(key) => vec![Msg::Key(key)],
                crossterm::event::Event::Mouse(mouse) => vec![Msg::Mouse(mouse)],
                crossterm::event::Event::Resize(columns, rows) => vec![Msg::Resize(columns, rows)],
                // Bracketed paste (`prompt/index.tsx:1396-1420`).
                crossterm::event::Event::Paste(text) => vec![Msg::Paste(text)],
                _ => continue,
            };
            for msg in msgs {
                if messages.send(msg).is_err() {
                    return;
                }
            }
        }
    });
}

/// The text keys following `first` within [`paste_burst::GAP`] of each
/// other, plus the event that ended the burst if it was not a text key.
fn gather_burst(
    first: crossterm::event::KeyEvent,
) -> io::Result<(
    Vec<crossterm::event::KeyEvent>,
    Option<crossterm::event::Event>,
)> {
    let mut burst = vec![first];
    while crossterm::event::poll(paste_burst::GAP)? {
        match crossterm::event::read()? {
            crossterm::event::Event::Key(key) if paste_burst::is_text(&key) => burst.push(key),
            crossterm::event::Event::Key(key)
                if key.kind == crossterm::event::KeyEventKind::Release => {}
            event => return Ok((burst, Some(event))),
        }
    }
    Ok((burst, None))
}

/// SIGHUP: the terminal is gone — exit (`app.tsx:231-235`), whatever is on
/// screen (a synthesized key could land in a dialog). SIGTERM: restore
/// the terminal and exit at once, so a killed TUI never leaves the shell
/// in raw mode on the alternate screen.
#[cfg(unix)]
fn spawn_signals(messages: tokio::sync::mpsc::UnboundedSender<Msg>) {
    use tokio::signal::unix::{signal, SignalKind};
    if let Ok(mut sighup) = signal(SignalKind::hangup()) {
        tokio::spawn(async move {
            sighup.recv().await;
            let _ = messages.send(Msg::Hangup);
        });
    }
    // SIGUSR2 reloads the custom themes, as in TS.
    if let Ok(mut sigusr2) = signal(SignalKind::user_defined2()) {
        tokio::spawn(async move {
            while sigusr2.recv().await.is_some() {
                ui::theme::registry::refresh_custom_themes();
            }
        });
    }
    if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
        tokio::spawn(async move {
            sigterm.recv().await;
            term::restore();
            state::kv::flush_writes();
            std::process::exit(143);
        });
    }
}

#[cfg(not(unix))]
fn spawn_signals(_messages: tokio::sync::mpsc::UnboundedSender<Msg>) {}

/// Raw mode + alternate screen + optional mouse capture + the kitty
/// keyboard protocol (`app.tsx:186-213`), undone on drop, on panic and on
/// SIGTERM.
struct TerminalGuard;

impl TerminalGuard {
    fn enter(mouse: bool) -> Result<TerminalGuard> {
        let mouse = mouse && !mouse_disabled_from_env();
        term::install(mouse);
        term::enter(mouse)?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = write_ansi("\x1b]2;\x07");
        term::restore();
    }
}

/// `Flag.OPENCODE_DISABLE_MOUSE` (`app.tsx:202`).
fn mouse_disabled_from_env() -> bool {
    std::env::var("OPENCODE_DISABLE_MOUSE").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Terminal ownership, shared by the event loop (draws), the input pump
/// (reads) and the effects that hand the terminal to a child process.
mod term {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use crate::state::Msg;

    struct Control {
        mouse: bool,
        /// The terminal is in TUI mode (raw, alternate screen).
        entered: AtomicBool,
        /// The input pump must not read.
        paused: AtomicBool,
        /// The pump is parked (not inside `read`).
        parked: Mutex<bool>,
        parked_changed: Condvar,
        /// A child owns the terminal: draws are skipped.
        suspended: AtomicBool,
        /// Held across each draw, so a suspend never cuts one in half.
        drawing: Mutex<()>,
        /// The child scribbled on the screen: clear before the next draw.
        needs_clear: AtomicBool,
        /// Wakes the loop after a resume so it repaints.
        wake: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Msg>>>,
    }

    static CONTROL: OnceLock<Control> = OnceLock::new();

    fn control() -> Option<&'static Control> {
        CONTROL.get()
    }

    /// Install the shared state and the panic hook (once per process).
    pub fn install(mouse: bool) {
        let mut installed = false;
        CONTROL.get_or_init(|| {
            installed = true;
            Control {
                mouse,
                entered: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                parked: Mutex::new(false),
                parked_changed: Condvar::new(),
                suspended: AtomicBool::new(false),
                drawing: Mutex::new(()),
                needs_clear: AtomicBool::new(false),
                wake: Mutex::new(None),
            }
        });
        if installed {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // The message must land on the normal screen, readable.
                restore();
                previous(info);
            }));
        }
    }

    pub fn set_wake(wake: tokio::sync::mpsc::UnboundedSender<Msg>) {
        if let Some(control) = control() {
            *control.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake);
        }
    }

    fn mouse() -> bool {
        control().is_some_and(|control| control.mouse)
    }

    /// Put the terminal in TUI mode.
    pub fn enter(mouse: bool) -> io::Result<()> {
        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
        let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste);
        if mouse {
            crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture)?;
        }
        #[cfg(unix)]
        crossterm::execute!(
            io::stdout(),
            crossterm::event::PushKeyboardEnhancementFlags(
                crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        )?;
        if let Some(control) = control() {
            control.entered.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Undo [`enter`]; idempotent (drop, panic and SIGTERM may all run).
    pub fn restore() {
        if let Some(control) = control() {
            if !control.entered.swap(false, Ordering::SeqCst) {
                return;
            }
        }
        leave(mouse());
    }

    fn leave(mouse: bool) {
        let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableBracketedPaste);
        #[cfg(unix)]
        let _ = crossterm::execute!(io::stdout(), crossterm::event::PopKeyboardEnhancementFlags);
        if mouse {
            let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
        }
        let _ = crossterm::execute!(
            io::stdout(),
            crossterm::cursor::Show,
            crossterm::terminal::LeaveAlternateScreen
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }

    /// Hand the terminal to `f` (`$EDITOR`, ctrl+z): park the input pump,
    /// stop drawing, leave TUI mode; then restore and repaint from a
    /// cleared screen. Blocking — run it off the async workers. Without a
    /// TUI (tests) it just runs `f`.
    pub fn suspend<T>(f: impl FnOnce() -> T) -> T {
        let Some(control) = control().filter(|c| c.entered.load(Ordering::SeqCst)) else {
            return f();
        };
        control.suspended.store(true, Ordering::SeqCst);
        drop(control.drawing.lock().unwrap_or_else(|e| e.into_inner()));
        control.paused.store(true, Ordering::SeqCst);
        {
            // The pump parks within one poll interval; a dead pump never
            // does, so the wait is bounded.
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut parked = control.parked.lock().unwrap_or_else(|e| e.into_inner());
            while !*parked && Instant::now() < deadline {
                parked = control
                    .parked_changed
                    .wait_timeout(parked, Duration::from_millis(20))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        control.entered.store(false, Ordering::SeqCst);
        leave(control.mouse);

        let result = f();

        let _ = enter(control.mouse);
        control.needs_clear.store(true, Ordering::SeqCst);
        control.suspended.store(false, Ordering::SeqCst);
        control.paused.store(false, Ordering::SeqCst);
        control.parked_changed.notify_all();
        if let Some(wake) = control
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if let Ok((columns, rows)) = crossterm::terminal::size() {
                let _ = wake.send(Msg::Resize(columns, rows));
            }
        }
        result
    }

    /// Input-pump side of [`suspend`]: while paused, report parked and
    /// wait. Returns whether it parked.
    pub fn park_if_paused() -> bool {
        let Some(control) = control() else {
            return false;
        };
        if !control.paused.load(Ordering::SeqCst) {
            return false;
        }
        let mut parked = control.parked.lock().unwrap_or_else(|e| e.into_inner());
        *parked = true;
        control.parked_changed.notify_all();
        while control.paused.load(Ordering::SeqCst) {
            parked = control
                .parked_changed
                .wait_timeout(parked, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *parked = false;
        true
    }

    pub fn paused() -> bool {
        control().is_some_and(|control| control.paused.load(Ordering::SeqCst))
    }

    pub fn suspended() -> bool {
        control().is_some_and(|control| control.suspended.load(Ordering::SeqCst))
    }

    pub fn take_needs_clear() -> bool {
        control().is_some_and(|control| control.needs_clear.swap(false, Ordering::SeqCst))
    }

    pub fn begin_draw() -> Option<MutexGuard<'static, ()>> {
        control().map(|control| control.drawing.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// `terminal.suspend` (`app.tsx:870-879`): `SIGTSTP` the process
    /// group; `SIGCONT` resumes mid-`kill`.
    #[cfg(unix)]
    pub fn stop_process() {
        unsafe {
            libc::kill(0, libc::SIGTSTP);
        }
    }

    // No terminal suspend on Windows — the keybinding is already disabled
    // (`terminal_suspend_supported`).
    #[cfg(not(unix))]
    pub fn stop_process() {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn osc_text_drops_terminal_control_characters() {
        assert_eq!(
            super::osc_text("ok\x07\x1b]52;c;evil\x07 \ntitle"),
            "ok  ]52;c;evil   title"
        );
        assert_eq!(super::osc_text("plain – ünïcode"), "plain – ünïcode");
    }

    use async_trait::async_trait;
    use serde_json::Value;

    use crate::state;
    use crate::state::route::Route;
    use crate::state::{App, Args, Effect, ToastVariant};
    use crate::transport::api::{
        Location, MessageWithParts, MoveSession, ServerApi, SessionCommand, SessionCreate,
        SessionListQuery, SessionPrompt, SessionShell,
    };

    use super::*;

    #[test]
    fn fast_boot_env_flag_defaults_off() {
        std::env::remove_var("OPENCODE_FAST_BOOT");
        assert!(!crate::app::fast_boot_from_env());
        std::env::set_var("OPENCODE_FAST_BOOT", "1");
        assert!(crate::app::fast_boot_from_env());
        std::env::remove_var("OPENCODE_FAST_BOOT");
    }

    #[test]
    fn fast_boot_overlay_stays_hidden_when_ready_is_immediate() {
        let mut app = App::new(crate::config::TuiConfig::default(), Args::default(), None);
        state::update(&mut app, state::Msg::Tick(Default::default()));
        assert!(!app.ui.startup_loading.visible());
    }

    /// A `FakeApi` scripting the fork endpoint and (optionally) failing
    /// the first bootstrap call (spec §8.1), plus the provider OAuth
    /// endpoints.
    struct FakeApi {
        fork_result: Result<alforria_schema::session_v1::V1SessionInfo, String>,
        fail_bootstrap: bool,
        /// `provider.oauth.authorize`'s result.
        oauth_authorize: Result<Value, String>,
        /// A pasted code equal to this succeeds and releases the waiting
        /// no-code callback, as the server does; other codes are rejected.
        oauth_good_code: &'static str,
        /// What the waiting no-code callback resolves with once released.
        oauth_wait: std::sync::Mutex<Result<bool, String>>,
        oauth_release: tokio::sync::Notify,
        /// Every callback's code (`None` for the waiting call).
        oauth_calls: std::sync::Mutex<Vec<Option<String>>>,
        /// `path.get` calls — one per bootstrap attempt.
        bootstraps: std::sync::atomic::AtomicUsize,
        /// `auth.remove` calls.
        removed: std::sync::Mutex<Vec<String>>,
        /// What `permission.list` / `question.list` return.
        permissions: Vec<alforria_schema::permission_v1::PermissionV1Request>,
        questions: Vec<alforria_schema::question_v1::QuestionV1Request>,
        /// `permission.reply` calls — `(request id, reply)`.
        replied: std::sync::Mutex<Vec<(String, alforria_schema::permission_v1::PermissionV1Reply)>>,
        /// What `session.status` returns.
        status:
            std::collections::BTreeMap<String, alforria_schema::session_status::SessionStatusInfo>,
    }

    impl Default for FakeApi {
        fn default() -> Self {
            FakeApi {
                fork_result: Ok(forked_session()),
                fail_bootstrap: false,
                oauth_authorize: Ok(Value::Null),
                oauth_good_code: "good-code",
                oauth_wait: std::sync::Mutex::new(Ok(true)),
                oauth_release: tokio::sync::Notify::new(),
                oauth_calls: std::sync::Mutex::new(Vec::new()),
                bootstraps: std::sync::atomic::AtomicUsize::new(0),
                removed: std::sync::Mutex::new(Vec::new()),
                permissions: Vec::new(),
                questions: Vec::new(),
                replied: std::sync::Mutex::new(Vec::new()),
                status: std::collections::BTreeMap::new(),
            }
        }
    }

    #[async_trait]
    impl ServerApi for FakeApi {
        async fn path_get(&self, _loc: &Location) -> Result<Value> {
            self.bootstraps
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_bootstrap {
                return Err(anyhow::anyhow!("connect refused"));
            }
            unreachable!("not under test")
        }
        async fn session_fork(
            &self,
            _loc: &Location,
            _session_id: &str,
            _message_id: Option<&str>,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            let mut result = self.fork_result.clone().map_err(|e| anyhow::anyhow!(e))?;
            result.id = "ses_forked".into();
            Ok(result)
        }
        async fn project_current(&self, _loc: &Location) -> Result<Value> {
            if self.fail_bootstrap {
                return Err(anyhow::anyhow!("connect refused"));
            }
            unreachable!("not under test")
        }
        async fn project_directories(&self, _loc: &Location, _project_id: &str) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_workspace_list(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_workspace_status(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn config_providers(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn config_get(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn provider_list(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn provider_auth(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn app_agents(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn command_list(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn lsp_status(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn mcp_status(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn mcp_connect(&self, _loc: &Location, _name: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn mcp_disconnect(&self, _loc: &Location, _name: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn formatter_status(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn vcs_get(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_capabilities(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_console(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_resource_list(&self, _loc: &Location) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_session_background(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn sync_start(&self, _loc: &Location) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn global_upgrade(&self, _loc: &Location, _target: &str) -> Result<Value> {
            unreachable!("not under test")
        }
        async fn experimental_move_session(
            &self,
            _loc: &Location,
            _req: MoveSession,
        ) -> Result<()> {
            unreachable!("not under test")
        }
        async fn session_list(
            &self,
            _loc: &Location,
            _query: SessionListQuery,
        ) -> Result<Vec<alforria_schema::session_v1::V1SessionInfo>> {
            unreachable!("not under test")
        }
        async fn session_get(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_messages(
            &self,
            _loc: &Location,
            _session_id: &str,
            _limit: Option<u64>,
        ) -> Result<Vec<MessageWithParts>> {
            unreachable!("not under test")
        }
        async fn session_todo(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<Vec<alforria_schema::session_todo::TodoInfo>> {
            unreachable!("not under test")
        }
        async fn session_diff(
            &self,
            _loc: &Location,
            _session_id: &str,
            _message_id: Option<&str>,
        ) -> Result<Vec<alforria_schema::file_diff::SnapshotFileDiff>> {
            unreachable!("not under test")
        }
        async fn session_create(
            &self,
            _loc: &Location,
            _req: SessionCreate,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_prompt(
            &self,
            _loc: &Location,
            _session_id: &str,
            _req: SessionPrompt,
        ) -> Result<MessageWithParts> {
            unreachable!("not under test")
        }
        async fn session_command(
            &self,
            _loc: &Location,
            _session_id: &str,
            _req: SessionCommand,
        ) -> Result<MessageWithParts> {
            unreachable!("not under test")
        }
        async fn session_shell(
            &self,
            _loc: &Location,
            _session_id: &str,
            _req: SessionShell,
        ) -> Result<MessageWithParts> {
            unreachable!("not under test")
        }
        async fn session_abort(&self, _loc: &Location, _session_id: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn session_revert(
            &self,
            _loc: &Location,
            _session_id: &str,
            _message_id: &str,
            _part_id: Option<&str>,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_unrevert(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_summarize(
            &self,
            _loc: &Location,
            _session_id: &str,
            _provider_id: &str,
            _model_id: &str,
        ) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn session_share(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_unshare(
            &self,
            _loc: &Location,
            _session_id: &str,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_rename(
            &self,
            _loc: &Location,
            _session_id: &str,
            _title: &str,
        ) -> Result<alforria_schema::session_v1::V1SessionInfo> {
            unreachable!("not under test")
        }
        async fn session_delete(&self, _loc: &Location, _session_id: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn session_status(
            &self,
            _loc: &Location,
        ) -> Result<
            std::collections::BTreeMap<String, alforria_schema::session_status::SessionStatusInfo>,
        > {
            Ok(self.status.clone())
        }
        async fn permission_list(
            &self,
            _loc: &Location,
        ) -> Result<Vec<alforria_schema::permission_v1::PermissionV1Request>> {
            Ok(self.permissions.clone())
        }
        async fn question_list(
            &self,
            _loc: &Location,
        ) -> Result<Vec<alforria_schema::question_v1::QuestionV1Request>> {
            Ok(self.questions.clone())
        }
        async fn permission_reply(
            &self,
            _loc: &Location,
            request_id: &str,
            reply: alforria_schema::permission_v1::PermissionV1Reply,
            _message: Option<&str>,
        ) -> Result<bool> {
            self.replied
                .lock()
                .unwrap()
                .push((request_id.to_string(), reply));
            Ok(true)
        }
        async fn question_reply(
            &self,
            _loc: &Location,
            _request_id: &str,
            _answers: Vec<alforria_schema::question_v1::QuestionV1Answer>,
        ) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn question_reject(&self, _loc: &Location, _request_id: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn auth_set(&self, _loc: &Location, _provider_id: &str, _key: &str) -> Result<bool> {
            unreachable!("not under test")
        }
        async fn auth_remove(&self, _loc: &Location, provider_id: &str) -> Result<bool> {
            self.removed.lock().unwrap().push(provider_id.to_string());
            Ok(true)
        }
        async fn provider_oauth_authorize(
            &self,
            _loc: &Location,
            _provider_id: &str,
            _method: usize,
        ) -> Result<Value> {
            self.oauth_authorize.clone().map_err(|e| anyhow::anyhow!(e))
        }
        async fn provider_oauth_callback(
            &self,
            _loc: &Location,
            _provider_id: &str,
            _method: usize,
            code: Option<&str>,
        ) -> Result<bool> {
            self.oauth_calls
                .lock()
                .unwrap()
                .push(code.map(str::to_string));
            match code {
                Some(code) if code == self.oauth_good_code => {
                    self.oauth_release.notify_one();
                    Ok(true)
                }
                Some(_) => Err(anyhow::anyhow!(
                    "{}",
                    r#"server error: 400: {"name":"ProviderAuthOauthCallbackFailed","data":{}}"#
                )),
                None => {
                    self.oauth_release.notified().await;
                    self.oauth_wait
                        .lock()
                        .unwrap()
                        .clone()
                        .map_err(|e| anyhow::anyhow!(e))
                }
            }
        }
    }

    fn forked_session() -> alforria_schema::session_v1::V1SessionInfo {
        alforria_schema::session_v1::V1SessionInfo {
            id: "ses_x".into(),
            slug: "x".into(),
            project_id: "prj".into(),
            workspace_id: None,
            directory: "/x".into(),
            path: None,
            parent_id: None,
            summary: None,
            cost: None,
            tokens: None,
            share: None,
            title: "X".into(),
            agent: None,
            model: None,
            version: "1".into(),
            metadata: None,
            time: alforria_schema::session_v1::V1SessionTime {
                created: 1,
                updated: 1,
                compacting: None,
                archived: None,
            },
            permission: None,
            revert: None,
        }
    }

    fn fake_app() -> App {
        App::new(crate::config::TuiConfig::default(), Args::default(), None)
    }

    /// After an SSE reconnect the statuses missed while offline are
    /// re-read: a session that went busy meanwhile shows busy.
    #[tokio::test]
    async fn reconnect_refetches_the_session_status() {
        let app = Arc::new(tokio::sync::Mutex::new(fake_app()));
        let api: Arc<dyn ServerApi> = Arc::new(FakeApi {
            status: [(
                "ses_a".to_string(),
                alforria_schema::session_status::SessionStatusInfo::Busy,
            )]
            .into_iter()
            .collect(),
            ..FakeApi::default()
        });
        let connected = || {
            crate::transport::events::parse_global_frame(
                r#"{"payload":{"id":"evt_1","type":"server.connected","properties":{}}}"#,
            )
            .expect("frame")
        };
        let first = state::update(&mut *app.lock().await, Msg::Bus(vec![connected()]));
        assert_eq!(first, vec![Effect::PromptsRefresh], "first connect");
        let again = state::update(&mut *app.lock().await, Msg::Bus(vec![connected()]));
        assert!(again.contains(&Effect::SessionStatusRefresh), "{again:?}");
        execute_effect(&app, Arc::clone(&api), Effect::SessionStatusRefresh).await;
        assert_eq!(
            app.lock().await.state.sync.session_status.get("ses_a"),
            Some(&alforria_schema::session_status::SessionStatusInfo::Busy)
        );
    }

    #[tokio::test]
    async fn session_fork_effect_navigates_on_success() {
        let app = Arc::new(tokio::sync::Mutex::new(fake_app()));
        let api: Arc<dyn ServerApi> = Arc::new(FakeApi {
            fork_result: Ok(forked_session()),
            fail_bootstrap: false,
            ..FakeApi::default()
        });
        execute_effect(
            &app,
            api,
            Effect::SessionFork {
                session_id: "ses_a".into(),
                navigate: true,
            },
        )
        .await;
        let app = app.lock().await;
        assert_eq!(
            app.state.route.data,
            Route::Session {
                session_id: "ses_forked".into(),
                prompt: None,
            }
        );
        assert!(app.ui.toasts.is_empty());
    }

    #[tokio::test]
    async fn session_fork_effect_toasts_on_failure() {
        let app = Arc::new(tokio::sync::Mutex::new(fake_app()));
        let api: Arc<dyn ServerApi> = Arc::new(FakeApi {
            fork_result: Err("fork failed".into()),
            fail_bootstrap: false,
            ..FakeApi::default()
        });
        execute_effect(
            &app,
            api,
            Effect::SessionFork {
                session_id: "ses_a".into(),
                navigate: true,
            },
        )
        .await;
        let app = app.lock().await;
        assert_eq!(
            app.state.route.data,
            Route::Home { prompt: None },
            "no navigation on failure"
        );
        assert_eq!(app.ui.toasts.len(), 1);
        assert_eq!(app.ui.toasts[0].variant, ToastVariant::Error);
        assert_eq!(app.ui.toasts[0].message, "Failed to fork session");
    }

    fn waiting_permission(id: &str) -> alforria_schema::permission_v1::PermissionV1Request {
        alforria_schema::permission_v1::PermissionV1Request {
            id: id.into(),
            session_id: "ses_a".into(),
            permission: "bash".into(),
            patterns: vec!["bun run db:migrate".into()],
            metadata: Default::default(),
            always: vec!["*".into()],
            tool: None,
        }
    }

    #[tokio::test]
    async fn attaching_shows_prompts_that_were_already_waiting() {
        // A session stuck on a permission/question before the TUI attached
        // shows it: the listing lands in the store the prompts read.
        let app = Arc::new(tokio::sync::Mutex::new(fake_app()));
        let api: Arc<dyn ServerApi> = Arc::new(FakeApi {
            permissions: vec![waiting_permission("per_1")],
            questions: vec![alforria_schema::question_v1::QuestionV1Request {
                id: "que_1".into(),
                session_id: "ses_b".into(),
                questions: vec![],
                tool: None,
            }],
            ..FakeApi::default()
        });
        execute_effect(&app, Arc::clone(&api), Effect::PromptsRefresh).await;
        let app = app.lock().await;
        assert_eq!(app.state.sync.permission["ses_a"][0].id, "per_1");
        assert_eq!(app.state.sync.question["ses_b"][0].id, "que_1");
    }

    #[tokio::test]
    async fn auto_mode_answers_the_waiting_permissions() {
        let mut fake = fake_app();
        fake.state.permission_mode = crate::state::PermissionMode::Auto;
        let app = Arc::new(tokio::sync::Mutex::new(fake));
        let fake_api = Arc::new(FakeApi {
            permissions: vec![waiting_permission("per_1")],
            ..FakeApi::default()
        });
        let api: Arc<dyn ServerApi> = fake_api.clone();
        execute_effect(&app, api, Effect::PromptsRefresh).await;
        assert!(app.lock().await.state.sync.permission.is_empty());
        assert_eq!(
            *fake_api.replied.lock().unwrap(),
            vec![(
                "per_1".to_string(),
                alforria_schema::permission_v1::PermissionV1Reply::Once
            )]
        );
    }

    #[tokio::test]
    async fn bootstrap_fatal_failure_exits_with_reason() {
        // `app.tsx:546-551`: a fatal phase-1 error exits the TUI with the
        // error as the exit reason.
        let app = Arc::new(tokio::sync::Mutex::new(fake_app()));
        let api: Arc<dyn ServerApi> = Arc::new(FakeApi {
            fork_result: Ok(forked_session()),
            fail_bootstrap: true,
            ..FakeApi::default()
        });
        execute_effect(&app, api, Effect::Bootstrap { fatal: true }).await;
        let app = app.lock().await;
        assert!(app.ui.exit);
        assert!(app
            .ui
            .exit_reason
            .as_deref()
            .expect("reason")
            .contains("connect refused"));
    }

    // ------------------------------------------------- provider oauth

    const AUTH_URL: &str =
        "https://console.test/cli?redirect_uri=http%3A%2F%2F127.0.0.1%3A4242%2Fcallback&state=s";

    fn oauth_api(method: &str) -> Arc<FakeApi> {
        Arc::new(FakeApi {
            // The post-sign-in bootstrap fails fast; only its attempt counts.
            fail_bootstrap: true,
            oauth_authorize: Ok(serde_json::json!({
                "url": AUTH_URL,
                "method": method,
                "instructions": "Finish signing in in the browser tab that opened.",
            })),
            ..FakeApi::default()
        })
    }

    fn oauth_app() -> (
        Arc<tokio::sync::Mutex<App>>,
        Arc<crate::browser::RecordingBrowser>,
    ) {
        let mut app = fake_app();
        let browser = Arc::new(crate::browser::RecordingBrowser::default());
        app.browser = browser.clone();
        (Arc::new(tokio::sync::Mutex::new(app)), browser)
    }

    fn authorize_effect() -> Effect {
        Effect::ProviderOauthAuthorize {
            provider_id: "libertai".into(),
            method: 0,
            title: "Sign in with LibertAI".into(),
        }
    }

    /// Run the authorize effect on its own task (it waits on the no-code
    /// callback) until its sign-in dialog is up; returns the task and the
    /// dialog's flow id.
    async fn start_oauth(
        app: &Arc<tokio::sync::Mutex<App>>,
        api: &Arc<FakeApi>,
    ) -> (tokio::task::JoinHandle<()>, u64) {
        let task = {
            let (app, api) = (app.clone(), api.clone() as Arc<dyn ServerApi>);
            tokio::spawn(async move { execute_effect(&app, api, authorize_effect()).await })
        };
        for _ in 0..200 {
            if let Some(crate::state::PendingDialog::ProviderOauth { flow, .. }) =
                app.lock().await.ui.dialogs.top_kind()
            {
                return (task, *flow);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the sign-in dialog never opened");
    }

    fn paste_effect(flow: u64, code: &str) -> Effect {
        Effect::ProviderOauthCallback {
            provider_id: "libertai".into(),
            method: 0,
            flow,
            code: code.into(),
        }
    }

    #[tokio::test]
    async fn oauth_auto_shows_the_url_opens_the_browser_and_waits() {
        let (app, browser) = oauth_app();
        let api = oauth_api("auto");
        let (task, _) = start_oauth(&app, &api).await;
        {
            let app = app.lock().await;
            let Some(crate::state::PendingDialog::ProviderOauth {
                url,
                title,
                auto,
                instructions,
                ..
            }) = app.ui.dialogs.top_kind()
            else {
                unreachable!()
            };
            assert_eq!(url, AUTH_URL);
            assert_eq!(title, "Sign in with LibertAI");
            assert!(*auto);
            assert!(instructions.starts_with("Finish signing in"));
        }
        assert_eq!(browser.opened.lock().unwrap().clone(), vec![AUTH_URL]);
        // The no-code callback is in flight and the UI isn't blocked on it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!task.is_finished());
        assert_eq!(api.oauth_calls.lock().unwrap().clone(), vec![None]);

        // The browser redirect lands: the wait resolves.
        api.oauth_release.notify_one();
        task.await.unwrap();
        let app = app.lock().await;
        assert_eq!(app.ui.toasts[0].variant, ToastVariant::Success);
        assert_eq!(app.ui.toasts[0].message, "Signed in to libertai");
        assert_eq!(
            api.bootstraps.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "providers and models refresh once"
        );
        assert!(matches!(
            app.ui.dialogs.top_kind(),
            Some(crate::state::PendingDialog::Model)
        ));
        assert_eq!(app.ui.oauth_flow, None);
    }

    #[tokio::test]
    async fn oauth_pasted_code_finishes_the_flow_once() {
        let (app, _) = oauth_app();
        let api = oauth_api("auto");
        let (task, flow) = start_oauth(&app, &api).await;

        // A rejected paste flags the dialog; the wait goes on.
        execute_effect(&app, api.clone(), paste_effect(flow, "wrong")).await;
        {
            let app = app.lock().await;
            assert!(matches!(
                app.ui.dialogs.top_kind(),
                Some(crate::state::PendingDialog::ProviderOauth { rejected: true, .. })
            ));
            assert!(app.ui.toasts.is_empty());
        }
        assert!(!task.is_finished());

        // An accepted paste settles it — and wakes the wait, which then
        // finds the flow settled and does nothing more.
        execute_effect(&app, api.clone(), paste_effect(flow, "good-code")).await;
        task.await.unwrap();
        let app = app.lock().await;
        assert_eq!(app.ui.toasts.len(), 1);
        assert_eq!(app.ui.toasts[0].message, "Signed in to libertai");
        assert_eq!(api.bootstraps.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            app.ui.dialogs.top_kind(),
            Some(crate::state::PendingDialog::Model)
        ));
    }

    #[tokio::test]
    async fn oauth_failed_wait_offers_retry_or_api_key() {
        let (app, _) = oauth_app();
        let api = oauth_api("auto");
        *api.oauth_wait.lock().unwrap() = Err(
            r#"server error: 400: {"name":"ProviderAuthOauthCallbackFailed","data":{}}"#.into(),
        );
        let (task, _) = start_oauth(&app, &api).await;
        api.oauth_release.notify_one();
        task.await.unwrap();
        let app = app.lock().await;
        assert_eq!(app.ui.toasts[0].variant, ToastVariant::Error);
        assert_eq!(
            app.ui.toasts[0].message,
            "Sign-in failed. Try again, or use an API key."
        );
        assert_eq!(
            app.ui.dialogs.top_kind(),
            Some(&crate::state::PendingDialog::ProviderAuthMethod {
                provider_id: "libertai".into()
            })
        );
        assert_eq!(api.bootstraps.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn oauth_wait_failing_after_dismissal_stays_quiet() {
        let (app, _) = oauth_app();
        let api = oauth_api("auto");
        *api.oauth_wait.lock().unwrap() = Err("timed out".into());
        let (task, _) = start_oauth(&app, &api).await;
        crate::ui::dialogs::clear(&mut *app.lock().await);
        api.oauth_release.notify_one();
        task.await.unwrap();
        let app = app.lock().await;
        assert!(app.ui.toasts.is_empty());
        assert!(app.ui.dialogs.is_empty());
        assert_eq!(app.ui.oauth_flow, None);
    }

    #[tokio::test]
    async fn oauth_code_method_is_a_paste_prompt_only() {
        let (app, browser) = oauth_app();
        let api = oauth_api("code");
        execute_effect(&app, api.clone(), authorize_effect()).await;
        let flow = {
            let app = app.lock().await;
            let Some(crate::state::PendingDialog::ProviderOauth { auto, flow, .. }) =
                app.ui.dialogs.top_kind()
            else {
                panic!("no sign-in dialog");
            };
            assert!(!auto);
            *flow
        };
        assert!(browser.opened.lock().unwrap().is_empty());
        assert!(
            api.oauth_calls.lock().unwrap().is_empty(),
            "no waiting call"
        );

        execute_effect(&app, api.clone(), paste_effect(flow, "good-code")).await;
        assert_eq!(
            api.oauth_calls.lock().unwrap().clone(),
            vec![Some("good-code".to_string())]
        );
        assert_eq!(
            app.lock().await.ui.toasts[0].message,
            "Signed in to libertai"
        );
    }

    #[tokio::test]
    async fn oauth_authorize_failure_returns_to_the_method_list() {
        let (app, _) = oauth_app();
        let api = Arc::new(FakeApi {
            oauth_authorize: Err("server error: 500: defect".into()),
            ..FakeApi::default()
        });
        execute_effect(&app, api, authorize_effect()).await;
        let app = app.lock().await;
        assert_eq!(app.ui.toasts[0].variant, ToastVariant::Error);
        assert!(app.ui.toasts[0].message.contains("defect"));
        assert!(matches!(
            app.ui.dialogs.top_kind(),
            Some(crate::state::PendingDialog::ProviderAuthMethod { .. })
        ));
    }

    #[tokio::test]
    async fn auth_remove_signs_out_and_refreshes() {
        let (app, _) = oauth_app();
        let api = oauth_api("auto");
        execute_effect(
            &app,
            api.clone(),
            Effect::AuthRemove {
                provider_id: "libertai".into(),
            },
        )
        .await;
        assert_eq!(api.removed.lock().unwrap().clone(), vec!["libertai"]);
        assert_eq!(api.bootstraps.load(std::sync::atomic::Ordering::SeqCst), 1);
        let app = app.lock().await;
        assert_eq!(app.ui.toasts[0].variant, ToastVariant::Success);
        assert_eq!(app.ui.toasts[0].message, "Signed out of libertai");
    }
}
