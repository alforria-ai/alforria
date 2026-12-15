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

use tokio_util::sync::CancellationToken;

use super::{Drained, ExitDrain, KillFn, ShellSpawn, ShellSpawner, SpawnedProcess};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Every process of the command is gone. `None`: ended by a signal.
    Exited(Option<i64>),
    Killed,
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
            Status::Killed => "killed".to_string(),
        }
    }
}

#[derive(Debug)]
struct State {
    status: Status,
    /// Output not read yet.
    unread: String,
    /// Whether unread output was dropped to stay within [`MAX_BUFFER`].
    dropped: bool,
    /// Set before the signal goes out, so an end it causes is never taken
    /// for the command's own.
    kill_requested: bool,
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

    pub fn read(&self) -> Unread {
        let mut state = self.state();
        Unread {
            text: std::mem::take(&mut state.unread),
            dropped: std::mem::take(&mut state.dropped),
        }
    }

    /// Stop the command and everything in its process group: SIGTERM, then
    /// SIGKILL for what is left after three seconds.
    pub async fn kill(&self) {
        {
            let mut state = self.state();
            if !state.status.is_running() {
                return;
            }
            state.kill_requested = true;
        }
        (self.kill)(FORCE_KILL_AFTER).await;
        self.killed.cancel();
        let _ = tokio::time::timeout(KILL_SETTLE, self.done()).await;
    }

    fn push(&self, chunk: &str) {
        let mut state = self.state();
        state.unread.push_str(chunk);
        // Trimmed a quarter at a time, so a chatty process does not move
        // the whole buffer on every chunk.
        if state.unread.len() > MAX_BUFFER + MAX_BUFFER / 4 {
            let mut start = state.unread.len() - MAX_BUFFER;
            while !state.unread.is_char_boundary(start) {
                start += 1;
            }
            state.unread.drain(..start);
            state.dropped = true;
        }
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
        {
            let mut state = self.state();
            state.status = if state.kill_requested {
                Status::Killed
            } else {
                Status::Exited(code.flatten())
            };
            state.group = None;
        }
        self.done.cancel();
    }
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

pub fn get(id: &str) -> Option<Arc<Job>> {
    jobs().iter().find(|job| job.id == id).cloned()
}

/// Run a command as a background shell of `session_id`.
pub async fn start(
    spawner: &Arc<dyn ShellSpawner>,
    session_id: &str,
    request: ShellSpawn,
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
        pid,
        kill,
        state: Mutex::new(State {
            status: Status::Running,
            unread: String::new(),
            dropped: false,
            kill_requested: false,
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
                runtime.spawn(async move { job.kill().await });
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
            ))
            .unwrap();
        drop(runtime);
        let registered = process_group::live().contains(&job.pid);
        process_group::kill_group(job.pid);
        assert!(registered);
    }
}
