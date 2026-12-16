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
