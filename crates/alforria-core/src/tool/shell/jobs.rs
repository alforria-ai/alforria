//! Background shells (alforria extension, no TS reference).
//!
//! A bash call with `background: true` returns while its command runs on.
//! The process is kept here, with its latest output, for the `shells` tool
//! to list, read, wait for and kill. It belongs to the session, not to the
//! turn: aborting a turn leaves it running, removing the session or
//! stopping alforria ends it. Nothing here survives a restart.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{Drained, ExitDrain, KillFn, ShellSpawn, ShellSpawner, SpawnedProcess};
use crate::event::definition::Definition;
use crate::process_group;
use crate::tool::error::ToolError;

/// Unread output kept per shell; older output is dropped.
const MAX_BUFFER: usize = 1024 * 1024;
/// Background shells one session may have running at a time.
const MAX_RUNNING: usize = 16;
/// Finished shells a session can still ask about.
const MAX_FINISHED: usize = 32;
const GROUP_POLL: Duration = Duration::from_millis(250);
const FORCE_KILL_AFTER: Duration = Duration::from_secs(3);
/// How long after a kill the shell may take to be recorded as ended. Longer
/// than the last-output drain.
const KILL_SETTLE: Duration = Duration::from_secs(5);

/// The latest output kept for a person to look at, whatever the model read.
const MAX_RECENT: usize = 64 * 1024;

/// Published when a shell starts or ends:
/// `{ sessionID, shells: ShellInfo[] }`, the shells of that session.
pub const SHELLS_CHANGED: Definition = Definition::ephemeral("shells.changed");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Every process of the command is gone. `None`: ended by a signal.
    Exited(Option<i64>),
    Killed {
        by_user: bool,
    },
}

impl Status {
    pub fn is_running(&self) -> bool {
        matches!(self, Status::Running)
    }

    pub fn label(&self) -> String {
        match self {
            Status::Running => "running".to_string(),
            Status::Exited(Some(code)) => format!("exited with code {code}"),
            Status::Exited(None) => "ended by a signal".to_string(),
            Status::Killed { by_user: false } => "killed".to_string(),
            Status::Killed { by_user: true } => "killed by the user".to_string(),
        }
    }
}

/// A shell as clients see it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellInfo {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    /// `running` | `exited` | `killed`.
    pub status: &'static str,
    /// The exit code of an `exited` shell; absent when a signal ended it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i64>,
    pub started_at: u64,
}

/// What happened to a shell, for its [`Observer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Started,
    Ended,
}

/// Told of every change of the shells a [`super::ShellTool`] starts.
pub type Observer = Arc<dyn Fn(&Arc<Job>, Change) + Send + Sync>;

struct State {
    status: Status,
    /// Output not read yet.
    unread: String,
    /// Whether unread output was dropped to stay within [`MAX_BUFFER`].
    dropped: bool,
    /// The last [`MAX_RECENT`] bytes, read or not.
    recent: String,
    /// Set before the signal goes out, so an end it causes is never taken
    /// for the command's own. The value: the user asked for it.
    kill_requested: Option<bool>,
    /// The model has been told how the command ended.
    reported: bool,
    /// The user stopped the session since the command started: its end is
    /// no reason to start the session again.
    hushed: bool,
    /// Until the command ends.
    observer: Option<Observer>,
    /// Held while the command runs. Here and not in the task that follows
    /// it: the runtime, and its tasks, are gone before alforria's exit kills
    /// the groups still registered.
    group: Option<process_group::Registration>,
}

/// Output since the last read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unread {
    pub text: String,
    /// Older output was dropped before anyone read it.
    pub dropped: bool,
}

pub struct Job {
    pub id: String,
    pub session_id: String,
    pub command: String,
    pub cwd: PathBuf,
    started: Instant,
    started_at: u64,
    pid: u32,
    kill: KillFn,
    state: Mutex<State>,
    /// A kill went through: stop waiting for the group to empty.
    killed: CancellationToken,
    done: CancellationToken,
}

impl Job {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn status(&self) -> Status {
        self.state().status
    }

    pub fn age(&self) -> Duration {
        self.started.elapsed()
    }

    /// Resolves once the command has ended and its output is complete.
    pub async fn done(&self) {
        self.done.cancelled().await;
    }

    pub fn info(&self) -> ShellInfo {
        let (status, exit) = match self.status() {
            Status::Running => ("running", None),
            Status::Exited(code) => ("exited", code),
            Status::Killed { .. } => ("killed", None),
        };
        ShellInfo {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.display().to_string(),
            status,
            exit,
            started_at: self.started_at,
        }
    }

    /// The latest output, for a person: the model's unread output stays
    /// unread.
    pub fn recent(&self) -> String {
        self.state().recent.clone()
    }

    /// The status, for a result the model will see.
    pub fn report(&self) -> Status {
        let mut state = self.state();
        state.reported |= !state.status.is_running();
        state.status
    }

    /// Whether the command ended by itself and the model does not know.
    pub fn ended_unseen(&self) -> bool {
        let state = self.state();
        matches!(state.status, Status::Exited(_)) && !state.reported
    }

    pub fn hush(&self) {
        self.state().hushed = true;
    }

    pub fn is_hushed(&self) -> bool {
        self.state().hushed
    }

    /// The unread output, left unread.
    pub fn peek(&self) -> String {
        self.state().unread.clone()
    }

    pub fn read(&self) -> Unread {
        let mut state = self.state();
        Unread {
            text: std::mem::take(&mut state.unread),
            dropped: std::mem::take(&mut state.dropped),
        }
    }

    /// Stop the command and everything in its process group: SIGTERM, then
    /// SIGKILL for what is left after three seconds.
    pub async fn kill(&self, by_user: bool) {
        {
            let mut state = self.state();
            if !state.status.is_running() {
                return;
            }
            state.kill_requested.get_or_insert(by_user);
        }
        (self.kill)(FORCE_KILL_AFTER).await;
        self.killed.cancel();
        let _ = tokio::time::timeout(KILL_SETTLE, self.done()).await;
    }

    fn push(&self, chunk: &str) {
        let mut state = self.state();
        state.dropped |= push_bounded(&mut state.unread, chunk, MAX_BUFFER);
        push_bounded(&mut state.recent, chunk, MAX_RECENT);
    }

    /// Follow the process to its end. The shell exiting is not that: a
    /// `server &` it started lives on in its group.
    async fn follow(
        self: Arc<Self>,
        mut chunks: tokio::sync::mpsc::Receiver<String>,
        mut exit: crate::tool::def::BoxFuture<'static, Option<i64>>,
    ) {
        let mut open = true;
        let mut code = None;
        loop {
            if code.is_some() && (self.killed.is_cancelled() || !process_group::is_alive(self.pid))
            {
                break;
            }
            tokio::select! {
                chunk = chunks.recv(), if open => match chunk {
                    Some(chunk) => self.push(&chunk),
                    None => open = false,
                },
                ended = &mut exit, if code.is_none() => code = Some(ended),
                _ = self.killed.cancelled(), if code.is_some() => {}
                _ = tokio::time::sleep(GROUP_POLL), if code.is_some() => {}
            }
        }
        let drain = ExitDrain::start();
        while let Drained::Chunk(chunk) = drain.next(&mut chunks).await {
            self.push(&chunk);
        }
        let observer = {
            let mut state = self.state();
            state.status = match state.kill_requested {
                Some(by_user) => Status::Killed { by_user },
                None => Status::Exited(code.flatten()),
            };
            state.group = None;
            state.observer.take()
        };
        self.done.cancel();
        if let Some(observer) = observer {
            observer(&self, Change::Ended);
        }
    }
}

/// Append, keeping about the last `max` bytes. Returns whether any were
/// dropped. Trimmed a quarter at a time, so a chatty process does not move
/// the whole buffer on every chunk.
fn push_bounded(buffer: &mut String, chunk: &str, max: usize) -> bool {
    buffer.push_str(chunk);
    if buffer.len() <= max + max / 4 {
        return false;
    }
    let mut start = buffer.len() - max;
    while !buffer.is_char_boundary(start) {
        start += 1;
    }
    buffer.drain(..start);
    true
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

static JOBS: Mutex<Vec<Arc<Job>>> = Mutex::new(Vec::new());

fn jobs() -> MutexGuard<'static, Vec<Arc<Job>>> {
    JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The session's background shells, oldest first.
pub fn of_session(session_id: &str) -> Vec<Arc<Job>> {
    jobs()
        .iter()
        .filter(|job| job.session_id == session_id)
        .cloned()
        .collect()
}

/// The payload of [`SHELLS_CHANGED`].
pub fn changed(session_id: &str) -> serde_json::Value {
    let shells: Vec<ShellInfo> = of_session(session_id)
        .iter()
        .map(|job| job.info())
        .collect();
    json!({ "sessionID": session_id, "shells": shells })
}

/// Every background shell still running, whatever its session.
pub fn running() -> Vec<Arc<Job>> {
    jobs()
        .iter()
        .filter(|job| job.status().is_running())
        .cloned()
        .collect()
}

/// alforria is stopping and about to kill every process group: those ends
/// are not the commands' own, and no session is to be told of them.
pub fn closing() {
    for job in running() {
        job.state().kill_requested.get_or_insert(false);
    }
}

pub fn get(id: &str) -> Option<Arc<Job>> {
    jobs().iter().find(|job| job.id == id).cloned()
}

/// Run a command as a background shell of `session_id`.
pub async fn start(
    spawner: &Arc<dyn ShellSpawner>,
    session_id: &str,
    request: ShellSpawn,
    observer: Option<Observer>,
) -> Result<Arc<Job>, ToolError> {
    let running = of_session(session_id)
        .iter()
        .filter(|job| job.status().is_running())
        .count();
    if running >= MAX_RUNNING {
        return Err(ToolError::Failed(format!(
            "This session already has {running} background shells running. Kill one with the shells tool first."
        )));
    }
    let (command, cwd) = (request.command.clone(), request.cwd.clone());
    let SpawnedProcess {
        pid,
        chunks,
        exit,
        kill,
    } = spawner.spawn(request).await?;
    // Random rather than counted: an id in a transcript from before a
    // restart must not name a different process now.
    let ulid = ulid::Ulid::new().to_string().to_lowercase();
    let job = Arc::new(Job {
        id: format!("sh_{}", &ulid[ulid.len() - 10..]),
        session_id: session_id.to_string(),
        command,
        cwd,
        started: Instant::now(),
        started_at: epoch_ms(),
        pid,
        kill,
        state: Mutex::new(State {
            status: Status::Running,
            unread: String::new(),
            dropped: false,
            recent: String::new(),
            kill_requested: None,
            reported: false,
            hushed: false,
            observer: observer.clone(),
            group: Some(process_group::register(pid)),
        }),
        killed: CancellationToken::new(),
        done: CancellationToken::new(),
    });
    {
        let mut jobs = jobs();
        jobs.push(Arc::clone(&job));
        let finished: Vec<String> = jobs
            .iter()
            .filter(|job| job.session_id == session_id && !job.status().is_running())
            .map(|job| job.id.clone())
            .collect();
        let excess = finished.len().saturating_sub(MAX_FINISHED);
        jobs.retain(|job| !finished[..excess].contains(&job.id));
    }
    if let Some(observer) = &observer {
        observer(&job, Change::Started);
    }
    tokio::spawn(Arc::clone(&job).follow(chunks, exit));
    Ok(job)
}

/// The session is gone: stop its shells and forget them.
pub fn remove_session(session_id: &str) {
    let mut removed = Vec::new();
    jobs().retain(|job| {
        let keep = job.session_id != session_id;
        if !keep {
            removed.push(Arc::clone(job));
        }
        keep
    });
    removed.retain(|job| job.status().is_running());
    if removed.is_empty() {
        return;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            for job in removed {
                runtime.spawn(async move { job.kill(false).await });
            }
        }
        // Nothing to wait out a grace period on.
        Err(_) => {
            for job in removed {
                process_group::kill_group(job.pid);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The TUI and the one-shot commands drop their runtime, then kill the
    /// groups still registered.
    #[test]
    fn a_running_shell_stays_registered_after_its_runtime_is_gone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let spawner: Arc<dyn ShellSpawner> = Arc::new(crate::tool::shell::TokioSpawner);
        let job = runtime
            .block_on(start(
                &spawner,
                "ses_jobs_runtime",
                ShellSpawn {
                    shell: "sh".to_string(),
                    command: "exec sleep 60".to_string(),
                    cwd: std::env::temp_dir(),
                    outside_run: false,
                },
                None,
            ))
            .unwrap();
        drop(runtime);
        let registered = process_group::live().contains(&job.pid);
        process_group::kill_group(job.pid);
        assert!(registered);
    }
}
