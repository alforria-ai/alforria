//! Background shells on the session screen (an alforria extension): what the
//! agent left running with bash's `background` option — in the sidebar,
//! docked above the prompt without it, and in a dialog (`/shells`) that shows
//! a shell's output and stops it.

use alforria_schema::event_manifest::Event;
use alforria_schema::session_v1::V1Part;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::state::route::Route;
use crate::state::{App, Effect, PendingDialog};
use crate::transport::api::Shell;
use crate::ui::dialogs::primitives::{self, SelectOption};
use crate::ui::locale;
use crate::ui::theme::Theme;

/// The server announces starts and ends with `shells.changed`, which is not
/// in the frozen event union this client decodes: while one runs, re-read.
const POLL_MS: u64 = 2_000;
/// The most shells listed above the prompt.
const DOCKED_ROWS: usize = 3;
/// The most of a command a row shows.
const COMMAND: usize = 60;
/// The output lines the dialog shows.
const OUTPUT_ROWS: usize = 14;

impl Shell {
    fn running(&self) -> bool {
        self.status == "running"
    }

    fn state(&self) -> String {
        match (self.status.as_str(), self.exit) {
            ("running", _) => format!("running {}", age(self.started_at)),
            ("exited", Some(code)) => format!("exited with code {code}"),
            ("exited", None) => "ended by a signal".to_string(),
            (other, _) => other.to_string(),
        }
    }
}

fn age(started_at: u64) -> String {
    let now = crate::state::sync::now_epoch_ms() as u64;
    let minutes = now.saturating_sub(started_at) / 60_000;
    match minutes {
        0 => "<1m".to_string(),
        1..=59 => format!("{minutes}m"),
        _ => format!("{}h {}m", minutes / 60, minutes % 60),
    }
}

fn one_line(command: &str) -> String {
    let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    locale::truncate(&line, COMMAND)
}

fn shells<'a>(app: &'a App, session_id: &str) -> &'a [Shell] {
    app.state
        .sync
        .shells
        .get(session_id)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn find<'a>(app: &'a App, session_id: &str, shell_id: &str) -> Option<&'a Shell> {
    shells(app, session_id)
        .iter()
        .find(|shell| shell.id == shell_id)
}

pub fn is_running(app: &App, session_id: &str, shell_id: &str) -> bool {
    find(app, session_id, shell_id).is_some_and(Shell::running)
}

// ------------------------------------------------------------------- data

fn open_session(app: &App) -> Option<&String> {
    match &app.state.route.data {
        Route::Session { session_id, .. } => Some(session_id),
        _ => None,
    }
}

/// The shell whose dialog is open.
fn shown(app: &App) -> Option<String> {
    match app.ui.dialogs.top_kind() {
        Some(PendingDialog::Shell { shell_id, .. }) => Some(shell_id.clone()),
        _ => None,
    }
}

fn refresh(app: &App) -> Option<Effect> {
    Some(Effect::ShellsRefresh {
        session_id: open_session(app)?.clone(),
        shell: shown(app),
    })
}

/// A shell may have been started or have ended: the session went busy or
/// idle, or a tool call that has to do with shells has settled.
pub fn on_bus_event(app: &App, event: &Event) -> Option<Effect> {
    use alforria_schema::session_v1::V1ToolState;
    let session_id = open_session(app)?;
    let relevant = match event {
        Event::SessionStatus(status) => status.session_id == *session_id,
        Event::MessagePartUpdated(data) => match &data.part {
            V1Part::Tool {
                tool,
                state: V1ToolState::Completed { metadata, .. },
                ..
            } => matches!(tool.as_str(), "bash" | "shells") && metadata.contains_key("shellId"),
            _ => false,
        },
        _ => false,
    };
    relevant.then(|| refresh(app)).flatten()
}

fn polls(app: &App) -> bool {
    open_session(app).is_some_and(|session| shells(app, session).iter().any(Shell::running))
}

pub fn next_poll_at(app: &App) -> Option<u64> {
    polls(app).then(|| app.state.sync.shells_polled_ms + POLL_MS)
}

pub fn on_tick(app: &mut App, now_ms: u64) -> Option<Effect> {
    if next_poll_at(app)? > now_ms {
        return None;
    }
    app.state.sync.shells_polled_ms = now_ms;
    refresh(app)
}

/// A read's answer. Output read earlier stays until it is read again.
pub fn apply(app: &mut App, session_id: String, mut read: Vec<Shell>) {
    for shell in &mut read {
        if shell.output.is_none() {
            shell.output = find(app, &session_id, &shell.id).and_then(|old| old.output.clone());
        }
    }
    app.state.sync.shells.insert(session_id, read);
    app.version += 1;
}

// ------------------------------------------------------------ on the screen

fn heading(theme: &Theme) -> Span<'static> {
    Span::styled(
        "Background",
        Style::new()
            .fg(theme.text.to_color())
            .add_modifier(Modifier::BOLD),
    )
}

/// The shells still running; how the others ended is in the transcript.
fn running_rows(app: &App, theme: &Theme, session_id: &str) -> Vec<Line<'static>> {
    shells(app, session_id)
        .iter()
        .filter(|shell| shell.running())
        .map(|shell| {
            Line::from(vec![
                Span::styled("• ", Style::new().fg(theme.success.to_color())),
                Span::styled(
                    one_line(&shell.command),
                    Style::new().fg(theme.text.to_color()),
                ),
                Span::styled(
                    format!(" · {}", age(shell.started_at)),
                    Style::new().fg(theme.text_muted.to_color()),
                ),
            ])
        })
        .collect()
}

pub fn sidebar_lines(app: &App, theme: &Theme, session_id: &str) -> Vec<Line<'static>> {
    let rows = running_rows(app, theme, session_id);
    if rows.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![header(theme)];
    lines.extend(rows);
    lines
}

fn header(theme: &Theme) -> Line<'static> {
    Line::from(vec![
        heading(theme),
        Span::styled(
            "  /shells to view",
            Style::new().fg(theme.text_muted.to_color()),
        ),
    ])
}

pub fn docked_lines(app: &App, theme: &Theme, session_id: &str) -> Vec<Line<'static>> {
    let mut rows = running_rows(app, theme, session_id);
    if rows.is_empty() {
        return Vec::new();
    }
    let hidden = rows.len().saturating_sub(DOCKED_ROWS);
    rows.truncate(DOCKED_ROWS);
    let mut lines = vec![header(theme)];
    lines.extend(rows);
    if hidden > 0 {
        lines.push(Line::styled(
            format!("  +{hidden} more"),
            theme.text_muted.to_color(),
        ));
    }
    lines
}

// ------------------------------------------------------------------ dialogs

/// `/shells`.
pub fn open(app: &mut App) -> Option<Vec<Effect>> {
    let session_id = open_session(app)?.clone();
    let mut effects = crate::ui::dialogs::open(
        app,
        PendingDialog::Shells {
            session_id: session_id.clone(),
        },
    );
    effects.push(Effect::ShellsRefresh {
        session_id,
        shell: None,
    });
    Some(effects)
}

pub fn open_one(app: &mut App, session_id: String, shell_id: String) -> Vec<Effect> {
    let mut effects = crate::ui::dialogs::open(
        app,
        PendingDialog::Shell {
            session_id: session_id.clone(),
            shell_id: shell_id.clone(),
        },
    );
    effects.push(Effect::ShellsRefresh {
        session_id,
        shell: Some(shell_id),
    });
    effects
}

/// The session's shells, the running ones first, each group newest first.
pub fn options(app: &App, session_id: &str) -> Vec<SelectOption> {
    let mut shells: Vec<&Shell> = shells(app, session_id).iter().rev().collect();
    shells.sort_by_key(|shell| !shell.running());
    shells
        .into_iter()
        .map(|shell| {
            SelectOption::new(one_line(&shell.command))
                .with_value(shell.id.clone())
                .with_footer(shell.state())
        })
        .collect()
}

/// What a terminal would show of `line`: no escape sequences, and only what
/// follows the last carriage return (a progress bar's latest state).
fn printable(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or_default();
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.next() {
                // CSI: up to its final byte.
                Some('[') => {
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST.
                Some(']') => {
                    while let Some(ch) = chars.next() {
                        if ch == '\u{7}' {
                            break;
                        }
                        if ch == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// The dialog of one shell, above its buttons.
pub fn dialog_lines(
    app: &App,
    theme: &Theme,
    session_id: &str,
    shell_id: &str,
    width: u16,
) -> Vec<Line<'static>> {
    let muted = Style::new().fg(theme.text_muted.to_color());
    let text = Style::new().fg(theme.text.to_color());
    let mut lines = vec![
        primitives::header_line_padded(theme, "Background shell", "esc", width, 2),
        Line::raw(""),
    ];
    let Some(shell) = find(app, session_id, shell_id) else {
        lines.push(Line::styled("  This shell is gone.", muted));
        lines.push(Line::raw(""));
        return lines;
    };
    let inner = width.saturating_sub(4);
    let mut command = Vec::new();
    primitives::wrap_text(&one_line(&shell.command), inner, &mut command, text);
    let mut body = command;
    body.push(Line::styled(shell.state(), muted));
    body.push(Line::raw(""));
    match shell.output.as_deref() {
        None => body.push(Line::styled("Loading…", muted)),
        Some("") => body.push(Line::styled("No output yet.", muted)),
        Some(output) => {
            let rows: Vec<&str> = output.trim_end_matches('\n').split('\n').collect();
            // Short terminals keep the buttons on screen.
            let fit = (app.ui.terminal_height as usize / 2).clamp(3, OUTPUT_ROWS);
            for row in &rows[rows.len().saturating_sub(fit)..] {
                body.push(Line::styled(
                    locale::truncate(&printable(row), inner as usize),
                    text,
                ));
            }
        }
    }
    body.push(Line::raw(""));
    lines.extend(body.into_iter().map(|line| {
        let mut spans = vec![Span::raw("  ")];
        let style = line.style;
        spans.extend(
            line.spans
                .into_iter()
                .map(|span| Span::styled(span.content, style.patch(span.style))),
        );
        Line::from(spans)
    }));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{update, Args, Msg};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn shell(id: &str, status: &str) -> Shell {
        Shell {
            id: id.to_string(),
            command: format!("npm run {id}"),
            status: status.to_string(),
            exit: None,
            started_at: crate::state::sync::now_epoch_ms() as u64 - 180_000,
            output: None,
        }
    }

    fn app(shells: Vec<Shell>) -> App {
        let mut app = App::new(crate::config::TuiConfig::default(), Args::default(), None);
        app.state.route.navigate(Route::Session {
            session_id: "ses_1".to_string(),
            prompt: None,
        });
        apply(&mut app, "ses_1".to_string(), shells);
        app
    }

    fn theme(app: &App) -> Theme {
        app.ui.theme.resolve(&app.state.kv).unwrap()
    }

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
        update(app, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    #[test]
    fn only_running_shells_are_on_the_session_screen() {
        let app = app(vec![shell("dev", "running"), shell("build", "exited")]);
        let theme = theme(&app);
        for lines in [
            sidebar_lines(&app, &theme, "ses_1"),
            docked_lines(&app, &theme, "ses_1"),
        ] {
            let text = text(&lines);
            assert!(text.contains("npm run dev · 3m"), "{text}");
            assert!(!text.contains("build"), "{text}");
        }
        assert!(sidebar_lines(&app, &theme, "ses_2").is_empty());
    }

    #[test]
    fn it_polls_only_while_something_runs() {
        let mut idle = app(vec![shell("build", "exited")]);
        assert_eq!(next_poll_at(&idle), None);
        assert!(on_tick(&mut idle, 10_000).is_none());
        let mut busy = app(vec![shell("dev", "running")]);
        assert!(on_tick(&mut busy, 10_000).is_some());
        assert!(on_tick(&mut busy, 10_500).is_none());
        assert!(on_tick(&mut busy, 12_000).is_some());
    }

    #[test]
    fn the_dialog_shows_output_and_stops_the_shell() {
        let mut app = app(vec![shell("build", "exited"), shell("dev", "running")]);
        open(&mut app).expect("on a session");
        // The running one is first.
        let effects = press(&mut app, KeyCode::Enter);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::ShellsRefresh { shell: Some(id), .. } if id == "dev"
            )),
            "{effects:?}"
        );
        let read = Shell {
            output: Some("\u{1b}[32mready\u{1b}[0m on :5173\n".to_string()),
            ..shell("dev", "running")
        };
        apply(&mut app, "ses_1".to_string(), vec![read]);
        let shown = text(&dialog_lines(&app, &theme(&app), "ses_1", "dev", 60));
        assert!(shown.contains("ready on :5173"), "{shown}");

        // Enter alone closes it; Stop has to be chosen.
        press(&mut app, KeyCode::Right);
        let effects = press(&mut app, KeyCode::Enter);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::ShellKill { shell_id, .. } if shell_id == "dev"
            )),
            "{effects:?}"
        );
        assert!(app.ui.dialogs.is_empty());
    }

    #[test]
    fn output_reads_as_a_terminal_would_show_it() {
        assert_eq!(printable("10%\r50%\r100%\r"), "100%");
        assert_eq!(printable("\u{1b}]0;title\u{7}a\tb\u{8}"), "a    b");
    }
}
