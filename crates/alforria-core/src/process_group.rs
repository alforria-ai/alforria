//! Process groups started on the agent's behalf (alforria extension).
//!
//! The bash tool, the session `shell` command and PTYs each run their child
//! as the leader of its own process group. A supervised server that is told
//! to stop must not leave those running, and a cancelled turn that did not
//! settle in time must not either: every live group is recorded here so
//! shutdown can signal whatever is left.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

/// Each live group and how many registrations hold it.
static GROUPS: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

fn groups() -> MutexGuard<'static, BTreeMap<u32, usize>> {
    GROUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records a live process group until dropped.
#[derive(Debug)]
pub struct Registration(u32);

impl Drop for Registration {
    fn drop(&mut self) {
        let mut groups = groups();
        if let Some(held) = groups.get_mut(&self.0) {
            *held -= 1;
            if *held == 0 {
                groups.remove(&self.0);
            }
        }
    }
}

/// Record `pgid` (the pid of a child spawned as a group leader). A zero pid
/// (the spawn raced the exit) is not recorded.
pub fn register(pgid: u32) -> Registration {
    if pgid != 0 {
        *groups().entry(pgid).or_default() += 1;
    }
    Registration(pgid)
}

/// The process groups currently recorded.
pub fn live() -> Vec<u32> {
    groups().keys().copied().collect()
}

/// Force-kill every recorded group. Returns how many were signalled.
pub fn kill_all() -> usize {
    let live = live();
    for pgid in &live {
        kill_group(*pgid);
    }
    live.len()
}

/// Whether the group still has a process in it, its leader or not.
#[cfg(unix)]
pub fn is_alive(pgid: u32) -> bool {
    let pgid = pgid as libc::pid_t;
    // Any answer but "no such group" means there is one.
    pgid > 1
        && (unsafe { libc::kill(-pgid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

/// Groups are not tracked here: a command ends with its shell.
#[cfg(not(unix))]
pub fn is_alive(_pgid: u32) -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn kill_group(pgid: u32) {
    let pgid = pgid as libc::pid_t;
    if pgid > 1 {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_group(pid: u32) {
    // shell_env: not routed. A fixed Windows system tool that kills a process
    // tree by pid; nothing the agent or a config names.
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_lasts_until_dropped() {
        let registration = register(4_000_001);
        assert!(live().contains(&4_000_001));
        drop(registration);
        assert!(!live().contains(&4_000_001));
    }

    #[test]
    fn a_group_registered_twice_stays_until_both_are_dropped() {
        let first = register(4_000_002);
        let second = register(4_000_002);
        drop(first);
        assert!(live().contains(&4_000_002));
        drop(second);
        assert!(!live().contains(&4_000_002));
    }

    #[test]
    fn a_zero_pid_is_never_recorded() {
        let _registration = register(0);
        assert!(!live().contains(&0));
    }

    #[cfg(unix)]
    #[test]
    fn kill_all_reaches_the_whole_group() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 600 & wait")
            .process_group(0)
            .spawn()
            .unwrap();
        let _registration = register(child.id());
        assert!(kill_all() >= 1);
        let status = child.wait().unwrap();
        assert!(!status.success());
    }
}
