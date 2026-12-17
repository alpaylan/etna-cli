use std::path::{Path, PathBuf};

use tracing::debug;

use crate::error_context::Context;

const ETNA_COMMITTER_NAME: &str = "ETNA Commit Bot";
const ETNA_COMMITTER_EMAIL: &str = "etna-bot@users.noreply.github.com";

pub(crate) fn initialize_git_repo(path: &PathBuf, msg: &str) -> anyhow::Result<()> {
    let repo_path = path.display().to_string();
    // Initialize a git repository
    let git_repo = git2::Repository::init(path)
        .with_context(|| format!("Failed to initialize git repository at '{repo_path}'"))?;
    let mut index = git_repo
        .index()
        .with_context(|| format!("Failed to get index for repo '{repo_path}'"))?;
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .with_context(|| format!("Failed to add files to index for repo '{repo_path}'"))?;
    index
        .write()
        .with_context(|| format!("Failed to write index for repo '{repo_path}'"))?;
    let tree_id = index
        .write_tree()
        .with_context(|| format!("Failed to write tree for repo '{repo_path}'"))?;
    let tree = git_repo
        .find_tree(tree_id)
        .with_context(|| format!("Failed to find tree for repo '{repo_path}'"))?;

    if let Ok(head) = git_repo.head() {
        if let Ok(head_commit) = head.peel_to_commit() {
            if head_commit.tree_id() == tree_id {
                debug!("No changes detected; skipping commit");
                return Ok(());
            }
        }
    }

    let signature = git2::Signature::now(ETNA_COMMITTER_NAME, ETNA_COMMITTER_EMAIL)
        .with_context(|| format!("Failed to create signature for repo '{repo_path}'"))?;
    git_repo
        .commit(Some("HEAD"), &signature, &signature, msg, &tree, &[])
        .with_context(|| format!("Failed to commit in repo '{repo_path}'"))?;
    Ok(())
}

/// Commit the entire repo with the given message.
pub(crate) fn commit(repo_path: &Path, message: &str) -> anyhow::Result<String> {
    debug!("repo path: {}", repo_path.display());
    let repo_display = repo_path.display().to_string();
    let git_repo = git2::Repository::open_ext(
        repo_path,
        git2::RepositoryOpenFlags::NO_SEARCH,
        std::iter::empty::<&std::ffi::OsStr>(),
    )
    .with_context(|| {
        format!(
            "Failed to open git repository at '{}' without parent search",
            repo_display
        )
    })?;

    let mut index = git_repo
        .index()
        .with_context(|| format!("Failed to get index for repo '{repo_display}'"))?;
    // Don't clear the index: existing submodule gitlinks (mode 160000) are
    // tracked there from the parent commit and have no representation as
    // ordinary files on disk, so a clear-and-readd loop drops them. Instead
    // we layer add_all (new + modified files) and update_all (deletions of
    // previously-tracked files) on top of the existing index, which matches
    // `git add -A` semantics and preserves gitlinks.

    let mut last_seen_path: Option<String> = None;
    let mut last_skipped_nested_repo: Option<String> = None;
    let repo_root = repo_path.to_path_buf();
    index
        .add_all(
            ["*"],
            git2::IndexAddOption::DEFAULT,
            Some(&mut |path, _| {
                let p = path.display().to_string();
                last_seen_path = Some(p.clone());
                // Embedded repositories appear as directory-style matches (e.g. "foo/").
                // Skip only those nested repo roots; keep normal directory traversal behavior.
                if p.ends_with('/') {
                    let nested_root = repo_root.join(path);
                    if nested_root.join(".git").exists() {
                        last_skipped_nested_repo = Some(p);
                        return 1; // Skip this matched path and continue.
                    }
                }
                0
            }),
        )
        .with_context(|| match last_seen_path {
            Some(ref p) => match last_skipped_nested_repo {
                Some(ref skipped) => format!(
                    "Failed to add files to index for repo '{repo_display}' (last path: '{p}', skipped nested repo: '{skipped}')"
                ),
                None => {
                    format!("Failed to add files to index for repo '{repo_display}' (last path: '{p}')")
                }
            },
            None => format!("Failed to add files to index for repo '{repo_display}'"),
        })?;

    // Reflect deletions of previously-tracked files (e.g. a manual `rm` or
    // `git rm`) so the auto-commit doesn't keep stale entries. update_all
    // only touches paths already in the index, so it can't re-introduce
    // submodule contents or other files that were intentionally absent.
    index
        .update_all(["*"], None)
        .with_context(|| format!("Failed to update index for repo '{repo_display}'"))?;

    index
        .write()
        .with_context(|| format!("Failed to write index for repo '{repo_display}'"))?;
    debug!(
        "index {:?}",
        index
            .iter()
            .map(|entry| std::ffi::CString::new(&entry.path[..]).unwrap())
            .collect::<Vec<_>>()
    );

    let tree_id = index
        .write_tree()
        .with_context(|| format!("Failed to write tree for repo '{repo_display}'"))?;
    let tree = git_repo
        .find_tree(tree_id)
        .with_context(|| format!("Failed to find tree for repo '{repo_display}'"))?;

    // Nothing changed since HEAD: don't add an empty bot commit (#54).
    // Every run commits before and after, so these piled up quickly.
    if let Ok(head) = git_repo.head().and_then(|h| h.peel_to_commit()) {
        if head.tree_id() == tree_id {
            debug!("nothing to commit in '{repo_display}', keeping HEAD");
            return Ok(head.id().to_string());
        }
    }

    let signature = git2::Signature::now(ETNA_COMMITTER_NAME, ETNA_COMMITTER_EMAIL)
        .with_context(|| format!("Failed to create signature for repo '{repo_display}'"))?;

    git_repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            &format!("automated commit: '{message}'",),
            &tree,
            &[&git_repo
                .head()
                .with_context(|| format!("Failed to get head for repo '{repo_display}'"))?
                .peel_to_commit()
                .with_context(|| {
                    format!("Failed to peel head to commit for repo '{repo_display}'")
                })?],
        )
        .with_context(|| format!("Failed to commit in repo '{repo_display}'"))?;

    let head = git_repo
        .head()
        .with_context(|| format!("Failed to get head for repo '{repo_display}'"))?;
    let head = head
        .peel_to_commit()
        .with_context(|| format!("Failed to peel head to commit for repo '{repo_display}'"))?;
    Ok(head.id().to_string())
}

/// The commit checked out at `dir` and whether the tree has uncommitted
/// changes, or `None` if `dir` isn't in a git work tree.
pub(crate) fn source_state(dir: &Path) -> Option<(String, bool)> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "HEAD"])?;
    let dirty = git(&["status", "--porcelain", "--", "."]).is_some_and(|s| !s.is_empty());
    Some((commit, dirty))
}

/// Get the hash of the head of a git repository
pub(crate) fn _head_hash(repo_path: &Path) -> anyhow::Result<String> {
    let git_repo = git2::Repository::open(repo_path).context("Failed to open git repository")?;
    let head = git_repo.head().context("Failed to get head")?;
    let head = head.peel_to_commit().context("Failed to peel to commit")?;
    Ok(head.id().to_string())
}

/// `ETNA_OFFLINE=1` means "don't hit the network." Local paths (`file://`,
/// absolute filesystem paths) don't, so they're allowed through.
fn is_local_git_url(url: &str) -> bool {
    url.starts_with("file://") || Path::new(url).is_absolute()
}

/// Run `git <args>` and fail with `what` if it can't start or exits non-zero.
fn run_git(args: &[&std::ffi::OsStr], what: &str) -> anyhow::Result<()> {
    let status = std::process::Command::new("git")
        .args(args)
        .status()
        .with_context(|| format!("Failed to invoke '{what}'"))?;
    if !status.success() {
        anyhow::bail!("{what} failed with status {status}");
    }
    Ok(())
}

/// Whether `reference` names a branch or tag on `url`. `git clone --branch`
/// and `git submodule add --branch` accept only those; anything else (a
/// commit SHA, `HEAD~1`) must be cloned first and checked out after.
fn is_named_ref(url: &str, reference: &str) -> bool {
    let name = reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/tags/"))
        .unwrap_or(reference);
    std::process::Command::new("git")
        .args(["ls-remote", "--exit-code", "--heads", "--tags", url, name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Check out `reference` (typically a commit SHA) as a detached HEAD in the
/// clone at `dir`, fetching it from `origin` first when the clone doesn't
/// have it (a commit that no branch reaches, for example).
fn checkout_detached(dir: &Path, reference: &str) -> anyhow::Result<()> {
    let checkout = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["checkout", "--quiet", "--detach", reference])
        .stderr(std::process::Stdio::null())
        .status()
        .with_context(|| format!("Failed to invoke 'git checkout {reference}'"))?;
    if checkout.success() {
        return Ok(());
    }
    let d = dir.as_os_str();
    run_git(
        &[
            "-C".as_ref(),
            d,
            "fetch".as_ref(),
            "--quiet".as_ref(),
            "origin".as_ref(),
            reference.as_ref(),
        ],
        &format!("git -C {} fetch origin {reference}", dir.display()),
    )
    .with_context(|| format!("'{reference}' is not a branch, tag, or reachable commit"))?;
    run_git(
        &[
            "-C".as_ref(),
            d,
            "checkout".as_ref(),
            "--quiet".as_ref(),
            "--detach".as_ref(),
            "FETCH_HEAD".as_ref(),
        ],
        &format!("git -C {} checkout FETCH_HEAD", dir.display()),
    )
}

fn clone_impl(
    url: &str,
    reference: Option<&str>,
    dest: &Path,
    recursive: bool,
) -> anyhow::Result<()> {
    if std::env::var_os("ETNA_OFFLINE").is_some() && !is_local_git_url(url) {
        anyhow::bail!("Cannot clone '{}' while ETNA_OFFLINE is set", url);
    }
    let named = reference.filter(|r| is_named_ref(url, r));
    let mut args: Vec<&std::ffi::OsStr> = vec!["clone".as_ref()];
    // A partial clone: full history (so any ref can be checked out later),
    // file contents fetched only for what is checked out. Local clones copy
    // objects directly and don't support filters.
    if !is_local_git_url(url) {
        args.push("--filter=blob:none".as_ref());
    }
    if recursive {
        args.push("--recurse-submodules".as_ref());
    }
    if let Some(r) = named {
        args.push("--branch".as_ref());
        args.push(r.as_ref());
    }
    args.push(url.as_ref());
    args.push(dest.as_os_str());
    let what = if recursive {
        format!("git clone --recurse-submodules {url}")
    } else {
        format!("git clone {url}")
    };
    run_git(&args, &what)?;

    if let (Some(r), None) = (reference, named) {
        checkout_detached(dest, r)?;
        if recursive {
            let d = dest.as_os_str();
            run_git(
                &[
                    "-C".as_ref(),
                    d,
                    "submodule".as_ref(),
                    "update".as_ref(),
                    "--init".as_ref(),
                    "--recursive".as_ref(),
                ],
                &format!(
                    "git -C {} submodule update --init --recursive",
                    dest.display()
                ),
            )?;
        }
    }
    Ok(())
}

/// Shell out to `git clone <url> <dest>` and check out `reference` if given:
/// a branch or tag via `--branch`, anything else (such as a commit SHA)
/// after cloning. Refuses when `ETNA_OFFLINE` is set and the URL is not a
/// local path.
pub(crate) fn git_clone(url: &str, reference: Option<&str>, dest: &Path) -> anyhow::Result<()> {
    clone_impl(url, reference, dest, false)
}

/// Like `git_clone` but passes `--recurse-submodules` so submodule'd workloads
/// come down with the experiment.
pub(crate) fn git_clone_recursive(
    url: &str,
    reference: Option<&str>,
    dest: &Path,
) -> anyhow::Result<()> {
    clone_impl(url, reference, dest, true)
}

/// Run `git -C <repo> submodule add [--branch <ref>] <url> <path_in_repo>`
/// (a commit `reference` is checked out after adding instead),
/// then initialise any nested submodules inside the freshly added repo so a
/// workload that itself depends on submodules (e.g. a shared support lib)
/// arrives with its full source tree populated. The caller is responsible for
/// committing the resulting staged changes (`.gitmodules` + the new submodule
/// gitlink).
pub(crate) fn git_submodule_add(
    repo: &Path,
    url: &str,
    reference: Option<&str>,
    path_in_repo: &Path,
) -> anyhow::Result<()> {
    if std::env::var_os("ETNA_OFFLINE").is_some() && !is_local_git_url(url) {
        anyhow::bail!("Cannot add submodule '{}' while ETNA_OFFLINE is set", url);
    }
    let named = reference.filter(|r| is_named_ref(url, r));
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(repo).arg("submodule").arg("add");
    if let Some(r) = named {
        cmd.arg("--branch").arg(r);
    }
    cmd.arg(url).arg(path_in_repo);
    let status = cmd.status().with_context(|| {
        format!(
            "Failed to invoke 'git -C {} submodule add {}'",
            repo.display(),
            url
        )
    })?;
    if !status.success() {
        anyhow::bail!(
            "git submodule add {} in {} failed with status {}",
            url,
            repo.display(),
            status
        );
    }

    let added_path = repo.join(path_in_repo);

    // When `path_in_repo` already held a clone, `submodule add` adopts it in
    // place, git directory and all; move that under the superproject's
    // `.git/modules` like any other submodule. A no-op otherwise.
    run_git(
        &[
            "-C".as_ref(),
            repo.as_os_str(),
            "submodule".as_ref(),
            "absorbgitdirs".as_ref(),
            "--".as_ref(),
            path_in_repo.as_os_str(),
        ],
        &format!("git -C {} submodule absorbgitdirs", repo.display()),
    )?;

    // A commit (not a branch or tag) can't go through `--branch`: check it
    // out in the new submodule and stage the gitlink at that commit.
    if let (Some(r), None) = (reference, named) {
        checkout_detached(&added_path, r)?;
        run_git(
            &[
                "-C".as_ref(),
                repo.as_os_str(),
                "add".as_ref(),
                path_in_repo.as_os_str(),
            ],
            &format!("git -C {} add {}", repo.display(), path_in_repo.display()),
        )?;
    }

    // `git submodule add` does not recurse, so nested submodules end up as
    // empty gitlinks. Fix that up in a second pass scoped to the new path.
    let nested_status = std::process::Command::new("git")
        .arg("-C")
        .arg(&added_path)
        .arg("submodule")
        .arg("update")
        .arg("--init")
        .arg("--recursive")
        .status()
        .with_context(|| {
            format!(
                "Failed to invoke 'git -C {} submodule update --init --recursive'",
                added_path.display()
            )
        })?;
    if !nested_status.success() {
        anyhow::bail!(
            "git submodule update --init --recursive in {} failed with status {}",
            added_path.display(),
            nested_status
        );
    }
    Ok(())
}

/// Run `git -C <repo> submodule deinit -f <path>` followed by `git -C <repo>
/// rm -f <path>` so a removed workload leaves the outer repo in a clean,
/// committable state (both `.gitmodules` update and the gitlink removal are
/// staged).
pub(crate) fn git_submodule_remove(repo: &Path, path_in_repo: &Path) -> anyhow::Result<()> {
    let deinit = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("submodule")
        .arg("deinit")
        .arg("-f")
        .arg(path_in_repo)
        .status()
        .with_context(|| {
            format!(
                "Failed to invoke 'git -C {} submodule deinit {}'",
                repo.display(),
                path_in_repo.display()
            )
        })?;
    if !deinit.success() {
        anyhow::bail!(
            "git submodule deinit {} in {} failed with status {}",
            path_in_repo.display(),
            repo.display(),
            deinit
        );
    }
    let rm = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("rm")
        .arg("-f")
        .arg(path_in_repo)
        .status()
        .with_context(|| {
            format!(
                "Failed to invoke 'git -C {} rm {}'",
                repo.display(),
                path_in_repo.display()
            )
        })?;
    if !rm.success() {
        anyhow::bail!(
            "git rm {} in {} failed with status {}",
            path_in_repo.display(),
            repo.display(),
            rm
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repo with two commits on `main` and a tag on the first.
    fn upstream() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("f"), "1").unwrap();
        git(dir.path(), &["add", "f"]);
        git(dir.path(), &["commit", "-q", "-m", "one"]);
        let first = git(dir.path(), &["rev-parse", "HEAD"]);
        git(dir.path(), &["tag", "v1"]);
        std::fs::write(dir.path().join("f"), "2").unwrap();
        git(dir.path(), &["commit", "-q", "-am", "two"]);
        let second = git(dir.path(), &["rev-parse", "HEAD"]);
        (dir, first, second)
    }

    /// Regression for #28: `--ref <sha>` went to `git clone --branch`, which
    /// only takes branch and tag names.
    #[test]
    fn clone_accepts_a_commit_sha_branch_or_tag() {
        let (up, first, second) = upstream();
        let url = up.path().to_str().unwrap();
        let out = tempfile::tempdir().unwrap();

        for (i, (reference, want)) in [
            (Some(first.as_str()), &first),
            (Some(&first[..10]), &first),
            (Some("main"), &second),
            (Some("v1"), &first),
            (None, &second),
        ]
        .into_iter()
        .enumerate()
        {
            let dest = out.path().join(i.to_string());
            git_clone(url, reference, &dest).unwrap();
            assert_eq!(
                &git(&dest, &["rev-parse", "HEAD"]),
                want,
                "ref {reference:?}"
            );
        }

        assert!(git_clone(url, Some("no-such-ref"), &out.path().join("bad")).is_err());
    }

    #[test]
    fn commit_skips_when_nothing_changed() {
        let (up, _, second) = upstream();
        assert_eq!(commit(up.path(), "noop").unwrap(), second);
        assert_eq!(git(up.path(), &["rev-list", "--count", "HEAD"]), "2");
        std::fs::write(up.path().join("g"), "new").unwrap();
        assert_ne!(commit(up.path(), "real").unwrap(), second);
        assert_eq!(git(up.path(), &["rev-list", "--count", "HEAD"]), "3");
    }

    #[test]
    #[serial_test::serial]
    fn submodule_add_pins_a_commit_sha() {
        let (up, first, _) = upstream();
        let outer = tempfile::tempdir().unwrap();
        git(outer.path(), &["init", "-q"]);
        // The submodule clone runs in a child git; allow file:// for it, for
        // this test only.
        let _env = crate::fs_util::EnvGuard::set(&[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "protocol.file.allow"),
            ("GIT_CONFIG_VALUE_0", "always"),
        ]);
        git_submodule_add(
            outer.path(),
            up.path().to_str().unwrap(),
            Some(&first),
            Path::new("workloads/w"),
        )
        .unwrap();
        let staged = git(outer.path(), &["ls-files", "-s", "workloads/w"]);
        assert!(staged.contains(&first), "gitlink not pinned: {staged}");
    }
}
