//! The "always" answers a project remembers across restarts (alforria
//! extension): rows of upstream's `permission` table, the one the v2 routes
//! `GET /api/permission/saved` and `DELETE /api/permission/saved/{id}` list
//! and remove, so a removal counts from the next ask on.
//!
//! Upstream's v1 service keeps an "always" in memory only. These are read on
//! top of it and are weaker on purpose: a saved answer settles an `ask`, and
//! never lifts a `deny` — the config may have changed since it was given.

use std::sync::Arc;

use alforria_schema::permission_v1::{PermissionV1Action, PermissionV1Rule, PermissionV1Ruleset};
use rusqlite::params;

use crate::project::GLOBAL_ID;
use crate::session::ids::PermissionId;
use crate::storage::Storage;

/// Permissions whose "always" stays in memory. `doom_loop` asks whether to go
/// on with a run that repeats itself: a yes is about that run.
const NOT_SAVED: &[&str] = &["doom_loop"];

pub struct SavedApprovals {
    storage: Arc<Storage>,
}

impl SavedApprovals {
    pub fn new(storage: Arc<Storage>) -> SavedApprovals {
        SavedApprovals { storage }
    }

    /// The saved approvals of the session's project. A failed read is no
    /// approval.
    pub fn rules(&self, session_id: &str) -> PermissionV1Ruleset {
        self.storage
            .with_connection(|conn| {
                conn.prepare_cached(
                    "SELECT p.action, p.resource FROM permission p
                     JOIN session s ON s.project_id = p.project_id
                     WHERE s.id = ?1 AND p.project_id != ?2
                     ORDER BY p.time_created, p.id",
                )?
                .query_map(params![session_id, GLOBAL_ID], |row| {
                    Ok(PermissionV1Rule {
                        permission: row.get(0)?,
                        pattern: row.get(1)?,
                        action: PermissionV1Action::Allow,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_else(|error| {
                tracing::warn!(session = session_id, %error, "cannot read the saved approvals");
                Vec::new()
            })
    }

    /// Remember `patterns` for the session's project. `false` when this is
    /// not one to save: the caller keeps it in memory. Directories outside
    /// any repository all share the "global" project, so an answer given in
    /// one of them must not be saved for the others.
    pub fn add(&self, session_id: &str, permission: &str, patterns: &[String]) -> bool {
        if NOT_SAVED.contains(&permission) {
            return false;
        }
        let now = super::permission::now_ms() as i64;
        let saved = self.storage.with_connection_mut(|conn| {
            let tx = conn.transaction()?;
            let project: String = tx.query_row(
                "SELECT project_id FROM session WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )?;
            if project == GLOBAL_ID {
                return Ok(false);
            }
            for pattern in patterns {
                tx.execute(
                    "INSERT OR IGNORE INTO permission
                     (id, project_id, action, resource, time_created, time_updated)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![PermissionId::generate(), project, permission, pattern, now],
                )?;
            }
            tx.commit()?;
            Ok::<_, rusqlite::Error>(true)
        });
        saved.unwrap_or_else(|error| {
            tracing::warn!(session = session_id, %error, "cannot save an approval");
            false
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::permission::{PermissionError, PermissionService};
    use crate::session::test_support::{create_engine_session, engine, Engine};
    use crate::tool::permission::Policy;
    use alforria_schema::permission_v1::{
        PermissionV1AskInput, PermissionV1Reply, PermissionV1ReplyInput,
    };

    /// A service as a restarted alforria has it: nothing in memory.
    fn restarted(e: &Engine) -> Arc<PermissionService> {
        let service = Arc::new(PermissionService::new(e.services.events.clone()));
        service.set_saved(SavedApprovals::new(e.services.storage.clone()));
        service
    }

    fn rule(permission: &str, pattern: &str, action: PermissionV1Action) -> PermissionV1Rule {
        PermissionV1Rule {
            permission: permission.to_string(),
            pattern: pattern.to_string(),
            action,
        }
    }

    fn input(session_id: &str, permission: &str, pattern: &str) -> PermissionV1AskInput {
        PermissionV1AskInput {
            id: None,
            session_id: session_id.to_string(),
            permission: permission.to_string(),
            patterns: vec![pattern.to_string()],
            metadata: Default::default(),
            always: vec!["git *".to_string()],
            tool: None,
            ruleset: Vec::new(),
        }
    }

    /// Ask, and answer the prompt if there is one: whether there was.
    async fn asks(
        service: &Arc<PermissionService>,
        input: PermissionV1AskInput,
        policy: Policy,
        reply: PermissionV1Reply,
    ) -> Result<bool, PermissionError> {
        let asking = tokio::spawn({
            let service = service.clone();
            async move { service.ask_policy(input, &policy).await }
        });
        let mut prompted = false;
        while !asking.is_finished() {
            if let Some(pending) = service.list().first() {
                prompted = true;
                service
                    .reply(PermissionV1ReplyInput {
                        request_id: pending.id.clone(),
                        reply,
                        message: None,
                    })
                    .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        asking.await.unwrap().map(|()| prompted)
    }

    fn set_project(e: &Engine, project: &str) {
        e.services.storage.with_connection(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO project (id, worktree, sandboxes, time_created, time_updated)
                 VALUES (?1, '/p', '[]', 0, 0)",
                [project],
            )
            .unwrap();
            conn.execute("UPDATE session SET project_id = ?1", [project])
                .unwrap();
        });
    }

    #[tokio::test]
    async fn an_always_outlives_the_process_until_it_is_removed() {
        let e = engine("approvals-restart", Vec::new());
        let session = create_engine_session(&e);
        set_project(&e, "prj");
        let ask = |pattern: &str| input(&session.id, "bash", pattern);
        let none = || Policy::plain(Vec::new());
        let (always, once) = (PermissionV1Reply::Always, PermissionV1Reply::Once);

        let first = restarted(&e);
        assert!(asks(&first, ask("git log"), none(), always).await.unwrap());
        assert!(!asks(&first, ask("git diff"), none(), once).await.unwrap());
        let next = restarted(&e);
        assert!(!asks(&next, ask("git diff"), none(), once).await.unwrap());
        assert!(asks(&next, ask("rm x"), none(), once).await.unwrap());

        // `DELETE /api/permission/saved/{id}`, seen by a running service.
        e.services.storage.with_connection(|conn| {
            conn.execute("DELETE FROM permission", []).unwrap();
        });
        assert!(asks(&first, ask("git diff"), none(), once).await.unwrap());
    }

    #[tokio::test]
    async fn a_saved_approval_lifts_no_deny_and_no_sealed_ceiling() {
        let e = engine("approvals-deny", Vec::new());
        let session = create_engine_session(&e);
        set_project(&e, "prj");
        let service = restarted(&e);
        let once = PermissionV1Reply::Once;
        let ask = |pattern: &str| input(&session.id, "bash", pattern);
        assert!(service
            .saved_for_test()
            .add(&session.id, "bash", &["git *".to_string()]));

        let deny = Policy::plain(vec![rule("bash", "git push *", PermissionV1Action::Deny)]);
        assert!(!asks(&service, ask("git log"), deny.clone(), once)
            .await
            .unwrap());
        assert!(matches!(
            asks(&service, ask("git push origin"), deny, once).await,
            Err(PermissionError::Denied { .. })
        ));
        let sealed = Policy::plain(Vec::new()).with_sealed_ceiling(
            "trigger-creator",
            vec![rule("bash", "git push *", PermissionV1Action::Ask)],
        );
        assert!(asks(&service, ask("git push origin"), sealed, once)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn what_is_not_about_a_project_stays_in_memory() {
        let e = engine("approvals-memory", Vec::new());
        let session = create_engine_session(&e);
        let saved = SavedApprovals::new(e.services.storage.clone());
        set_project(&e, "prj");
        assert!(!saved.add(&session.id, "doom_loop", &["bash".to_string()]));
        // Every folder outside a repository is the same "global" project.
        set_project(&e, GLOBAL_ID);
        assert!(!saved.add(&session.id, "bash", &["rm *".to_string()]));
        assert!(saved.rules(&session.id).is_empty());
        // It still holds for as long as the process runs.
        let service = restarted(&e);
        let none = || Policy::plain(Vec::new());
        let ask = || input(&session.id, "bash", "git log");
        let always = PermissionV1Reply::Always;
        assert!(asks(&service, ask(), none(), always).await.unwrap());
        assert!(!asks(&service, ask(), none(), always).await.unwrap());
    }
}
