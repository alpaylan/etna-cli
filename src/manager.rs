use std::collections::HashMap;

use crate::error_context::Context as _;
use crate::{commands, config::EtnaConfig, experiment::ExperimentMetadata, store::Store};

pub struct Manager {
    pub experiments: HashMap<String, ExperimentMetadata>,
    pub store: Option<Store>,
    pub(crate) config: EtnaConfig,
}

impl Manager {
    pub fn load() -> anyhow::Result<Self> {
        // Get Etna configuration
        let etna_config = EtnaConfig::get_etna_config().context("Failed to get etna config")?;

        // Load all experiments
        let experiments_json_path = etna_config.experiments_path();
        if !experiments_json_path.exists() {
            tracing::warn!("Experiments tracking file does not exist at '{}', running 'etna setup' to create it", experiments_json_path.display());
            commands::config::setup::invoke(false)?;
        }
        let experiments = read_registry(&experiments_json_path)?;

        Ok(Self {
            experiments,
            store: None,
            config: etna_config,
        })
    }

    pub fn save_experiments(&self) -> anyhow::Result<()> {
        let experiments_json_path = self.config.experiments_path();
        crate::fs_util::write_json_atomically(&experiments_json_path, &self.experiments)
    }

    /// Re-read experiments.json, picking up changes other etna processes
    /// made since this manager loaded it (a long-running server otherwise
    /// serves, and later saves over, a stale registry).
    pub fn reload_experiments(&mut self) -> anyhow::Result<()> {
        let path = self.config.experiments_path();
        if path.exists() {
            self.experiments = read_registry(&path)?;
        }
        Ok(())
    }

    /// Apply `change` to the registry as one locked read-modify-write, so
    /// two processes registering or deleting experiments at once don't drop
    /// each other's changes.
    fn update_registry(
        &mut self,
        change: impl FnOnce(&mut HashMap<String, ExperimentMetadata>),
    ) -> anyhow::Result<()> {
        let lock_path = self.config.etna_dir.join("experiments.json.lock");
        let _lock = crate::fs_util::FileLock::exclusive(&lock_path)?;
        self.reload_experiments()?;
        change(&mut self.experiments);
        self.save_experiments()
    }

    pub fn get_experiment(&self, name: &str) -> Option<ExperimentMetadata> {
        let experiment = self.experiments.get(name).cloned();
        if let Some(ref experiment) = experiment {
            tracing::debug!("experiment '{}' is found: {:?}", name, experiment);
        } else {
            tracing::debug!("experiment '{}' is not found in etna", name);
        }
        experiment
    }
    pub fn retain_experiments<F>(&mut self, mut f: F) -> anyhow::Result<()>
    where
        F: FnMut(&ExperimentMetadata) -> bool,
    {
        self.update_registry(|experiments| experiments.retain(|_, exp| f(exp)))
    }

    pub fn add_experiment(
        &mut self,
        name: String,
        experiment: ExperimentMetadata,
    ) -> anyhow::Result<()> {
        self.update_registry(|experiments| {
            experiments.insert(name, experiment);
        })
    }

    pub fn set_store_path(&mut self, path: std::path::PathBuf) -> anyhow::Result<()> {
        self.store = Some(Store::new(path).context("Failed to load the experiment store")?);
        Ok(())
    }

    pub fn require_store(&self) -> anyhow::Result<&Store> {
        self.store.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "No experiment store is selected. Provide an experiment or run from an experiment directory."
            )
        })
    }

    pub fn require_store_mut(&mut self) -> anyhow::Result<&mut Store> {
        self.store.as_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "No experiment store is selected. Provide an experiment or run from an experiment directory."
            )
        })
    }
}

fn read_registry(path: &std::path::Path) -> anyhow::Result<HashMap<String, ExperimentMetadata>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read '{}'", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("Failed to parse '{}'", path.display()))
}
