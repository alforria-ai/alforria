//! Background shells (alforria extension): what the agent's bash calls with
//! `background: true` left running (`alforria_core::tool::shell::jobs`).
//!
//! - `GET    /session/{sessionID}/shells`            the session's shells and its subagents', oldest first
//! - `GET    /session/{sessionID}/shells/{shellID}`  one of them, with its latest output
//! - `DELETE /session/{sessionID}/shells/{shellID}`  kill it
//!
//! Reading here does not take the output from the model. Starts and ends are
//! announced by the `shells.changed` event (`{ sessionID, shells }`, that
//! session's own). Like the goal route this sits outside the frozen v1/v2
//! tables, takes `?directory=`, and returns plain JSON. Not listed in
//! `middleware::scope`: a bearer credential needs `admin`.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use alforria_core::tool::shell::jobs::{self, Job, ShellInfo};
use alforria_core::SessionError;

use crate::error::ServerError;
use crate::middleware::directory::RequestDirectory;
use crate::routes::v1::session::session_error;
use crate::state::ServerContext;

pub fn register(router: Router<Arc<ServerContext>>) -> Router<Arc<ServerContext>> {
    router
        .route("/session/{sessionID}/shells", get(list))
        .route(
            "/session/{sessionID}/shells/{shellID}",
            get(read).delete(kill),
        )
}

#[derive(Serialize)]
struct ShellOutput {
    #[serde(flatten)]
    info: ShellInfo,
    output: String,
}

/// The shells `session_id` answers for: its own and its subagents'.
fn shells_of(
    ctx: &ServerContext,
    directory: &RequestDirectory,
    session_id: &str,
) -> Result<Vec<Arc<Job>>, ServerError> {
    let sessions = &ctx.instances.load(&directory.0)?.sessions;
    sessions.get(session_id).map_err(session_error)?;
    let mut shells = jobs::of_session(session_id);
    for child in sessions.children(session_id).map_err(session_error)? {
        shells.extend(jobs::of_session(&child.id));
    }
    Ok(shells)
}

fn find(
    ctx: &ServerContext,
    directory: &RequestDirectory,
    session_id: &str,
    shell_id: &str,
) -> Result<Arc<Job>, ServerError> {
    shells_of(ctx, directory, session_id)?
        .into_iter()
        .find(|job| job.id == shell_id)
        .ok_or_else(|| {
            session_error(SessionError::not_found(format!(
                "Shell not found: {shell_id}"
            )))
        })
}

async fn list(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Path(session_id): Path<String>,
) -> Result<Json<Vec<ShellInfo>>, ServerError> {
    let mut shells: Vec<ShellInfo> = shells_of(&ctx, &directory, &session_id)?
        .iter()
        .map(|job| job.info())
        .collect();
    shells.sort_by_key(|shell| shell.started_at);
    Ok(Json(shells))
}

async fn read(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Path((session_id, shell_id)): Path<(String, String)>,
) -> Result<Json<ShellOutput>, ServerError> {
    let job = find(&ctx, &directory, &session_id, &shell_id)?;
    Ok(Json(ShellOutput {
        info: job.info(),
        output: job.recent(),
    }))
}

async fn kill(
    State(ctx): State<Arc<ServerContext>>,
    axum::Extension(directory): axum::Extension<RequestDirectory>,
    Path((session_id, shell_id)): Path<(String, String)>,
) -> Result<Json<ShellInfo>, ServerError> {
    let job = find(&ctx, &directory, &session_id, &shell_id)?;
    job.kill(true).await;
    Ok(Json(job.info()))
}
