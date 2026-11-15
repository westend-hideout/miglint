//! 変更前のスキーマを git から取り出す。
//!
//! git のライブラリには頼らず、`git` コマンドを呼ぶ。CI でも手元でも git は入っているので、
//! 依存を増やさずに済むため。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// git のリポジトリ。
pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// `dir` を含むリポジトリを探す。
    pub fn discover(dir: &Path) -> Result<Self> {
        let root = git(dir, &["rev-parse", "--show-toplevel"])
            .context("run inside a git repository, or pass the old file with --old")?;
        let root = PathBuf::from(root.trim());
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open {}", root.display()))?;
        Ok(Self { root })
    }

    /// 比べる相手の commit を決める。`base` と HEAD の分岐点(merge-base)を返す。
    ///
    /// `base` を省略すると、origin の既定のブランチ、`origin/main`、`origin/master`、`main`、`master` の順に探す。
    /// 分岐点を使うのは、ブランチを切った後に base 側に入った変更を、取り消しとして数えないため。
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

    /// `commit` の時点の `path` の中身。その時点にファイルがなければ `None`。
    pub fn show(&self, commit: &str, path: &Path) -> Result<Option<String>> {
        self.show_relative(commit, &self.relative(path)?)
    }

    /// `commit` の時点の、リポジトリの根からの相対パス `relative` の中身。なければ `None`。
    pub fn show_relative(&self, commit: &str, relative: &str) -> Result<Option<String>> {
        let spec = format!("{commit}:{relative}");
        if git(&self.root, &["cat-file", "-e", &spec]).is_err() {
            return Ok(None);
        }
        git(&self.root, &["show", &spec]).map(Some)
    }

    /// リポジトリの根。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// リポジトリの根からの相対パス(git の書き方で `/` 区切り)。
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

/// 比べる相手。
pub struct Base {
    /// 使う人が指定した名前(`origin/main` など)。結果の表示に使う。
    pub name: String,
    /// 分岐点の commit。
    pub commit: String,
}

/// `git` を `dir` で動かし、標準出力を返す。失敗したら標準エラーの中身をエラーにする。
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
