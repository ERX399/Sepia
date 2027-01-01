//! The console's clear-request-history as a background job. `DELETE
//! /api/v1/requests` starts the job and answers at once; the console follows
//! the deleted row count and re-reads the emptied log once the job ended.

use std::sync::{Arc, Mutex};

use serde::Serialize;

/// The clear job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct RequestClearSnapshot {
    pub started_at: String,
    /// `deleting`, `done` or `failed`.
    pub phase: &'static str,
    /// Request rows deleted so far (attempts and bodies cascade with them).
    pub deleted_rows: u64,
    /// Why the clear stopped, when the job ended failed.
    pub error: Option<String>,
    /// Whether the clear keeps the hourly usage statistics (issue #34): the
    /// details of the open current hour stay too.
    pub keep_stats: bool,
}

struct Progress {
    phase: &'static str,
    deleted_rows: u64,
    error: Option<String>,
    #[cfg(test)]
    before_end: Option<Box<dyn FnOnce() + Send>>,
}

pub struct RequestClearJob {
    started_at: String,
    keep_stats: bool,
    progress: Mutex<Progress>,
}

impl RequestClearJob {
    fn new(keep_stats: bool) -> Arc<Self> {
        #[cfg(test)]
        let _ = tests::BEFORE_REGISTER.try_with(|pause| {
            tokio::runtime::Handle::current().block_on(crate::job_test::bounded(pause.wait()))
        });
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            keep_stats,
            progress: Progress {
                phase: "deleting",
                deleted_rows: 0,
                error: None,
                #[cfg(test)]
                before_end: None,
            }
            .into(),
        })
    }

    pub fn snapshot(&self) -> RequestClearSnapshot {
        let progress = self.progress.lock().unwrap();
        RequestClearSnapshot {
            started_at: self.started_at.clone(),
            phase: progress.phase,
            deleted_rows: progress.deleted_rows,
            error: progress.error.clone(),
            keep_stats: self.keep_stats,
        }
    }

    /// Counts a deleted batch; the pause that follows it in `clear_requests`
    /// is what keeps concurrent inserts alive.
    pub fn add_deleted(&self, rows: u64) {
        self.progress.lock().unwrap().deleted_rows += rows;
    }

    /// Ends the job, with the reason when the clear stopped early.
    pub fn end(&self, phase: &'static str, error: Option<String>) {
        let mut progress = self.progress.lock().unwrap();
        #[cfg(test)]
        if let Some(observe) = progress.before_end.take() {
            observe();
        }
        progress.phase = phase;
        progress.error = error;
    }

    pub fn is_running(&self) -> bool {
        self.progress.lock().unwrap().phase == "deleting"
    }
}

/// The clear job started in this process, running or finished. Progress
/// lives here only — the durable outcome is the emptied request table.
#[derive(Clone, Default)]
pub struct RequestClearJobs(Arc<Mutex<Option<Arc<RequestClearJob>>>>);

impl RequestClearJobs {
    /// The job still running, if any.
    pub fn running(&self) -> Option<Arc<RequestClearJob>> {
        self.get().filter(|job| job.is_running())
    }

    /// The newest job of this process, running or finished.
    pub fn get(&self) -> Option<Arc<RequestClearJob>> {
        self.0.lock().unwrap().clone()
    }

    /// Only the caller that installs a new job may dispatch its worker.
    fn claim(&self, keep_stats: bool) -> (Arc<RequestClearJob>, bool) {
        let mut slot = self.0.lock().unwrap();
        if let Some(running) = slot.as_ref().filter(|job| job.is_running()) {
            return (running.clone(), false);
        }
        let job = RequestClearJob::new(keep_stats);
        *slot = Some(job.clone());
        (job, true)
    }

    #[cfg(test)]
    fn insert(&self, job: Arc<RequestClearJob>) -> Arc<RequestClearJob> {
        *self.0.lock().unwrap() = Some(job.clone());
        job
    }
}

/// Starts (or joins) the clear and returns at once: the rows go in the
/// background. The job publishes `requests` and `analytics` when it ended
/// done, so every open console re-reads the emptied log; a failed clear
/// publishes nothing and keeps its reason.
pub fn start_clear(state: &crate::server::AppState, keep_stats: bool) -> Arc<RequestClearJob> {
    let (job, created) = state.request_clear_jobs.claim(keep_stats);
    if !created {
        return job;
    }
    let task_state = state.clone();
    let task_job = job.clone();
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let outcome = task_state
            .store
            .clear_requests(Some(&task_job), keep_stats)
            .await;
        // A later batch can fail after earlier deletions have committed. Revoke
        // pre-clear refreshes before exposing either terminal phase to readers.
        task_state.all_time_cache.invalidate();
        match outcome {
            Ok(()) => {
                task_job.end("done", None);
                task_state.events.publish(&["requests", "analytics"]);
            }
            Err(message) => task_job.end("failed", Some(message)),
        }
    });
    job
}

#[cfg(test)]
mod tests {
    use super::{RequestClearJob, RequestClearJobs};

    tokio::task_local! {
        pub(super) static BEFORE_REGISTER: crate::job_test::Pause;
    }

    #[tokio::test]
    async fn concurrent_clears_share_one_worker_and_the_first_keep_stats() {
        use crate::job_test::{Pause, bounded};
        use serde_json::json;
        use std::{sync::Arc, time::Duration};

        let file = tempfile::NamedTempFile::new().unwrap();
        let store = crate::Store::connect(file.path()).await.unwrap();
        let mut state = crate::server::AppState::for_testing(store).await;
        state.all_time_cache = Default::default();
        state.all_time_cache.store("usage", json!(1));
        let mut events = state.events.subscribe();

        // Construction is between checking the empty slot and installing the
        // job. A separate running()/insert() pair leaves the slot unlocked here.
        let hold = state.store.rollup_lock.lock().await;
        let pause = Pause::default();
        let (arrived, release) = pause.arm();
        let caller = state.clone();
        let pending = tokio::task::spawn_blocking(move || {
            BEFORE_REGISTER.sync_scope(pause, || super::start_clear(&caller, true))
        });
        bounded(arrived).await.unwrap();
        let contender = state.clone();
        let joining = tokio::task::spawn_blocking(move || {
            let locked = matches!(
                contender.request_clear_jobs.0.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            release.send(()).unwrap();
            assert!(locked, "clear slot unlocked before registration");
            super::start_clear(&contender, false)
        });
        let owner = bounded(pending).await.unwrap();
        let joined = bounded(joining).await.unwrap();
        assert!(Arc::ptr_eq(&owner, &joined));
        assert!(joined.snapshot().keep_stats);
        assert!(Arc::ptr_eq(
            &owner,
            &state.request_clear_jobs.get().unwrap()
        ));
        assert!(Arc::ptr_eq(&owner, &super::start_clear(&state, false)));

        // Sample at the phase transition, not after the worker has returned.
        let cache = state.all_time_cache.clone();
        assert_eq!(cache.fresh("usage"), Some(json!(1)));
        let (sample, mut at_end) = tokio::sync::oneshot::channel();
        owner.progress.lock().unwrap().before_end = Some(Box::new(move || {
            sample.send(cache.stale("usage")).unwrap();
        }));
        drop(hold);

        // Drain all dispatched workers before counting completion events.
        let drain = state
            .maintenance()
            .enter(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(owner.snapshot().phase, "done");
        assert_eq!(at_end.try_recv().unwrap(), None);
        assert_eq!(events.try_recv().unwrap(), ["requests", "analytics"]);
        assert!(events.is_empty());
        drop(drain);

        let next = super::start_clear(&state, false);
        assert!(!Arc::ptr_eq(&owner, &next));
        assert!(!next.snapshot().keep_stats);
        bounded(events.recv()).await.unwrap();
        assert_eq!(next.snapshot().phase, "done");
    }

    #[test]
    fn a_job_counts_the_deleted_rows_until_it_ends() {
        let jobs = RequestClearJobs::default();
        assert!(jobs.running().is_none());
        let job = jobs.insert(RequestClearJob::new(false));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "deleting");
        assert_eq!(snapshot.deleted_rows, 0);
        assert!(snapshot.error.is_none());
        assert!(!snapshot.keep_stats);
        assert!(jobs.running().is_some());

        job.add_deleted(100);
        job.add_deleted(50);
        assert_eq!(job.snapshot().deleted_rows, 150);

        job.end("done", None);
        let snapshot = job.snapshot();
        assert_eq!((snapshot.phase, snapshot.deleted_rows), ("done", 150));
        assert!(!job.is_running());
        assert!(jobs.running().is_none());
        assert!(jobs.get().is_some());

        let failed = jobs.insert(RequestClearJob::new(true));
        failed.add_deleted(100);
        failed.end("failed", Some("database is locked".into()));
        let snapshot = jobs.get().unwrap().snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.deleted_rows, 100);
        assert_eq!(snapshot.error.as_deref(), Some("database is locked"));
        assert!(snapshot.keep_stats);
    }
}
