//! Reads the old schema from git.
//!
//! Calls the `git` command instead of using a git library. git is installed both in CI and locally,
//! so this avoids an extra dependency.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// A git repository.
pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// Finds the repository containing `dir`.
    pub fn discover(dir: &Path) -> Result<Self> {
        let root = git(dir, &["rev-parse", "--show-toplevel"])
            .context("run inside a git repository, or pass the old file with --old")?;
        let root = PathBuf::from(root.trim());
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open {}", root.display()))?;
        Ok(Self { root })
    }

    /// Decides the commit to compare against: the merge base of `base` and HEAD.
    ///
    /// If `base` is omitted, tries origin's default branch, `origin/main`, `origin/master`, `main`, then `master`.
    /// The merge base is used so that changes merged into the base after branching off aren't counted as reverts.
    pub fn merge_base(&self, base: Option<&str>) -> Result<Base> {
        let name = match base {
            Some(name) => {
                if !self.resolves(name) {
                    bail!("git ref not found: {name}");
                }
                name.to_string()
            }
            None => self.default_base()?,
        };
        let commit = git(&self.root, &["merge-base", &name, "HEAD"])
            .with_context(|| format!("no merge base between {name} and HEAD"))?;
        Ok(Base {
            name,
            commit: commit.trim().to_string(),
        })
    }

    /// The contents of `path` at `commit`. `None` if the file didn't exist then.
    pub fn show(&self, commit: &str, path: &Path) -> Result<Option<String>> {
        self.show_relative(commit, &self.relative(path)?)
    }

    /// The contents of `relative` (relative to the repository root) at `commit`. `None` if it doesn't exist.
    pub fn show_relative(&self, commit: &str, relative: &str) -> Result<Option<String>> {
        let spec = format!("{commit}:{relative}");
        if git(&self.root, &["cat-file", "-e", &spec]).is_err() {
            return Ok(None);
        }
        git(&self.root, &["show", &spec]).map(Some)
    }

    /// The repository root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path relative to the repository root (`/`-separated, as git writes it).
    pub fn relative(&self, path: &Path) -> Result<String> {
        let absolute = path
            .canonicalize()
            .with_context(|| format!("cannot open {}", path.display()))?;
        let relative = absolute
            .strip_prefix(&self.root)
            .with_context(|| format!("{} is outside the git repository", path.display()))?;
        let parts: Vec<_> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        Ok(parts.join("/"))
    }

    fn default_base(&self) -> Result<String> {
        let origin_head = git(
            &self.root,
            &[
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD",
            ],
        )
        .ok()
        .map(|name| name.trim().to_string());
        let candidates = origin_head
            .into_iter()
            .chain(["origin/main", "origin/master", "main", "master"].map(String::from));
        for candidate in candidates {
            if self.resolves(&candidate) {
                return Ok(candidate);
            }
        }
        bail!("no branch to compare against was found; specify one with --base")
    }

    fn resolves(&self, name: &str) -> bool {
        git(
            &self.root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{name}^{{commit}}"),
            ],
        )
        .is_ok()
    }
}

/// What to compare against.
pub struct Base {
    /// The name the user gave (such as `origin/main`). Used in the output.
    pub name: String,
    /// The merge base commit.
    pub commit: String,
}

/// Runs `git` in `dir` and returns stdout. On failure, returns stderr as the error.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("git output is not UTF-8")
}
