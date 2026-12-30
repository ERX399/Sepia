//! The console's manual replica sync as a background job. `POST
//! /api/v1/site/sync` starts the job and answers at once; the console follows
//! the sync through its phases and reads the result once it ended. (The
//! periodic loop and the pairing's first sync run `sync_once` directly.)

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};

/// Serialises every `sync_once` run of this process — the periodic loop, the
/// manual job and the pairing's first sync. Two cycles at once would download
/// two snapshots and apply the older over the newer configuration.
static SYNC_TURN: AsyncMutex<()> = AsyncMutex::const_new(());

/// Waits for the running sync cycle to end; the guard owns the cycle.
pub async fn sync_turn() -> MutexGuard<'static, ()> {
    SYNC_TURN.lock().await
}

/// The manual sync job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct SiteSyncSnapshot {
    pub started_at: String,
    /// `backfill`, `manifest`, `snapshot`, `apply`, `refresh`, `done` or `failed`.
    pub phase: &'static str,
    /// The `GET /api/v1/site` value with `ok`, once the job ended and the
    /// site could still be read.
    pub result: Option<serde_json::Value>,
    /// The failure's code, when the job ended failed.
    pub error: Option<String>,
}

struct Progress {
    phase: &'static str,
    ended: bool,
    result: Option<serde_json::Value>,
    error: Option<String>,
}

pub struct SiteSyncJob {
    started_at: String,
    progress: Mutex<Progress>,
}

struct SyncWorker(Arc<SiteSyncJob>);

impl Drop for SyncWorker {
    fn drop(&mut self) {
        if self.0.is_running() {
            self.0.end("failed", None, Some("sync_interrupted".into()));
        }
    }
}

impl SiteSyncJob {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            progress: Progress {
                phase: "backfill",
                ended: false,
                result: None,
                error: None,
            }
            .into(),
        })
    }

    pub fn snapshot(&self) -> SiteSyncSnapshot {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        SiteSyncSnapshot {
            started_at: self.started_at.clone(),
            phase: progress.phase,
            result: progress.result.clone(),
            error: progress.error.clone(),
        }
    }

    /// Records the stage `sync_once` is entering.
    pub fn set_phase(&self, phase: &'static str) {
        self.progress.lock().unwrap().phase = phase;
    }

    /// Records the outcome: the site value with `ok` (when it could be read)
    /// and, for a failed sync, the failure's code.
    pub fn end(
        &self,
        phase: &'static str,
        result: Option<serde_json::Value>,
        error: Option<String>,
    ) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        progress.phase = phase;
        progress.ended = true;
        progress.result = result;
        progress.error = error;
    }

    pub fn is_running(&self) -> bool {
        !self
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ended
    }
}

/// The manual sync job started in this process, running or finished. Progress
/// lives here only — the durable outcome is the stored link and sync state.
#[derive(Clone, Default)]
pub struct SiteSyncJobs(Arc<Mutex<Option<Arc<SiteSyncJob>>>>);

impl SiteSyncJobs {
    /// The job still running, if any.
    pub fn running(&self) -> Option<Arc<SiteSyncJob>> {
        self.get().filter(|job| job.is_running())
    }

    /// The newest job of this process, running or finished.
    pub fn get(&self) -> Option<Arc<SiteSyncJob>> {
        self.0.lock().unwrap().clone()
    }

    /// Take the first response before dispatch, even if the worker finishes immediately.
    pub(crate) fn start<F>(&self, run: impl FnOnce(Arc<SiteSyncJob>) -> F) -> SiteSyncSnapshot
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (job, created) = self.claim();
        if !created {
            return job.snapshot();
        }
        // Cover both constructing the future and dropping it before dispatch.
        let worker = SyncWorker(job.clone());
        let answer = job.snapshot();
        let task = run(job);
        tokio::spawn(async move {
            let _worker = worker;
            task.await;
        });
        answer
    }

    fn claim(&self) -> (Arc<SiteSyncJob>, bool) {
        let job = SiteSyncJob::new();
        let mut slot = self.0.lock().unwrap();
        if let Some(running) = slot.as_ref().filter(|known| known.is_running()) {
            return (running.clone(), false);
        }
        *slot = Some(job.clone());
        (job, true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::SiteSyncJobs;

    #[tokio::test]
    async fn panicking_sync_releases_its_slot() {
        let jobs = SiteSyncJobs::default();
        jobs.start(|job| async move {
            job.set_phase("apply");
            panic!("interrupted sync");
        });
        let first = jobs.get().unwrap();
        crate::job_test::bounded(async {
            while first.is_running() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let snapshot = first.snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.error.as_deref(), Some("sync_interrupted"));
        assert!(jobs.claim().1);
    }

    #[tokio::test]
    async fn manual_sync_one_owner() {
        use crate::job_test::{bounded, race};
        use std::sync::Arc;
        use tokio::sync::{mpsc, oneshot};

        let jobs = SiteSyncJobs::default();
        let callers = jobs.clone();
        let (started, mut runs) = mpsc::unbounded_channel();
        let (recorded, mut failures) = mpsc::unbounded_channel();
        let answers = race(move |_, barrier| {
            let empty = callers.running().is_none();
            barrier.wait();
            assert!(empty);
            callers.start(|job| {
                let (release, resume) = oneshot::channel();
                started.send((job.clone(), release)).unwrap();
                let recorded = recorded.clone();
                async move {
                    resume.await.unwrap();
                    recorded.send(()).unwrap();
                    job.end("failed", Some(json!({"ok": false})), Some("offline".into()));
                }
            })
        })
        .await;

        let (owner, release) = bounded(runs.recv()).await.unwrap();
        assert!(bounded(runs.recv()).await.is_none());
        assert!(Arc::ptr_eq(&owner, &jobs.get().unwrap()));
        for answer in answers {
            assert_eq!(answer.started_at, owner.snapshot().started_at);
            assert_eq!(answer.phase, "backfill");
        }
        owner.set_phase("manifest");
        let (joined, created) = jobs.claim();
        assert!(!created && Arc::ptr_eq(&joined, &owner));
        assert_eq!(jobs.get().unwrap().snapshot().phase, "manifest");
        release.send(()).unwrap();
        bounded(failures.recv()).await.unwrap();
        assert!(bounded(failures.recv()).await.is_none());
        let failed = jobs.get().unwrap().snapshot();
        assert_eq!(failed.phase, "failed");
        assert_eq!(failed.error.as_deref(), Some("offline"));

        let next = jobs.start(|job| async move { job.end("done", None, None) });
        assert_eq!(next.phase, "backfill");
        assert!(!Arc::ptr_eq(&owner, &jobs.get().unwrap()));
    }

    #[test]
    fn a_job_reports_its_phase_until_it_ends() {
        let jobs = SiteSyncJobs::default();
        assert!(jobs.running().is_none());
        let (job, created) = jobs.claim();
        assert!(created);
        assert_eq!(job.snapshot().phase, "backfill");
        assert!(job.is_running());

        for phase in ["manifest", "snapshot", "apply", "refresh"] {
            job.set_phase(phase);
            assert_eq!(job.snapshot().phase, phase);
        }
        assert!(jobs.running().is_some());

        job.end("done", Some(json!({"ok": true})), None);
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "done");
        assert_eq!(snapshot.result.as_ref().unwrap()["ok"], true);
        assert!(snapshot.error.is_none());
        assert!(!job.is_running());
        assert!(jobs.running().is_none());
        assert!(jobs.get().is_some());

        // A later job replaces the finished one and keeps its failure code.
        let (failed, created) = jobs.claim();
        assert!(created);
        assert!(jobs.running().is_some());
        failed.end(
            "failed",
            Some(json!({"ok": false})),
            Some("token_rejected".into()),
        );
        let snapshot = jobs.get().unwrap().snapshot();
        assert_eq!(snapshot.phase, "failed");
        assert_eq!(snapshot.error.as_deref(), Some("token_rejected"));
        assert_eq!(snapshot.result.unwrap()["ok"], false);
    }
}
