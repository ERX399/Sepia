//! The console's backup import (`POST /backups/import/finish`) as a
//! background job. The request still refuses an unknown caller, upload or
//! staged file at once; decrypting the whole archive to validate it — and,
//! for a recovery-mode import, the restore that follows — run off the
//! request while the console follows the job by its upload id.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde::Serialize;

use crate::{backup::DecryptWatch, server::AppState};

/// How many finished imports stay readable; the newest and every running
/// import always do.
const KEPT_FINISHED_IMPORTS: usize = 32;

/// The archive the import registered, once it did.
#[derive(Debug, Clone, Serialize)]
pub struct ImportedBackup {
    pub id: String,
}

/// The import job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct ImportSnapshot {
    /// The upload id the import finishes.
    pub import_id: String,
    pub started_at: String,
    /// `importing`, `restoring`, `done` or `failed`.
    pub phase: &'static str,
    /// Archive bytes decrypted so far.
    pub bytes_done: u64,
    /// The archive's size.
    pub bytes_total: u64,
    pub backup: Option<ImportedBackup>,
    /// Set the moment the restore started: it restarts the gateway, so this
    /// process may never observe the job's own `done` — the console follows
    /// the restore record from here.
    pub restore_id: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    bytes_done: u64,
    bytes_total: u64,
    backup: Option<ImportedBackup>,
    restore_id: Option<String>,
    /// `None` while the job runs.
    outcome: Option<Result<(), String>>,
}

pub struct ImportJob {
    import_id: String,
    started_at: String,
    progress: Mutex<Progress>,
}

impl ImportJob {
    pub fn snapshot(&self) -> ImportSnapshot {
        let progress = self.progress.lock().unwrap();
        ImportSnapshot {
            import_id: self.import_id.clone(),
            started_at: self.started_at.clone(),
            phase: progress.phase,
            bytes_done: progress.bytes_done,
            bytes_total: progress.bytes_total,
            backup: progress.backup.clone(),
            restore_id: progress.restore_id.clone(),
            error: progress
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.clone().err()),
        }
    }

    fn set_phase(&self, phase: &'static str) {
        self.progress.lock().unwrap().phase = phase;
    }
}

/// The import job follows the validating decrypt's bytes; unlike a check it
/// cannot be cancelled — the console only reads.
impl DecryptWatch for ImportJob {
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64) {
        let mut progress = self.progress.lock().unwrap();
        progress.bytes_done = bytes_done;
        if bytes_total > 0 {
            progress.bytes_total = bytes_total;
        }
    }
}

#[derive(Default)]
struct Registry {
    jobs: HashMap<String, Arc<ImportJob>>,
    /// Oldest completion first. Running jobs never take a history slot.
    finished: VecDeque<String>,
}

/// The import jobs started in this process, by upload id. Progress lives
/// here only — the registered backup (or the restore record) is the outcome.
#[derive(Clone, Default)]
pub struct BackupImportJobs(Arc<Mutex<Registry>>);

impl BackupImportJobs {
    /// The import of the upload, if this process started it.
    pub fn get(&self, import_id: &str) -> Option<Arc<ImportJob>> {
        self.0.lock().unwrap().jobs.get(import_id).cloned()
    }

    fn insert(&self, job: Arc<ImportJob>) {
        let mut registry = self.0.lock().unwrap();
        if registry.jobs.contains_key(&job.import_id) {
            registry.finished.retain(|id| id != &job.import_id);
        }
        registry.jobs.insert(job.import_id.clone(), job);
    }

    fn finish(&self, job: &Arc<ImportJob>, outcome: Result<(), String>) {
        // Serialize completion and eviction under the registry lock. Always
        // acquire it before the individual job lock, never across an await.
        let mut registry = self.0.lock().unwrap();
        if !registry
            .jobs
            .get(&job.import_id)
            .is_some_and(|current| Arc::ptr_eq(current, job))
        {
            return;
        }
        let mut progress = job.progress.lock().unwrap();
        if progress.outcome.is_some() {
            return;
        }
        progress.phase = if outcome.is_ok() { "done" } else { "failed" };
        progress.outcome = Some(outcome);
        registry.finished.push_back(job.import_id.clone());
        if registry.finished.len() > KEPT_FINISHED_IMPORTS {
            let oldest = registry.finished.pop_front().unwrap();
            registry.jobs.remove(&oldest);
        }
    }
}

/// Starts the import of a finished upload and returns at once; `part` is
/// the staged upload file. The archive is moved into `backups/` and decrypted
/// once to validate it (`importing`); a failed validation removes the staged
/// file, so nothing is left behind. `restore` marks the recovery caller,
/// whose import continues into the restore (`restoring`) that replaces this
/// gateway's data and restarts it.
pub fn start_import(
    state: &AppState,
    import_id: &str,
    part: PathBuf,
    recovery_password: &str,
    restore: bool,
) -> Arc<ImportJob> {
    let job = Arc::new(ImportJob {
        import_id: import_id.to_string(),
        started_at: chrono::Utc::now().to_rfc3339(),
        progress: Progress {
            phase: "importing",
            // The staged file's size, until the decrypt reports the archive.
            bytes_total: std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0),
            ..Default::default()
        }
        .into(),
    });
    state.backup_import_jobs.insert(job.clone());
    let (task_state, task_job) = (state.clone(), job.clone());
    let phrase = recovery_password.to_string();
    tokio::spawn(async move {
        let outcome = run(&task_state, &task_job, &part, &phrase, restore).await;
        task_state.backup_import_jobs.finish(&task_job, outcome);
    });
    job
}

async fn run(
    state: &AppState,
    job: &Arc<ImportJob>,
    part: &std::path::Path,
    phrase: &str,
    restore: bool,
) -> Result<(), String> {
    let record =
        match crate::backup::import_archive(&state.data_directory, part, phrase, Some(job.clone()))
            .await
        {
            Ok(record) => record,
            Err(message) => {
                let _ = std::fs::remove_file(part);
                return Err(message);
            }
        };
    job.progress.lock().unwrap().backup = Some(ImportedBackup {
        id: record.id.clone(),
    });
    if !restore {
        return Ok(());
    }
    job.set_phase("restoring");
    let backup_id = record.id.as_str();
    match crate::admin::start_restore(state.clone(), backup_id, phrase).await {
        Ok(restore_id) => {
            job.progress.lock().unwrap().restore_id = Some(restore_id);
            Ok(())
        }
        Err((_status, message)) => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn register(jobs: &BackupImportJobs, n: usize) -> Arc<ImportJob> {
        let job = Arc::new(ImportJob {
            import_id: n.to_string(),
            started_at: String::new(),
            progress: Progress {
                phase: "importing",
                ..Default::default()
            }
            .into(),
        });
        jobs.insert(job.clone());
        job
    }

    #[test]
    fn insert_33_keeps_recent_completions() {
        let jobs = BackupImportJobs::default();
        for n in 1..=32 {
            jobs.finish(&register(&jobs, n), Ok(()));
        }
        let next = register(&jobs, 33);
        for n in 1..=33 {
            assert!(jobs.get(&n.to_string()).is_some(), "missing {n} on insert");
        }
        jobs.finish(&next, Ok(()));
        assert!(jobs.get("1").is_none());
        for n in 2..=33 {
            assert_eq!(jobs.get(&n.to_string()).unwrap().snapshot().phase, "done");
        }
    }

    #[test]
    fn finish_order_bounds_history_independent_of_running() {
        for order in [
            (0..40).rev().collect::<Vec<_>>(),
            (0..40).map(|i| i * 13 % 40).collect(),
        ] {
            let jobs = BackupImportJobs::default();
            let all: Vec<_> = (0..42).map(|n| register(&jobs, n)).collect();
            all[41].set_phase("restoring");
            for (index, &n) in order.iter().enumerate() {
                let outcome = if index % 2 == 0 {
                    Ok(())
                } else {
                    Err("failed".into())
                };
                jobs.finish(&all[n], outcome.clone());
                jobs.finish(&all[n], Err("duplicate".into()));
                let snapshot = all[n].snapshot();
                assert_eq!(
                    snapshot.phase,
                    if outcome.is_ok() { "done" } else { "failed" }
                );
                assert_eq!(snapshot.error, outcome.err());
                let evicted = (index + 1).saturating_sub(32);
                for (number, job) in all.iter().enumerate() {
                    let id = &job.import_id;
                    let expired = order[..evicted].contains(&number);
                    assert_eq!(jobs.get(id).is_some(), !expired, "step {index}, id {id}");
                }
            }
            assert_eq!(jobs.get("40").unwrap().snapshot().phase, "importing");
            assert_eq!(jobs.get("41").unwrap().snapshot().phase, "restoring");
        }
    }

    #[test]
    fn replacing_an_id_discards_its_old_queue_entry_and_ignores_late_callbacks() {
        let jobs = BackupImportJobs::default();
        let first = register(&jobs, 0);
        jobs.finish(&first, Ok(()));
        let stale = register(&jobs, 0);
        let current = register(&jobs, 0);
        jobs.finish(&stale, Err("late".into()));
        for i in 1..=32 {
            jobs.finish(&register(&jobs, i), Ok(()));
        }
        assert!(Arc::ptr_eq(&jobs.get("0").unwrap(), &current));
        assert_eq!(current.snapshot().phase, "importing");
        assert!(jobs.get("1").is_some());
        jobs.finish(&current, Ok(()));
        assert!(jobs.get("1").is_none());
        assert_eq!(jobs.get("0").unwrap().snapshot().phase, "done");
    }

    #[test]
    fn readers_observe_a_consistent_phase_and_outcome() {
        let jobs = BackupImportJobs::default();
        let job = register(&jobs, 1);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                let snapshot = jobs.get("1").unwrap().snapshot();
                assert!(matches!(
                    (snapshot.phase, snapshot.error.as_deref()),
                    ("importing", None) | ("failed", Some("invalid"))
                ));
            });
            barrier.wait();
            jobs.finish(&job, Err("invalid".into()));
        });
        assert_eq!(jobs.get("1").unwrap().snapshot().phase, "failed");
    }
}
