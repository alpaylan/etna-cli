use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::manager::Manager;
use crate::service::job::JobManager;

/// Application state shared across all handlers
#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<RwLock<Manager>>,
    pub job_manager: Arc<JobManager>,
}

impl AppState {
    pub fn new(manager: Manager, job_manager: JobManager) -> Self {
        Self {
            manager: Arc::new(RwLock::new(manager)),
            job_manager: Arc::new(job_manager),
        }
    }

    /// Lock the manager for writing, with the registry freshly re-read from
    /// disk so changes made through the CLI are visible and never saved
    /// over. A poisoned lock (a handler panicked while holding it) is
    /// recovered instead of making every later request panic too.
    pub fn manager_mut(&self) -> RwLockWriteGuard<'_, Manager> {
        let mut guard = self.manager.write().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = guard.reload_experiments() {
            tracing::warn!("Failed to reload the experiment registry: {e:#}");
        }
        guard
    }

    /// Lock the manager for reading, after refreshing the registry.
    pub fn manager(&self) -> RwLockReadGuard<'_, Manager> {
        drop(self.manager_mut());
        self.manager.read().unwrap_or_else(|e| e.into_inner())
    }
}
