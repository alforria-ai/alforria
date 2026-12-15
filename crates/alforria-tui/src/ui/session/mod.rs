//! `routes/session/index.tsx` — the session view (M8.5): the row-flex
//! layout (transcript scrollbox + bottom stack + sidebar), the
//! per-session render context and the entry point
//! `render`.

pub mod footer;
pub mod parts;
pub mod permission;
#[cfg(test)]
mod permission_tests;
pub mod prompt;
pub mod question;
#[cfg(test)]
mod question_tests;
pub mod render_cache;
pub mod shells;
pub mod sidebar;
pub mod subagent_footer;
pub mod subagents;
pub mod transcript;

use ratatui::layout::Rect;

use super::theme::{selected_foreground, tint, Rgba, Theme};
use crate::state::route::Route;
use crate::state::{App, SessionScroll};
use crate::ui::theme::Mode as ThemeMode;

/// The width of the right rail (`routes/session/index.tsx:1338-1357`).
pub const SIDEBAR_WIDTH: u16 = 42;

/// `wide` — the `>120` sidebar boundary.
pub fn wide(app: &App) -> bool {
    app.ui.terminal_width > 120
}

/// The per-session render context (`routes/session/index.tsx:157-175`).
pub struct Ctx<'a> {
    pub app: &'a App,
    pub theme: &'a Theme,
    /// `contentWidth` (`session/index.tsx:278`).
    pub width: u16,
    pub session_id: &'a str,
    /// Whether the message being rendered is finished (completed or
    /// errored). The cleanup path closes every running part when a
    /// message ends; a part still "running" on a finished message is
    /// a persisted defect (e.g. a failed cleanup write) and must not
    /// animate forever.
    pub message_done: bool,
}

impl<'a> Ctx<'a> {
    pub fn new(app: &'a App, theme: &'a Theme, session_id: &'a str, width: u16) -> Ctx<'a> {
        Ctx {
            app,
            theme,
            width,
            session_id,
            message_done: false,
        }
    }

    pub fn thinking_mode(&self) -> &'static str {
        match self
            .app
            .state
            .kv
            .get(
                crate::state::kv::keys::THINKING_MODE,
                serde_json::json!("hide"),
            )
            .as_str()
        {
            Some("show") => "show",
            _ => "hide",
        }
    }

    pub fn show_details(&self) -> bool {
        self.app
            .state
            .kv
            .get_bool(crate::state::kv::keys::TOOL_DETAILS_VISIBILITY, true)
    }

    pub fn show_generic_tool_output(&self) -> bool {
        self.app.state.kv.get_bool(
            crate::state::kv::keys::GENERIC_TOOL_OUTPUT_VISIBILITY,
            false,
        )
    }

    pub fn conceal(&self) -> bool {
        self.app.ui.conceal
    }

    pub fn diff_wrap_mode(&self) -> super::diff::WrapMode {
        match self
            .app
            .state
            .kv
            .get(
                crate::state::kv::keys::DIFF_WRAP_MODE,
                serde_json::json!("word"),
            )
            .as_str()
        {
            Some("none") => super::diff::WrapMode::None,
            _ => super::diff::WrapMode::Word,
        }
    }

    /// The `<Spinner>` frame (`component/spinner.tsx`) — `⋯` when
    /// animations are off.
    pub fn spin(&self) -> &'static str {
        let animations = self
            .app
            .state
            .kv
            .get_bool(crate::state::kv::keys::ANIMATIONS_ENABLED, true);
        if animations {
            let index = (self.app.ui.tick_ms / 80) as usize % crate::ui::SPINNER_FRAMES.len();
            crate::ui::SPINNER_FRAMES[index]
        } else {
            "⋯"
        }
    }

    /// `local.agent.color(name)` resolved against the theme.
    pub fn agent_color(&self, name: &str) -> Rgba {
        match self.app.state.local.agent_color(name, &self.app.state.sync) {
            crate::state::local::AgentColor::Hex(hex) => {
                Rgba::from_hex(&hex).unwrap_or(self.theme.secondary)
            }
            crate::state::local::AgentColor::Theme(key) => {
                self.theme.get(&key).unwrap_or(self.theme.secondary)
            }
        }
    }

    /// `selectedForeground(theme, color)` — the QUEUED tag fg.
    pub fn selected_foreground(&self, color: Rgba) -> Rgba {
        selected_foreground(self.theme, Some(color))
    }
}

/// The route sessionID.
pub fn route_session_id(app: &App) -> Option<&str> {
    match &app.state.route.data {
        Route::Session { session_id, .. } => Some(session_id),
        _ => None,
    }
}

/// A pending permission or question shows in place of the prompt
/// (`session/index.tsx:240-241,1297-1330`).
pub fn prompt_replaced(app: &App) -> bool {
    permission::visible(app).is_some()
        || question::visible(app).is_some()
        || on_child_session(app)
        || matches!(app.state.route.data, Route::Workflows { .. })
}

/// A child session has the subagent footer instead of a prompt
/// (`session/index.tsx:1296-1313`).
fn on_child_session(app: &App) -> bool {
    route_session_id(app)
        .and_then(|session_id| app.state.sync.session(session_id))
        .is_some_and(|session| session.parent_id.is_some())
}

/// What is docked above the prompt gives way below this much transcript.
const MIN_TRANSCRIPT_ROWS: u16 = 6;

/// `render(app, frame, theme, area)` — the session layout
/// (`session/index.tsx:1157-1361`): a row of [transcript column,
/// sidebar]; the column is a vertical stack of [transcript scrollbox,
/// bottom stack]; the footer bar sits below.
pub fn render(app: &mut App, frame: &mut ratatui::Frame, theme: &Theme, area: Rect) {
    let Some(session_id) = route_session_id(app).map(str::to_string) else {
        return;
    };
    if app.state.sync.session(&session_id).is_none() {
        // `<Show when={session()}>` renders nothing.
        return;
    }

    let wide = wide(app);
    // `sidebarVisible()` (`session/index.tsx:271-276`).
    let sidebar_visible = crate::command::sidebar_visible(app);
    let content_width = area
        .width
        .saturating_sub(if sidebar_visible { SIDEBAR_WIDTH } else { 0 })
        .saturating_sub(4);

    let row = ratatui::layout::Layout::horizontal([
        ratatui::layout::Constraint::Fill(1),
        ratatui::layout::Constraint::Length(if sidebar_visible { SIDEBAR_WIDTH } else { 0 }),
    ])
    .split(area);
    let column = row[0];
    let sidebar_area = row[1];

    // Row padding: paddingBottom={1} paddingLeft={2} paddingRight={2}.
    let column = Rect {
        x: column.x + 2,
        width: column.width.saturating_sub(4),
        y: column.y,
        height: column.height.saturating_sub(1),
    };

    // The bottom stack: permission > question > prompt + the subagent
    // footer of child sessions (`session/index.tsx:1296-1313`); the
    // prompt only renders on parentless sessions without pending
    // requests.
    let is_child = app
        .state
        .sync
        .session(&session_id)
        .map(|session| session.parent_id.is_some())
        .unwrap_or(false);
    let permission_visible = permission::visible(app).is_some();
    let question_visible = !permission_visible && question::visible(app).is_some();
    let prompt_visible = !permission_visible && !question_visible && !is_child;
    let mut bottom_height = 0;
    if permission_visible {
        bottom_height += permission::height(app);
    } else if question_visible {
        bottom_height += question::height(app, column);
    } else if prompt_visible {
        bottom_height += prompt::height(app, column, area.height);
    }
    if is_child {
        bottom_height += subagent_footer::HEIGHT;
    }
    let footer_height = 1;
    // Without the sidebar the list would scroll away with the transcript.
    let docked_todos = if sidebar_visible || is_child {
        Vec::new()
    } else {
        let mut lines = crate::ui::workflows::docked_lines(app, theme, &session_id);
        lines.extend(subagents::docked_lines(app, theme, &session_id));
        lines.extend(shells::docked_lines(app, theme, &session_id));
        lines.extend(sidebar::docked_todo_lines(app, theme, &session_id));
        lines
    };
    let todo_height = docked_todos.len() as u16;
    let todo_height =
        if column.height >= bottom_height + footer_height + 1 + todo_height + MIN_TRANSCRIPT_ROWS {
            todo_height
        } else {
            0
        };
    let vertical = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Fill(1),
        // The `gap={1}` between the transcript scrollbox and the
        // bottom stack (`session/index.tsx:1178`).
        ratatui::layout::Constraint::Length(1),
        ratatui::layout::Constraint::Length(todo_height),
        ratatui::layout::Constraint::Length(bottom_height),
        ratatui::layout::Constraint::Length(footer_height),
    ])
    .split(column);

    transcript::render(app, frame, theme, vertical[0], &session_id, content_width);
    if todo_height > 0 {
        frame.render_widget(ratatui::widgets::Paragraph::new(docked_todos), vertical[2]);
    }
    let mut row = vertical[3];
    if is_child {
        let footer = Rect {
            height: subagent_footer::HEIGHT,
            ..row
        };
        subagent_footer::render(app, frame, theme, footer, &session_id);
        row = Rect {
            y: row.y + subagent_footer::HEIGHT,
            height: row.height.saturating_sub(subagent_footer::HEIGHT),
            ..row
        };
    }
    if permission_visible {
        permission::render(app, frame, theme, row);
    } else if question_visible {
        question::render(app, frame, theme, row);
    } else if prompt_visible {
        prompt::render(app, frame, theme, row);
    }
    footer::render(app, frame, theme, vertical[4], &session_id);

    if sidebar_visible && !sidebar_area.is_empty() {
        if !wide {
            // The full-frame translucent backdrop (`session/index.tsx:1343-1355`,
            // `RGBA.fromInts(0, 0, 0, 70)`) — OpenTUI composites it over
            // both the fg and bg of the covered cells; ratatui has no
            // alpha channel, so every painted cell is tinted toward
            // black by `70/255`. The sidebar then renders on top of the
            // overlay.
            let black = Rgba::from_values(0.0, 0.0, 0.0, 1.0);
            let alpha = 70.0 / 255.0;
            let buffer = frame.buffer_mut();
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    let Some(cell) = buffer.cell_mut((x, y)) else {
                        continue;
                    };
                    if let ratatui::style::Color::Rgb(r, g, b) = cell.bg {
                        cell.bg = tint(Rgba::from_ints(r, g, b), black, alpha).to_color();
                    }
                    if let ratatui::style::Color::Rgb(r, g, b) = cell.fg {
                        cell.fg = tint(Rgba::from_ints(r, g, b), black, alpha).to_color();
                    }
                }
            }
        }
        sidebar::render(app, frame, theme, sidebar_area, &session_id);
    }
}

/// Memoize the transcript geometry back into the scroll state so the
/// scroll commands can address it (the retained-scrollbox equivalent).
pub fn memo_scroll(
    scroll: &mut SessionScroll,
    session_id: &str,
    content_height: usize,
    viewport_height: usize,
    children: Vec<(String, usize)>,
) {
    if scroll.session.as_deref() != Some(session_id) {
        scroll.session = Some(session_id.to_string());
        scroll.sticky = true;
    }
    scroll.content_height = content_height;
    scroll.viewport_height = viewport_height;
    scroll.children = children;
    if scroll.sticky {
        scroll.y = scroll.max_y();
    } else {
        scroll.y = scroll.y.min(scroll.max_y());
        scroll.sticky = scroll.y >= scroll.max_y();
    }
}

/// `useDirectory()` (`context/directory.ts`) — the footer's left side.
pub fn directory_label(app: &App) -> String {
    let directory = app
        .state
        .project
        .instance_path
        .directory
        .clone()
        .unwrap_or_default();
    let home = app
        .state
        .project
        .instance_path
        .home
        .clone()
        .unwrap_or_default();
    let result = super::locale::abbreviate_home(&directory, &home);
    match app
        .state
        .sync
        .vcs
        .as_ref()
        .and_then(|vcs| vcs.get("branch"))
        .and_then(serde_json::Value::as_str)
    {
        Some(branch) => format!("{result}:{branch}"),
        None => result,
    }
}

/// The theme mode toggle used by the sidebar (kept for M8.8 parity).
pub fn theme_mode(app: &App) -> ThemeMode {
    app.ui.theme.mode
}

pub fn test_theme() -> Theme {
    let mut kv = crate::state::kv::Kv::in_memory();
    crate::ui::theme::ThemeStore::init(&mut kv, None)
        .resolve(&kv)
        .unwrap()
}

/// Shared fixture helper for the session-view test modules.
#[cfg(test)]
pub mod tests {
    pub fn session_info(id: &str, title: &str) -> alforria_schema::session_v1::V1SessionInfo {
        alforria_schema::session_v1::V1SessionInfo {
            id: id.into(),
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
            title: title.into(),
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
}
