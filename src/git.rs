//! Read-only Git operations. Every process is bounded and runs on a worker.
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The most a single Git command may write before the rest is dropped. The
/// editor refuses files above 20 MiB, so this is already generous.
const MAX_OUTPUT_BYTES: u64 = 32 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(20);
// Whole-repository operations can take longer on large worktrees and histories.
const COMPARISON_SCAN_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChangedFile {
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub committed: bool,
    pub uncommitted: bool,
    pub deleted: bool,
    pub added: bool,
    pub conflict: bool,
    pub untracked: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Remote {
    pub host: String,
    pub owner: String,
    pub name: String,
}
impl Remote {
    pub fn web(&self) -> String {
        format!("https://{}/{}/{}", self.host, self.owner, self.name)
    }
}
#[derive(Clone, Debug)]
pub struct Repository {
    pub root: PathBuf,
    pub branch: String,
    pub head: String,
    pub base: String,
    pub merge_base: Option<String>,
    pub branches: Vec<String>,
    pub files: std::sync::Arc<Vec<ChangedFile>>,
    pub remote: Option<Remote>,
}
#[derive(Clone, Debug, Default)]
pub struct BlameLine {
    pub commit: String,
    pub author: String,
    pub date: String,
    pub summary: String,
}
impl BlameLine {
    pub fn local(&self) -> bool {
        self.commit.is_empty() || self.commit.bytes().all(|b| b == b'0')
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Added,
    Modified,
    Deleted,
}
#[derive(Debug)]
pub struct FileData {
    pub path: PathBuf,
    pub base: String,
    pub text: String,
    pub marks: Vec<(usize, Mark)>,
    pub change_lines: Vec<usize>,
    pub blame: Vec<BlameLine>,
    pub blame_note: Option<String>,
}
#[derive(Clone, Debug)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub author: String,
    pub state: String,
    pub base: String,
    pub head: String,
    pub updated: String,
}
#[derive(Clone, Debug)]
pub struct CommitDetail {
    pub sha: String,
    pub author: String,
    pub email: String,
    pub date: String,
    pub subject: String,
    pub body: String,
    pub url: Option<String>,
    pub prs: Vec<PullRequest>,
    pub pr_note: Option<String>,
}
pub(crate) struct Output {
    pub(crate) success: bool,
    pub(crate) bytes: Vec<u8>,
    pub(crate) error: String,
}

pub(crate) fn run(
    mut command: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Output> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat");
    let mut child = command
        .spawn()
        .context("Could not start Git or GitHub CLI")?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut bytes = vec![];
        // A command that produces more than this is not something the editor
        // can show, so the rest is dropped instead of filling the memory.
        stdout
            .take(MAX_OUTPUT_BYTES)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let err = std::thread::spawn(move || {
        let mut bytes = vec![];
        stderr
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Git operation timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let bytes = out
        .join()
        .map_err(|_| anyhow::anyhow!("Git output reader failed"))??;
    let error = String::from_utf8_lossy(
        &err.join()
            .map_err(|_| anyhow::anyhow!("Git error reader failed"))??,
    )
    .trim()
    .chars()
    .take(2000)
    .collect();
    Ok(Output {
        success: status.success(),
        bytes,
        error,
    })
}
fn command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(["--no-pager", "--literal-pathspecs"]);
    command
}
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_with_timeout(root, args, GIT_TIMEOUT)
}
fn git_with_timeout(root: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let mut cmd = command(root);
    cmd.args(args);
    let output = run(cmd, None, timeout)?;
    if !output.success {
        bail!("{}", output.error);
    }
    Ok(output.bytes)
}
fn text(root: &Path, args: &[&str]) -> Result<String> {
    text_with_timeout(root, args, GIT_TIMEOUT)
}
fn text_with_timeout(root: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    Ok(String::from_utf8(git_with_timeout(root, args, timeout)?)?
        .trim_end_matches('\n')
        .to_owned())
}

pub fn remote(value: &str) -> Option<Remote> {
    let value = value.trim();
    let url = if value.contains("://") {
        url::Url::parse(value).ok()?
    } else {
        let (host, path) = value.split_once(':')?;
        url::Url::parse(&format!("ssh://{host}/{path}")).ok()?
    };
    let host = url.host_str()?.to_owned();
    let mut parts = url.path().trim_matches('/').split('/');
    let owner = parts.next()?.to_owned();
    let name = parts.next()?.trim_end_matches(".git").to_owned();
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(Remote { host, owner, name })
}

/// Automatic content refreshes reuse branch metadata and untracked results.
/// Membership and Git metadata events, manual refreshes, and the periodic
/// reconciliation all take the complete path.
#[cfg(test)]
pub fn repository_refresh(root: &Path, base: Option<&str>, full: bool) -> Result<Repository> {
    repository_refresh_paths(root, base, full, None)
}

pub fn repository_refresh_paths(
    root: &Path,
    base: Option<&str>,
    full: bool,
    paths: Option<Vec<PathBuf>>,
) -> Result<Repository> {
    type Cached = std::collections::HashMap<PathBuf, (Instant, Repository)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Cached>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let previous = cache.lock().unwrap().get(root).cloned();
    if !full
        && let Some((checked, mut previous)) = previous.clone()
        && (paths.is_some() || checked.elapsed() < Duration::from_secs(30))
        && base.is_none_or(|base| base == previous.base)
    {
        let scoped: Option<std::collections::BTreeSet<PathBuf>> = paths.and_then(|paths| {
            let mut scoped = std::collections::BTreeSet::new();
            for path in paths {
                let path = if let Ok(relative) = path.strip_prefix(&previous.root) {
                    relative.to_owned()
                } else {
                    normalize_path(&path)
                        .strip_prefix(&previous.root)
                        .ok()?
                        .to_owned()
                };
                if path.as_os_str().is_empty() {
                    return None;
                }
                scoped.insert(path);
            }
            (!scoped.is_empty()).then_some(scoped)
        });
        let affected = |path: &Path| {
            scoped
                .as_ref()
                .is_none_or(|paths| path.ancestors().any(|path| paths.contains(path)))
        };
        let scoped_result = if let Some(scopes) = &scoped {
            let mut old = BTreeMap::new();
            for scope in scopes {
                let start = previous.files.partition_point(|file| file.path < *scope);
                let end = previous
                    .files
                    .partition_point(|file| file.path <= *scope || file.path.starts_with(scope));
                for file in &previous.files[start..end] {
                    old.insert(file.path.clone(), file.clone());
                }
            }
            let mut next: BTreeMap<_, _> = old
                .values()
                .filter_map(|file| {
                    if file.committed || file.untracked {
                        let mut file = file.clone();
                        file.uncommitted = file.untracked;
                        file.deleted = false;
                        file.conflict = false;
                        Some((file.path.clone(), file))
                    } else {
                        None
                    }
                })
                .collect();
            let scopes: Vec<_> = scopes.iter().collect();
            for chunk in scopes.chunks(64) {
                let mut status = command(&previous.root);
                status
                    .args([
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "--untracked-files=no",
                        "--",
                    ])
                    .args(chunk);
                let result = run(status, None, GIT_TIMEOUT)?;
                if !result.success {
                    bail!("{}", result.error);
                }
                parse_status(&result.bytes, &mut next);
            }
            for file in next.values_mut() {
                file.deleted = std::fs::symlink_metadata(previous.root.join(&file.path)).is_err();
            }
            if old == next {
                cache
                    .lock()
                    .unwrap()
                    .insert(root.to_owned(), (checked, previous.clone()));
                return Ok(previous);
            }
            Some(next)
        } else {
            None
        };
        let old_files = previous.files.clone();
        let mut files: BTreeMap<_, _> = previous
            .files
            .iter()
            .cloned()
            .filter_map(|mut file| {
                if scoped_result.is_some() {
                    return (!affected(&file.path)).then_some((file.path.clone(), file));
                }
                if file.committed || file.untracked {
                    file.uncommitted = file.untracked;
                    file.deleted = false;
                    file.conflict = false;
                    Some((file.path.clone(), file))
                } else {
                    None
                }
            })
            .collect();
        if let Some(next) = scoped_result {
            files.extend(next);
        } else {
            parse_status(
                &git_with_timeout(
                    &previous.root,
                    &["status", "--porcelain=v1", "-z", "--untracked-files=no"],
                    COMPARISON_SCAN_TIMEOUT,
                )
                .context("Reading working-tree status")?,
                &mut files,
            );
            for file in files.values_mut() {
                file.deleted = std::fs::symlink_metadata(previous.root.join(&file.path)).is_err();
            }
        }
        let files: Vec<_> = files.into_values().collect();
        previous.files = if *old_files == files {
            old_files
        } else {
            std::sync::Arc::new(files)
        };
        cache
            .lock()
            .unwrap()
            .insert(root.to_owned(), (checked, previous.clone()));
        return Ok(previous);
    }
    let mut repo = repository_with_scan_timeout(root, base, COMPARISON_SCAN_TIMEOUT)?;
    if let Some((_, previous)) = &previous
        && previous.files == repo.files
    {
        repo.files = previous.files.clone();
    }
    let mut cache = cache.lock().unwrap();
    // Bound retained repositories when projects are switched repeatedly.
    if cache.len() >= 4 && !cache.contains_key(root) {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (checked, _))| *checked)
            .map(|(path, _)| path.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(root.to_owned(), (Instant::now(), repo.clone()));
    Ok(repo)
}

pub fn repository(project: &Path, requested_base: Option<&str>) -> Result<Repository> {
    repository_with_scan_timeout(project, requested_base, GIT_TIMEOUT)
}

fn repository_with_scan_timeout(
    project: &Path,
    requested_base: Option<&str>,
    scan_timeout: Duration,
) -> Result<Repository> {
    let root = PathBuf::from(
        text(project, &["rev-parse", "--show-toplevel"])
            .context("This folder is not in a Git repository")?,
    );
    let head = text(&root, &["rev-parse", "--verify", "HEAD"]).unwrap_or_default();
    let branch = text(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .unwrap_or_else(|_| "(detached HEAD)".into());
    let branches: Vec<_> = text(
        &root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
        ],
    )?
    .lines()
    .filter(|r| !r.ends_with("/HEAD"))
    .map(str::to_owned)
    .collect();
    let base = if let Some(base) = requested_base {
        if !matches!(base, "HEAD" | "HEAD~1") && !branches.iter().any(|branch| branch == base) {
            bail!("The selected comparison branch {base} is unavailable.");
        }
        base.to_owned()
    } else {
        ["origin/main", "origin/master", "main", "master"]
            .into_iter()
            .find(|b| branches.iter().any(|r| r == b))
            .map(str::to_owned)
            .or_else(|| branches.iter().find(|r| **r != branch).cloned())
            .unwrap_or_else(|| {
                if head.is_empty() {
                    "Empty repository".into()
                } else {
                    "HEAD".into()
                }
            })
    };
    let merge_base = if base == "HEAD~1" {
        if head.is_empty() {
            bail!("HEAD~1 is unavailable: this repository has no previous commit.");
        }
        Some(
            text(
                &root,
                &["rev-parse", "--verify", &format!("{head}~1^{{commit}}")],
            )
            .context("HEAD~1 is unavailable: the current commit has no previous commit")?,
        )
    } else if head.is_empty() {
        None
    } else if base == "HEAD" {
        // Pin this refresh to the current commit so the file list and diffs
        // share a consistent baseline even if HEAD moves in the meantime.
        Some(head.clone())
    } else {
        Some(
            text_with_timeout(&root, &["merge-base", &base, "HEAD"], scan_timeout)
                .with_context(|| format!("Finding a common ancestor with {base}"))?,
        )
    };
    let mut files = BTreeMap::new();
    if let Some(base) = &merge_base
        && base != &head
    {
        parse_changes(
            &git_with_timeout(
                &root,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--name-status",
                    "-z",
                    "--find-renames",
                    base,
                    "HEAD",
                    "--",
                ],
                scan_timeout,
            )
            .context("Comparing committed files")?,
            true,
            &mut files,
        );
    }
    parse_status(
        &git_with_timeout(
            &root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            scan_timeout,
        )
        .context("Reading working-tree status")?,
        &mut files,
    );
    // A working-tree restoration of a committed deletion is no longer deleted.
    for file in files.values_mut() {
        file.deleted = std::fs::symlink_metadata(root.join(&file.path)).is_err();
    }
    let remote = text(&root, &["remote", "get-url", "origin"])
        .ok()
        .and_then(|s| remote(&s));
    Ok(Repository {
        root,
        branch,
        head,
        base,
        merge_base,
        branches,
        files: std::sync::Arc::new(files.into_values().collect()),
        remote,
    })
}
fn parse_changes(bytes: &[u8], committed: bool, files: &mut BTreeMap<PathBuf, ChangedFile>) {
    let fields: Vec<_> = bytes.split(|b| *b == 0).collect();
    let mut i = 0;
    while i + 1 < fields.len() {
        let status = fields[i].first().copied().unwrap_or(b'?');
        i += 1;
        let first = PathBuf::from(String::from_utf8_lossy(fields[i]).into_owned());
        i += 1;
        let (path, old) = if matches!(status, b'R' | b'C') && i < fields.len() {
            let path = PathBuf::from(String::from_utf8_lossy(fields[i]).into_owned());
            i += 1;
            (path, Some(first))
        } else {
            (first, None)
        };
        let file = files.entry(path.clone()).or_insert_with(|| ChangedFile {
            path,
            ..Default::default()
        });
        file.committed |= committed;
        file.deleted = status == b'D';
        file.added |= status == b'A';
        if old.is_some() && file.old_path.is_none() {
            file.old_path = old;
        }
    }
}
fn parse_status(bytes: &[u8], files: &mut BTreeMap<PathBuf, ChangedFile>) {
    let fields: Vec<_> = bytes.split(|b| *b == 0).collect();
    let mut i = 0;
    while i < fields.len() {
        let record = fields[i];
        i += 1;
        if record.len() < 4 {
            continue;
        }
        let status = &record[..2];
        let path = PathBuf::from(String::from_utf8_lossy(&record[3..]).into_owned());
        let old = if status.contains(&b'R') || status.contains(&b'C') {
            let old = fields
                .get(i)
                .map(|b| PathBuf::from(String::from_utf8_lossy(b).into_owned()));
            i += 1;
            old
        } else {
            None
        };
        if let Some(old) = &old
            && let Some(previous) = files.remove(old)
        {
            let file = files.entry(path.clone()).or_insert_with(|| ChangedFile {
                path: path.clone(),
                ..Default::default()
            });
            file.committed |= previous.committed;
            file.old_path = previous.old_path.or_else(|| Some(old.clone()));
        }
        let file = files.entry(path.clone()).or_insert_with(|| ChangedFile {
            path,
            ..Default::default()
        });
        file.uncommitted = true;
        file.untracked = status == b"??";
        file.deleted = status.contains(&b'D');
        file.added |= status == b"??" || status.contains(&b'A');
        file.conflict = status.contains(&b'U') || status == b"AA" || status == b"DD";
        if file.old_path.is_none() {
            file.old_path = old;
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut tail = vec![];
    loop {
        if let Ok(mut canonical) = ancestor.canonicalize() {
            for component in tail.into_iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        ancestor = parent;
    }
}

pub fn file_data(
    repo: &Repository,
    path: &Path,
    buffer: Option<String>,
    blame: bool,
) -> Result<FileData> {
    let normalized = normalize_path(path);
    let relative = path
        .strip_prefix(&repo.root)
        .or_else(|_| normalized.strip_prefix(&repo.root))
        .context("File is outside this Git repository")?;
    let old = repo
        .files
        .iter()
        .find(|f| f.path == relative)
        .and_then(|f| f.old_path.as_deref())
        .unwrap_or(relative);
    let base = if let Some(base) = &repo.merge_base {
        let object = format!("{}:{}", base, old.to_string_lossy());
        // Missing base paths are newly added files; other Git failures remain visible.
        let exists = git(&repo.root, &["cat-file", "-e", &object]).is_ok();
        if exists {
            String::from_utf8(git(
                &repo.root,
                &["show", "--no-ext-diff", "--no-textconv", &object],
            )?)
            .context("Binary files cannot be displayed as text diffs")?
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    if base.len() as u64 > crate::navigation::MAX_FILE_BYTES {
        bail!("Base file exceeds the 20 MiB diff limit");
    }
    let current = match buffer {
        Some(text) => text,
        None if path.exists() => crate::navigation::read_text(path)?,
        None => String::new(),
    };
    if base.contains('\0') || current.contains('\0') {
        bail!("Binary file — text diff unavailable");
    }
    let marks = line_marks(&base, &current);
    let (blame, blame_note) = if blame {
        let head_path = format!("HEAD:{}", relative.to_string_lossy());
        let old_head_path = format!("HEAD:{}", old.to_string_lossy());
        let blame_path = if git(&repo.root, &["cat-file", "-e", &head_path]).is_ok() {
            Some(relative)
        } else if old != relative && git(&repo.root, &["cat-file", "-e", &old_head_path]).is_ok() {
            Some(old)
        } else {
            None
        };
        if let Some(blame_path) = blame_path {
            let mut command = command(&repo.root);
            command
                .args(["blame", "--line-porcelain", "--contents", "-", "--"])
                .arg(blame_path);
            match run(
                command,
                Some(current.as_bytes().to_vec()),
                Duration::from_secs(20),
            ) {
                Ok(output) if output.success => {
                    (parse_blame(&String::from_utf8_lossy(&output.bytes)), None)
                }
                Ok(output) => (vec![], Some(format!("Blame unavailable: {}", output.error))),
                Err(error) => (vec![], Some(error.to_string())),
            }
        } else {
            (
                current
                    .lines()
                    .map(|_| BlameLine {
                        author: "Uncommitted".into(),
                        summary: "New or untracked line".into(),
                        ..Default::default()
                    })
                    .collect(),
                Some("This file has not been committed.".into()),
            )
        }
    } else {
        (vec![], None)
    };
    let change_lines = crate::diff::change_lines(&base, &current);
    Ok(FileData {
        path: path.to_path_buf(),
        base,
        text: current,
        marks,
        change_lines,
        blame,
        blame_note,
    })
}

pub fn line_marks(base: &str, current: &str) -> Vec<(usize, Mark)> {
    let rows = crate::diff::compare(base, current);
    let mut result = vec![];
    let mut i = 0;
    let mut anchor = 0;
    while i < rows.len() {
        if !rows[i].changed {
            anchor = rows[i].editor.map_or(anchor, |n| n + 1);
            i += 1;
            continue;
        }
        let start = i;
        while i < rows.len() && rows[i].changed {
            i += 1;
        }
        let removed = rows[start..i].iter().filter(|r| r.disk.is_some()).count();
        let added: Vec<_> = rows[start..i].iter().filter_map(|r| r.editor).collect();
        if added.is_empty() {
            result.push((
                anchor.min(current.split('\n').count().saturating_sub(1)),
                Mark::Deleted,
            ));
        } else {
            for (index, line) in added.into_iter().enumerate() {
                result.push((
                    line,
                    if index < removed {
                        Mark::Modified
                    } else {
                        Mark::Added
                    },
                ));
                anchor = line + 1;
            }
        }
    }
    result
}

pub fn parse_blame(source: &str) -> Vec<BlameLine> {
    let mut result = vec![];
    let mut current = BlameLine::default();
    let mut line_number = 0;
    for line in source.lines() {
        let parts: Vec<_> = line.split_whitespace().collect();
        if parts.len() >= 3
            && parts[0].len() >= 40
            && parts[0].bytes().all(|b| b.is_ascii_hexdigit())
        {
            current = BlameLine {
                commit: parts[0].into(),
                ..Default::default()
            };
            line_number = parts[2].parse::<usize>().unwrap_or(1).saturating_sub(1);
        } else if let Some(author) = line.strip_prefix("author ") {
            current.author = author.into();
        } else if let Some(time) = line.strip_prefix("author-time ") {
            current.date = date(time.parse().unwrap_or(0));
        } else if let Some(summary) = line.strip_prefix("summary ") {
            current.summary = summary.into();
        } else if line.starts_with('\t') {
            if current.local() {
                current.author = "Uncommitted".into();
                current.date.clear();
            }
            result.resize_with(line_number + 1, BlameLine::default);
            result[line_number] = current.clone();
        }
    }
    result
}
fn date(seconds: i64) -> String {
    let z = seconds.div_euclid(86400) + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    y += i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn pull_request(value: &Value) -> Option<PullRequest> {
    let number = value["number"].as_u64()?;
    let string = |key: &str| value[key].as_str().unwrap_or("").to_owned();
    let author = value["author"]["login"]
        .as_str()
        .or_else(|| value["user"]["login"].as_str())
        .unwrap_or("")
        .into();
    let base = value["baseRefName"]
        .as_str()
        .or_else(|| value["base"]["ref"].as_str())
        .unwrap_or("")
        .into();
    let head = value["headRefName"]
        .as_str()
        .or_else(|| value["head"]["ref"].as_str())
        .unwrap_or("")
        .into();
    let url = value["url"]
        .as_str()
        .filter(|u| u.contains("/pull/"))
        .or_else(|| value["html_url"].as_str())
        .unwrap_or("")
        .into();
    Some(PullRequest {
        number,
        title: string("title"),
        url,
        body: string("body"),
        author,
        state: if value["merged_at"].is_string() || value["merged"].as_bool() == Some(true) {
            "merged".into()
        } else {
            string("state")
        },
        base,
        head,
        updated: value["updatedAt"]
            .as_str()
            .or_else(|| value["updated_at"].as_str())
            .unwrap_or("")
            .into(),
    })
}
fn github(repo: &Repository, endpoint: &str) -> Result<Value> {
    let remote = repo
        .remote
        .as_ref()
        .context("No GitHub origin remote is configured")?;
    let mut command = Command::new("gh");
    command
        .current_dir(&repo.root)
        .args(["api", "--hostname", &remote.host, endpoint]);
    let output = run(command, None, Duration::from_secs(15))?;
    if !output.success {
        bail!("GitHub lookup failed: {}", output.error);
    }
    Ok(serde_json::from_slice(&output.bytes)?)
}

pub fn branch_pr(repo: &Repository) -> Result<Option<PullRequest>> {
    if repo.branch == "(detached HEAD)" {
        return Ok(None);
    }
    let remote = repo
        .remote
        .as_ref()
        .context("No origin remote is configured")?;
    let mut url = url::Url::parse(&format!(
        "https://api.github.com/repos/{}/{}/pulls",
        remote.owner, remote.name
    ))?;
    url.query_pairs_mut()
        .append_pair("state", "open")
        .append_pair("head", &format!("{}:{}", remote.owner, repo.branch))
        .append_pair("per_page", "1");
    let endpoint = format!(
        "{}?{}",
        url.path().trim_start_matches('/'),
        url.query().unwrap_or("")
    );
    let value = github(repo, &endpoint)?;
    Ok(value
        .as_array()
        .and_then(|array| array.first())
        .and_then(pull_request))
}
pub fn commit_detail(repo: &Repository, blame: &BlameLine) -> Result<CommitDetail> {
    if blame.local() {
        return Ok(CommitDetail {
            sha: String::new(),
            author: "Uncommitted changes".into(),
            email: String::new(),
            date: String::new(),
            subject: "This line has not been committed".into(),
            body: "Commit and PR history becomes available after this line is committed.".into(),
            url: None,
            prs: vec![],
            pr_note: None,
        });
    }
    if !blame.commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Invalid commit identifier");
    }
    let data = text(
        &repo.root,
        &[
            "show",
            "--no-patch",
            "--format=%H%x00%an%x00%ae%x00%aI%x00%s%x00%b",
            &blame.commit,
        ],
    )?;
    let parts: Vec<_> = data.splitn(6, '\0').collect();
    let get = |i| parts.get(i).copied().unwrap_or("").to_owned();
    let (prs, pr_note) = if let Some(remote) = &repo.remote {
        let endpoint = format!(
            "repos/{}/{}/commits/{}/pulls",
            remote.owner, remote.name, blame.commit
        );
        match github(repo, &endpoint) {
            Ok(value) => (
                value
                    .as_array()
                    .map(|a| a.iter().filter_map(pull_request).collect())
                    .unwrap_or_default(),
                None,
            ),
            Err(e) => (vec![], Some(e.to_string())),
        }
    } else {
        (
            vec![],
            Some("No origin remote is configured for PR lookup.".into()),
        )
    };
    Ok(CommitDetail {
        sha: get(0),
        author: get(1),
        email: get(2),
        date: get(3),
        subject: get(4),
        body: get(5),
        url: repo
            .remote
            .as_ref()
            .map(|r| format!("{}/commit/{}", r.web(), blame.commit)),
        prs,
        pr_note,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) fn setup() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        git(dir.path(), &["init", "-b", "main"])?;
        git(dir.path(), &["config", "user.name", "Test Author"])?;
        git(dir.path(), &["config", "user.email", "test@example.com"])?;
        std::fs::create_dir(dir.path().join("src"))?;
        std::fs::write(
            dir.path().join("src/code.rs"),
            "fn main() {\n    old();\n}\n",
        )?;
        std::fs::write(dir.path().join("deleted.txt"), "remove me\n")?;
        std::fs::write(dir.path().join("rename me.txt"), "rename content\n")?;
        git(dir.path(), &["add", "."])?;
        git(dir.path(), &["commit", "-m", "Base commit"])?;
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        )?;
        git(dir.path(), &["checkout", "-b", "feature"])?;
        Ok(dir)
    }
    #[test]
    fn scoped_status_only_rechecks_requested_paths_and_preserves_other_changes() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        let original = std::fs::read_to_string(root.join("src/code.rs"))?;
        std::fs::write(root.join("src/code.rs"), "modified")?;
        std::fs::write(root.join("deleted.txt"), "modified")?;
        let first = repository_refresh(root, None, true)?;
        assert!(
            first
                .files
                .iter()
                .any(|f| f.path == Path::new("deleted.txt") && f.uncommitted)
        );
        std::fs::write(root.join("src/code.rs"), original)?;
        std::fs::write(root.join("deleted.txt"), "remove me\n")?;
        let one = repository_refresh_paths(
            root,
            Some(&first.base),
            false,
            Some(vec![root.join("src/code.rs")]),
        )?;
        assert!(
            !one.files
                .iter()
                .any(|f| f.path == Path::new("src/code.rs") && f.uncommitted)
        );
        assert!(
            one.files
                .iter()
                .any(|f| f.path == Path::new("deleted.txt") && f.uncommitted),
            "an unrelated path must not be recomputed"
        );
        let two = repository_refresh_paths(
            root,
            Some(&first.base),
            false,
            Some(vec![root.join("deleted.txt")]),
        )?;
        assert!(
            !two.files
                .iter()
                .any(|f| f.path == Path::new("deleted.txt") && f.uncommitted)
        );
        let unchanged = repository_refresh_paths(
            root,
            Some(&first.base),
            false,
            Some(vec![root.join("deleted.txt")]),
        )?;
        assert!(
            std::sync::Arc::ptr_eq(&two.files, &unchanged.files),
            "unchanged status reuses the shared file vector"
        );
        Ok(())
    }

    #[test]
    fn automatic_status_preserves_untracked_files_and_full_refresh_reconciles_metadata()
    -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        std::fs::write(root.join("new.txt"), "new")?;
        let first = repository_refresh(root, None, true)?;
        assert!(
            first
                .files
                .iter()
                .any(|f| f.path == Path::new("new.txt") && f.untracked)
        );
        std::fs::write(root.join("src/code.rs"), "fn edited() {}")?;
        let edited = repository_refresh(root, Some(&first.base), false)?;
        assert!(
            edited
                .files
                .iter()
                .any(|f| f.path == Path::new("new.txt") && f.untracked)
        );
        assert!(
            edited
                .files
                .iter()
                .any(|f| f.path == Path::new("src/code.rs") && f.uncommitted)
        );
        git(root, &["add", "new.txt"])?;
        let staged = repository_refresh(root, Some(&first.base), false)?;
        assert!(
            staged
                .files
                .iter()
                .any(|f| f.path == Path::new("new.txt") && f.added && !f.untracked)
        );
        git(root, &["reset", "HEAD", "--", "new.txt"])?;
        let reset = repository_refresh(root, Some(&first.base), true)?;
        assert!(
            reset
                .files
                .iter()
                .any(|f| f.path == Path::new("new.txt") && f.untracked)
        );
        std::fs::remove_file(root.join("new.txt"))?;
        git(root, &["checkout", "-b", "other"])?;
        let changed = repository_refresh(root, Some(&first.base), true)?;
        assert_eq!(changed.branch, "other");
        assert!(!changed.files.iter().any(|f| f.path == Path::new("new.txt")));
        Ok(())
    }

    #[test]
    fn changed_files_include_commits_working_tree_deletions_renames_and_untracked() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        std::fs::write(
            root.join("src/code.rs"),
            "fn main() {\n    committed();\n}\n",
        )?;
        git(root, &["add", "src/code.rs"])?;
        git(root, &["commit", "-m", "Branch change"])?;
        std::fs::write(root.join("src/code.rs"), "fn main() {\n    local();\n}\n")?;
        std::fs::remove_file(root.join("deleted.txt"))?;
        git(root, &["mv", "rename me.txt", "renamed 猫.txt"])?;
        std::fs::write(root.join("untracked.txt"), "new file\n")?;
        let repo = repository(root, None)?;
        assert_eq!(repo.base, "origin/main");
        let file = repo
            .files
            .iter()
            .find(|f| f.path == Path::new("src/code.rs"))
            .unwrap();
        assert!(file.committed && file.uncommitted);
        assert!(
            repo.files
                .iter()
                .any(|f| f.path == Path::new("deleted.txt") && f.deleted && f.uncommitted)
        );
        assert!(
            repo.files
                .iter()
                .any(|f| f.path == Path::new("untracked.txt") && f.added && f.uncommitted)
        );
        let renamed = repo
            .files
            .iter()
            .find(|f| f.path == Path::new("renamed 猫.txt"))
            .unwrap();
        assert_eq!(
            renamed.old_path.as_deref(),
            Some(Path::new("rename me.txt"))
        );
        let data = file_data(&repo, &root.join("renamed 猫.txt"), None, true)?;
        assert!(
            !data.blame[0].local(),
            "Renames must preserve line authorship"
        );
        assert_eq!(data.base, "rename content\n");
        assert!(data.marks.is_empty());
        let deleted = file_data(&repo, &root.join("deleted.txt"), None, false)?;
        assert_eq!(deleted.base, "remove me\n");
        assert!(deleted.text.is_empty());
        Ok(())
    }
    #[test]
    fn head_comparison_uses_latest_commit_and_only_lists_local_changes() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        let committed = "fn main() {\n    committed();\n}\n";
        std::fs::write(root.join("src/code.rs"), committed)?;
        std::fs::write(root.join("committed-only.txt"), "already committed\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Feature commit"])?;
        let head = text(root, &["rev-parse", "HEAD"])?;
        let working = "fn main() {\n    working();\n}\n";
        std::fs::write(root.join("src/code.rs"), working)?;
        std::fs::write(root.join("staged.txt"), "staged addition\n")?;
        git(root, &["add", "staged.txt"])?;
        git(root, &["mv", "rename me.txt", "renamed.txt"])?;
        std::fs::remove_file(root.join("deleted.txt"))?;
        std::fs::write(root.join("untracked.txt"), "untracked\n")?;
        let repo = repository(root, Some("HEAD"))?;
        assert_eq!(repo.base, "HEAD");
        assert_eq!(repo.merge_base.as_deref(), Some(head.as_str()));
        assert!(
            repo.files
                .iter()
                .all(|file| !file.committed && file.uncommitted)
        );
        assert!(
            !repo
                .files
                .iter()
                .any(|file| file.path == Path::new("committed-only.txt"))
        );
        for path in [
            "src/code.rs",
            "staged.txt",
            "renamed.txt",
            "deleted.txt",
            "untracked.txt",
        ] {
            assert!(
                repo.files.iter().any(|file| file.path == Path::new(path)),
                "missing {path}"
            );
        }
        let data = file_data(&repo, &root.join("src/code.rs"), None, false)?;
        assert_eq!(data.base, committed);
        assert_eq!(data.text, working);
        let buffer = "fn main() {\n    unsaved();\n}\n";
        let data = file_data(&repo, &root.join("src/code.rs"), Some(buffer.into()), false)?;
        assert_eq!(data.base, committed);
        assert_eq!(data.text, buffer);
        assert_eq!(
            file_data(&repo, &root.join("renamed.txt"), None, false)?.base,
            "rename content\n"
        );
        assert_eq!(
            file_data(&repo, &root.join("deleted.txt"), None, false)?.base,
            "remove me\n"
        );
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Commit local changes"])?;
        let refreshed = repository(root, Some("HEAD"))?;
        assert_eq!(refreshed.base, "HEAD");
        assert_ne!(refreshed.head, head);
        assert_eq!(
            refreshed.merge_base.as_deref(),
            Some(refreshed.head.as_str())
        );
        assert!(refreshed.files.is_empty());
        Ok(())
    }

    #[test]
    fn previous_commit_comparison_includes_the_last_commit_and_local_edits() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        let previous = text(root, &["rev-parse", "HEAD"])?;
        let committed = "fn main() {\n    committed();\n}\n";
        std::fs::write(root.join("src/code.rs"), committed)?;
        std::fs::write(root.join("last-commit.txt"), "latest commit addition\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Latest commit"])?;
        let latest = text(root, &["rev-parse", "HEAD"])?;
        let working = "fn main() {\n    working();\n}\n";
        std::fs::write(root.join("src/code.rs"), working)?;
        let repo = repository(root, Some("HEAD~1"))?;
        assert_eq!(repo.base, "HEAD~1");
        assert_eq!(repo.merge_base.as_deref(), Some(previous.as_str()));
        let changed = repo
            .files
            .iter()
            .find(|file| file.path == Path::new("src/code.rs"))
            .unwrap();
        assert!(changed.committed && changed.uncommitted);
        assert!(
            repo.files
                .iter()
                .any(|file| file.path == Path::new("last-commit.txt") && file.committed)
        );
        let data = file_data(&repo, &root.join("src/code.rs"), None, false)?;
        assert_eq!(data.base, "fn main() {\n    old();\n}\n");
        assert_eq!(data.text, working);
        let data = file_data(
            &repo,
            &root.join("src/code.rs"),
            Some("unsaved\n".into()),
            false,
        )?;
        assert_eq!(data.base, "fn main() {\n    old();\n}\n");
        assert_eq!(data.text, "unsaved\n");
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Another commit"])?;
        assert_eq!(
            repository(root, Some("HEAD~1"))?.merge_base.as_deref(),
            Some(latest.as_str())
        );
        Ok(())
    }

    #[test]
    fn previous_commit_comparison_reports_missing_history() -> Result<()> {
        let dir = setup()?;
        let error = repository(dir.path(), Some("HEAD~1")).unwrap_err();
        assert!(error.to_string().contains("no previous commit"));
        let empty = tempfile::tempdir()?;
        git(empty.path(), &["init", "-b", "main"])?;
        assert!(
            repository(empty.path(), Some("HEAD~1"))
                .unwrap_err()
                .to_string()
                .contains("no previous commit")
        );
        Ok(())
    }

    #[test]
    fn head_comparison_also_handles_a_repository_without_commits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        git(dir.path(), &["init", "-b", "main"])?;
        std::fs::write(dir.path().join("new.txt"), "first change\n")?;
        let repo = repository(dir.path(), Some("HEAD"))?;
        assert_eq!(repo.base, "HEAD");
        assert!(repo.merge_base.is_none());
        assert!(
            repo.files
                .iter()
                .any(|file| file.path == Path::new("new.txt") && file.added)
        );
        Ok(())
    }

    #[test]
    fn merge_base_diff_and_blame_include_unsaved_editor_lines() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        let base = text(root, &["rev-parse", "HEAD"])?;
        std::fs::write(
            root.join("src/code.rs"),
            "fn main() {\n    committed();\n}\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Change function"])?;
        // Advancing the base independently must not appear as a branch-side deletion.
        git(root, &["checkout", "main"])?;
        std::fs::write(root.join("main-only.txt"), "base only\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "Advance base"])?;
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git(root, &["checkout", "feature"])?;
        let repo = repository(root, None)?;
        assert_eq!(repo.merge_base.as_deref(), Some(base.as_str()));
        assert!(
            !repo
                .files
                .iter()
                .any(|f| f.path == Path::new("main-only.txt"))
        );
        let buffer = "fn main() {\n    unsaved();\n    added();\n}\n";
        let data = file_data(&repo, &root.join("src/code.rs"), Some(buffer.into()), true)?;
        assert_eq!(data.blame.len(), 4);
        assert!(!data.blame[0].local());
        assert!(data.blame[1].local());
        assert_eq!(data.blame[0].author, "Test Author");
        assert!(data.marks.contains(&(1, Mark::Modified)));
        let original = file_data(&repo, &root.join("src/code.rs"), None, true)?;
        let detail = commit_detail(&repo, &original.blame[1])?;
        assert_eq!(detail.subject, "Change function");
        assert!(detail.pr_note.is_some());
        Ok(())
    }
    #[test]
    fn missing_comparison_branch_does_not_load_the_default() -> Result<()> {
        let dir = setup()?;
        let root = dir.path();
        assert_eq!(repository(root, None)?.base, "origin/main");
        let error = repository(root, Some("origin/release")).unwrap_err();
        assert!(error.to_string().contains("origin/release is unavailable"));
        Ok(())
    }
    #[test]
    fn alternate_base_and_empty_repository_are_supported() -> Result<()> {
        let dir = setup()?;
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/master", "main"],
        )?;
        assert_eq!(
            repository(dir.path(), Some("origin/master"))?.base,
            "origin/master"
        );
        let empty = tempfile::tempdir()?;
        git(empty.path(), &["init", "-b", "main"])?;
        std::fs::write(empty.path().join("first.txt"), "first\n")?;
        let repo = repository(empty.path(), None)?;
        assert!(repo.head.is_empty());
        assert!(repo.files[0].uncommitted);
        assert_eq!(
            file_data(&repo, &empty.path().join("first.txt"), None, true)?.marks,
            [(0, Mark::Added)]
        );
        Ok(())
    }
    #[test]
    fn line_marks_use_green_blue_and_deletion_anchors() {
        assert_eq!(line_marks("a\nb\n", "a\nnew\nb\n"), [(1, Mark::Added)]);
        assert_eq!(line_marks("a\nb\n", "a\nchanged\n"), [(1, Mark::Modified)]);
        assert_eq!(line_marks("a\nb\n", "a\n"), [(1, Mark::Deleted)]);
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(86400), "1970-01-02");
    }
    #[test]
    fn github_remote_and_pr_metadata_are_normalized() {
        for url in [
            "git@github.com:owner/repo.git",
            "https://github.com/owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
        ] {
            assert_eq!(remote(url).unwrap().web(), "https://github.com/owner/repo");
        }
        let value = serde_json::json!({"number":42,"title":"Improve navigation","html_url":"https://github.com/owner/repo/pull/42","url":"https://api.github.com/repos/owner/repo/pulls/42","body":"Full **description**","user":{"login":"author"},"base":{"ref":"main"},"head":{"ref":"feature"},"state":"open"});
        let pr = pull_request(&value).unwrap();
        assert_eq!(pr.url, "https://github.com/owner/repo/pull/42");
        assert_eq!(pr.body, "Full **description**");
        assert_eq!(pr.base, "main");
    }
}
