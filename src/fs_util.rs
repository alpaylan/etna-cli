use std::io::Write as _;
use std::path::Path;

use crate::error_context::Context as _;

/// Serialize `value` as pretty JSON and replace `path` atomically.
///
/// Writes to a temporary file in the same directory, then renames it over the
/// destination. A crash or serialization error leaves the previous contents
/// intact instead of truncating `path` to an empty or half-written file, which
/// is what `File::create` + `to_writer` would do.
pub(crate) fn write_json_atomically<T: serde::Serialize>(
    path: &Path,
    value: &T,
) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "Failed to create a temporary file next to '{}'",
            path.display()
        )
    })?;
    serde_json::to_writer_pretty(&mut tmp, value)
        .with_context(|| format!("Failed to serialize JSON for '{}'", path.display()))?;
    tmp.flush()
        .with_context(|| format!("Failed to flush temporary file for '{}'", path.display()))?;
    tmp.persist(path)
        .with_context(|| format!("Failed to replace '{}'", path.display()))?;
    Ok(())
}

/// Reject names that would escape, or collapse onto, the directory they are
/// joined to. Experiment and workload names become single path components
/// (`<root>/<name>`, `<experiment>/workloads/<name>`), and some of those
/// paths are later passed to `remove_dir_all` or `rename`, so `..`, `.`, an
/// empty string, a separator or an absolute path must never get through.
/// `kind` names the thing being validated for the error message.
pub(crate) fn validate_path_component(kind: &str, name: &str) -> anyhow::Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(|c| c == '\0' || c.is_control());
    if bad {
        anyhow::bail!(
            "Invalid {kind} name {name:?}: it must be a single, non-empty path component \
             (no '/', '\\', '.' or '..')"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_path_component;

    #[test]
    fn rejects_names_that_escape_or_collapse() {
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "../x",
            "x/../../y",
            "a\\b",
            "/abs",
            "a\0b",
            "a\nb",
        ] {
            assert!(
                validate_path_component("experiment", bad).is_err(),
                "accepted {bad:?}"
            );
        }
        for good in ["bst", "my-exp_1", "a..b", ".hidden", "Ünïcode"] {
            assert!(
                validate_path_component("experiment", good).is_ok(),
                "rejected {good:?}"
            );
        }
    }
}

/// An advisory exclusive lock on a file, held until dropped. Used to keep
/// concurrent etna processes (CLI and server alike) from interleaving
/// read-modify-write cycles on shared files, or running the same experiment
/// twice at once. On non-Unix platforms it is a no-op.
pub struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    fn open(path: &Path) -> anyhow::Result<std::fs::File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create '{}'", parent.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("Failed to open lock file '{}'", path.display()))
    }

    /// Block until the lock is ours.
    pub(crate) fn exclusive(path: &Path) -> anyhow::Result<Self> {
        let file = Self::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("Failed to lock '{}'", path.display()));
            }
        }
        Ok(Self { _file: file })
    }

    /// Take the lock if it is free; `Ok(None)` if another holder has it.
    pub(crate) fn try_exclusive(path: &Path) -> anyhow::Result<Option<Self>> {
        let file = Self::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                    return Ok(None);
                }
                return Err(err).with_context(|| format!("Failed to lock '{}'", path.display()));
            }
        }
        Ok(Some(Self { _file: file }))
    }
}

/// A stable (across processes and etna versions) 64-bit FNV-1a hash, for
/// naming per-path lock files.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(all(test, unix))]
mod lock_tests {
    use super::FileLock;

    #[test]
    fn second_try_lock_fails_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = FileLock::try_exclusive(&path).unwrap();
        assert!(first.is_some());
        assert!(FileLock::try_exclusive(&path).unwrap().is_none());
        drop(first);
        assert!(FileLock::try_exclusive(&path).unwrap().is_some());
    }
}

/// Test-only: set environment variables for the guard's lifetime, restoring
/// what was there before on drop (also when the test panics), so one test's
/// settings don't leak into the next test in the same process. Use with
/// `#[serial]`: the environment is process-wide.
#[cfg(test)]
pub(crate) struct EnvGuard(Vec<(String, Option<std::ffi::OsString>)>);

#[cfg(test)]
impl EnvGuard {
    pub(crate) fn set(vars: &[(&str, &str)]) -> Self {
        let saved = vars
            .iter()
            .map(|(k, v)| {
                let old = std::env::var_os(k);
                std::env::set_var(k, v);
                (k.to_string(), old)
            })
            .collect();
        EnvGuard(saved)
    }
}

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, old) in self.0.drain(..) {
            match old {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
    }
}
