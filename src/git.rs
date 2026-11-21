//! Reads the old schema and models from git.
//!
//! Calls the `git` command instead of using a git library. git is installed both in CI and locally,
//! so this avoids an extra dependency.
//!
//! Whether a file exists at a commit is decided from the tree (`git ls-tree`), and reading its contents
//! must then succeed: a blob that can't be read (for example in a partial clone that can't fetch it)
//! is an error, never "the file didn't exist", which would hide every change in it.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

/// A git repository.
pub struct Repo {
    root: PathBuf,
}

/// One entry of `git ls-tree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// `100644` / `100755` for a file, `120000` for a symbolic link, `040000` for a directory.
    pub mode: String,
    pub object: String,
    pub path: String,
}

impl TreeEntry {
    pub fn is_symlink(&self) -> bool {
        self.mode == "120000"
    }

    pub fn is_file(&self) -> bool {
        self.mode.starts_with("100")
    }

    pub fn is_dir(&self) -> bool {
        self.mode == "040000"
    }
}

impl Repo {
    /// Finds the repository containing `dir`.
    pub fn discover(dir: &Path) -> Result<Self> {
        let root = git_text(dir, &["rev-parse", "--show-toplevel"])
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
        let commit = git_text(&self.root, &["merge-base", &name, "HEAD"]).with_context(|| {
            format!(
                "no merge base between {name} and HEAD; in a shallow clone, fetch the full history \
                 (e.g. actions/checkout with fetch-depth: 0)"
            )
        })?;
        Ok(Base {
            name,
            commit: commit.trim().to_string(),
        })
    }

    /// The contents of `path` at `commit`. `None` if the file didn't exist then.
    pub fn show(&self, commit: &str, path: &Path) -> Result<Option<String>> {
        let relative = self.relative(path)?;
        self.show_relative(commit, &relative)?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .with_context(|| format!("{commit}:{relative} is not UTF-8"))
            })
            .transpose()
    }

    /// The contents of `relative` (relative to the repository root) at `commit`. `None` if it doesn't exist.
    pub fn show_relative(&self, commit: &str, relative: &str) -> Result<Option<Vec<u8>>> {
        let listing = git(&self.root, &["ls-tree", "-z", commit, "--", relative])?;
        let Some(entry) = listing
            .split(|byte| *byte == 0)
            .find(|entry| !entry.is_empty())
        else {
            return Ok(None);
        };
        // `<mode> <type> <object>\t<path>`
        let entry = String::from_utf8_lossy(entry);
        let mut fields = entry.split(['\t', ' ']);
        let (_, kind, object) = (fields.next(), fields.next(), fields.next());
        match (kind, object) {
            (Some("blob"), Some(object)) => git(&self.root, &["cat-file", "blob", object])
                .map(Some)
                .with_context(|| format!("cannot read {relative} at {commit}")),
            _ => bail!("{relative} at {commit} is not a file"),
        }
    }

    /// The entries of `path` (relative to the repository root) at `commit`: with `recursive`, every file
    /// under it (git lists a symbolic link as a file, even one to a directory); otherwise the entry itself.
    pub fn list_entries(
        &self,
        commit: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<TreeEntry>> {
        let mut args = vec!["ls-tree", "-z"];
        if recursive {
            args.push("-r");
        }
        args.extend([commit, "--", path]);
        let listing = git(&self.root, &args)?;
        listing
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                // `<mode> <type> <object>\t<path>`
                let entry = String::from_utf8_lossy(entry);
                let (info, path) = entry
                    .split_once('\t')
                    .with_context(|| format!("unexpected git ls-tree output: {entry}"))?;
                let mut fields = info.split(' ');
                match (fields.next(), fields.next(), fields.next()) {
                    (Some(mode), Some(_), Some(object)) => Ok(TreeEntry {
                        mode: mode.to_string(),
                        object: object.to_string(),
                        path: path.to_string(),
                    }),
                    _ => bail!("unexpected git ls-tree output: {entry}"),
                }
            })
            .collect()
    }

    /// The contents of a blob, such as the target path of a symbolic link.
    pub fn read_blob(&self, object: &str) -> Result<Vec<u8>> {
        git(&self.root, &["cat-file", "blob", object])
    }

    /// Reads several files at `commit` with one `git cat-file --batch`. Every file must exist and be readable.
    pub fn read_files(&self, commit: &str, paths: &[String]) -> Result<Vec<(String, Vec<u8>)>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run git")?;
        let mut stdin = child.stdin.take().context("cannot write to git")?;
        let requests: String = paths
            .iter()
            .map(|path| format!("{commit}:{path}\n"))
            .collect();
        let writer = std::thread::spawn(move || stdin.write_all(requests.as_bytes()));

        let mut stdout = BufReader::new(child.stdout.take().context("cannot read from git")?);
        let mut files = Vec::new();
        for path in paths {
            let mut header = String::new();
            stdout.read_line(&mut header)?;
            // `<object> blob <size>`, or `<spec> missing`
            let fields: Vec<&str> = header.split_whitespace().collect();
            let size = match fields.as_slice() {
                [_, "blob", size] => size.parse::<usize>()?,
                _ => bail!("cannot read {path} at {commit}: {}", header.trim()),
            };
            let mut content = vec![0; size];
            stdout.read_exact(&mut content)?;
            let mut newline = [0; 1];
            stdout.read_exact(&mut newline)?;
            files.push((path.clone(), content));
        }
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("cannot write to git"))??;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!(
                "git cat-file --batch failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(files)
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
        let origin_head = git_text(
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
fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git {} failed{}",
            args.join(" "),
            match stderr.trim() {
                "" => String::new(),
                message => format!(": {message}"),
            }
        );
    }
    Ok(output.stdout)
}

fn git_text(dir: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(git(dir, args)?).context("git output is not UTF-8")
}
