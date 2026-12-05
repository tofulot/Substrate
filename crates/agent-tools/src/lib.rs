use agent_protocol::Preview;
use agent_protocol::policy;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
mod npm;
mod verification;
mod web;
pub use npm::{npm_start_script, verify_npm_app};
pub use verification::IsolatedChecks;
pub use web::WebTools;

pub fn is_shell_tool(name: &str) -> bool {
    matches!(name, "execute_command" | "run_check")
}
pub const MAX_FILE: u64 = 512 * 1024;
pub fn workspace(path: &str) -> Result<PathBuf> {
    let root = std::fs::canonicalize(path)?;
    ensure!(root.is_dir(), "Select a directory");
    Ok(root)
}
/// Whether a path component names Git metadata. Compared without case,
/// because macOS and Windows volumes usually treat `.GIT` as `.git`.
fn is_git_dir(component: &std::ffi::OsStr) -> bool {
    component.to_str().is_some_and(|name| {
        name.eq_ignore_ascii_case(".git")
            // Windows also ignores trailing dots and spaces in names.
            || name.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")
    })
}
/// Check a canonical (symlink-free) path: it must be inside the workspace
/// and must not reach Git metadata, whatever name was used to get there.
fn ensure_confined(root: &Path, canonical: &Path) -> Result<()> {
    let inside = canonical
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("Path escapes the workspace"))?;
    ensure!(
        !inside.components().any(|c| is_git_dir(c.as_os_str())),
        "Git internals are protected"
    );
    Ok(())
}
pub fn resolve(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    ensure!(
        !relative.is_empty() && !path.is_absolute(),
        "Path must be relative to the workspace"
    );
    ensure!(
        path.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "Path traversal is forbidden"
    );
    ensure!(
        !path.components().any(|c| is_git_dir(c.as_os_str())),
        "Git internals are protected"
    );
    let joined = root.join(path);
    let mut ancestor = joined.as_path();
    while !ancestor.exists() {
        // A dangling symlink must not be treated as a safe missing file.
        ensure!(
            std::fs::symlink_metadata(ancestor).is_err(),
            "Dangling symlink is forbidden"
        );
        ancestor = ancestor.parent().context("Invalid path")?;
    }
    // Check where the path really leads, so a symlink to .git or outside the
    // workspace is refused even when the requested name looks harmless.
    ensure_confined(root, &std::fs::canonicalize(ancestor)?)?;
    Ok(joined)
}
#[cfg(unix)]
fn same_object(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}
#[cfg(not(unix))]
fn same_object(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}
/// Read a workspace file through the object that was actually opened. After
/// opening, the path is resolved again and must still lead, inside the
/// workspace, to that same file; the size limit applies to the bytes read,
/// not to an earlier size check.
async fn read_confined(root: &Path, file: &Path, limit: u64) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let handle = tokio::fs::File::open(file).await?;
    let opened = handle.metadata().await?;
    ensure!(opened.is_file(), "Not a regular file");
    ensure!(opened.len() <= limit, "File exceeds 512 KiB");
    let canonical = tokio::fs::canonicalize(file).await?;
    ensure_confined(root, &canonical)?;
    ensure!(
        same_object(&opened, &tokio::fs::metadata(&canonical).await?),
        "File was replaced while it was being read"
    );
    let mut bytes = Vec::new();
    handle.take(limit + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= limit, "File exceeds 512 KiB");
    Ok(bytes)
}
pub fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("Missing string argument: {key}"))
}
pub async fn read(root: &Path, path: &str) -> Result<String> {
    let file = resolve(root, path)?;
    String::from_utf8(read_confined(root, &file, MAX_FILE).await?)
        .context("Cannot read file as UTF-8")
}
async fn read_for_model(root: &Path, args: &Value) -> Result<Value> {
    let path = string(args, "path")?;
    ensure!(
        !policy::sensitive_path(Path::new(path)),
        "{path} is excluded by the sensitive-source policy. Ask the user for any value you need from it."
    );
    let content = read(root, path).await?;
    ensure!(
        !policy::contains_private_key(&content),
        "{path} contains private key material and is excluded by the sensitive-source policy."
    );
    if args.get("start_line").is_none() && args.get("end_line").is_none() {
        return Ok(json!({"content":content}));
    }
    let start = args["start_line"].as_u64().unwrap_or(1) as usize;
    let end = args["end_line"]
        .as_u64()
        .map_or(start + 199, |line| line as usize);
    ensure!(
        start <= end && end - start < 200,
        "Request at most 200 lines"
    );
    let total = content.lines().count();
    ensure!(
        start <= total,
        "Start line is beyond the end of the file ({total} lines)"
    );
    let mut excerpt = String::new();
    let mut lines = 0;
    for line in content
        .split_inclusive('\n')
        .skip(start - 1)
        .take(end - start + 1)
    {
        let remaining = (24 * 1024usize).saturating_sub(excerpt.len());
        if line.len() > remaining {
            if lines == 0 {
                let boundary = line.floor_char_boundary(remaining);
                return Ok(
                    json!({"path":path,"content":&line[..boundary],"start_line":start,
                    "end_line":start,"total_lines":total,"truncated_line":true,
                    "next_line":(start < total).then_some(start + 1),
                    "sha256":format!("{:x}",Sha256::digest(content.as_bytes()))}),
                );
            }
            break;
        }
        excerpt.push_str(line);
        lines += 1;
    }
    Ok(
        json!({"path":path,"content":excerpt,"start_line":start,"end_line":start + lines - 1,
        "total_lines":total,"next_line":(start + lines <= total).then_some(start + lines),
        "sha256":format!("{:x}",Sha256::digest(content.as_bytes()))}),
    )
}
/// Entries returned per page of a directory listing.
pub const LIST_PAGE: usize = 1000;
/// Directory entries examined before a listing stops counting.
const LIST_SCAN_LIMIT: usize = 200_000;
/// One page of a directory, folders first and then by case-insensitive name,
/// so every entry is reachable by paging with `offset`. `next_offset` is set
/// while entries remain.
pub async fn entries(root: &Path, path: &str, offset: usize) -> Result<Value> {
    let dir = if path.is_empty() {
        root.to_path_buf()
    } else {
        resolve(root, path)?
    };
    let mut reader = tokio::fs::read_dir(dir).await?;
    let mut all = vec![];
    let mut scan_limited = false;
    while let Some(entry) = reader.next_entry().await? {
        if all.len() >= LIST_SCAN_LIMIT {
            scan_limited = true;
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if [
            ".git",
            "node_modules",
            "target",
            ".DS_Store",
            "out",
            "release",
        ]
        .contains(&name.as_str())
        {
            continue;
        }
        let ft = entry.file_type().await?;
        if ft.is_symlink() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)?
            .to_string_lossy()
            .to_string();
        all.push((!ft.is_dir(), name.to_lowercase(), name, relative));
    }
    all.sort();
    let total = all.len();
    let page: Vec<Value> = all
        .into_iter()
        .skip(offset)
        .take(LIST_PAGE)
        .map(|(file, _, name, path)| json!({"name":name,"path":path,"directory":!file}))
        .collect();
    let next = offset.saturating_add(page.len());
    Ok(json!({
        "entries": page,
        "total": total,
        "next_offset": (next < total).then_some(next),
        "scan_limited": scan_limited,
    }))
}
pub async fn preview(root: &Path, args: &Value) -> Result<Preview> {
    let path = string(args, "path")?;
    let file = resolve(root, path)?;
    let old = string(args, "old_text")?;
    let new = string(args, "new_text")?;
    ensure!(new.len() as u64 <= MAX_FILE, "Replacement exceeds 512 KiB");
    let existed = tokio::fs::symlink_metadata(&file).await.is_ok();
    let before = if existed {
        read(root, path).await?
    } else {
        String::new()
    };
    let after = if old.is_empty() {
        // Creates a new file, or fills an existing file that is empty.
        ensure!(
            before.is_empty(),
            "Empty old_text is allowed only for a new or empty file"
        );
        new.to_owned()
    } else {
        ensure!(
            before.matches(old).count() == 1,
            "old_text must match exactly once; read the file and retry"
        );
        before.replacen(old, new, 1)
    };
    ensure!(after.len() as u64 <= MAX_FILE, "Result exceeds 512 KiB");
    Ok(Preview {
        path: path.into(),
        before,
        after,
        existed: Some(existed),
    })
}
pub async fn apply(root: &Path, p: &Preview) -> Result<Value> {
    let file = resolve(root, &p.path)?;
    let exists = tokio::fs::symlink_metadata(&file).await.is_ok();
    match p.existed {
        Some(false) => ensure!(
            !exists,
            "A file appeared at this path since approval was requested; edit cancelled"
        ),
        Some(true) => ensure!(
            exists,
            "File was removed since approval was requested; edit cancelled"
        ),
        None => {}
    }
    let current = if exists {
        read(root, &p.path).await?
    } else {
        String::new()
    };
    ensure!(
        current == p.before,
        "File changed since approval was requested; edit cancelled"
    );
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // Validate again after creating parents to catch external symlink changes,
    // then write through the parent's canonical path so the checked folder
    // is the one written to.
    let file = resolve(root, &p.path)?;
    let parent = tokio::fs::canonicalize(file.parent().context("Invalid path")?).await?;
    ensure_confined(root, &parent)?;
    let parent_object = tokio::fs::metadata(&parent).await?;
    let file = parent.join(file.file_name().context("Invalid path")?);
    if p.existed == Some(false) {
        // create_new fails if the destination exists, so a file that appears
        // in the meantime is never overwritten. It needs no hard-link
        // support, which exFAT, FAT and some network shares lack.
        use tokio::io::AsyncWriteExt;
        let mut created = match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .await
        {
            Ok(created) => created,
            Err(error) => {
                ensure!(
                    error.kind() != std::io::ErrorKind::AlreadyExists,
                    "A file appeared at this path since approval was requested; edit cancelled"
                );
                return Err(error.into());
            }
        };
        if let Err(error) = async {
            created.write_all(p.after.as_bytes()).await?;
            created.flush().await
        }
        .await
        {
            drop(created);
            let _ = tokio::fs::remove_file(&file).await;
            return Err(error.into());
        }
        return Ok(json!({"path":p.path,"bytes":p.after.len(),"applied":true}));
    }
    let temp = file.with_file_name(format!(".substrate-{}", uuid::Uuid::new_v4()));
    tokio::fs::write(&temp, &p.after).await?;
    if let Ok(metadata) = tokio::fs::metadata(&file).await {
        tokio::fs::set_permissions(&temp, metadata.permissions()).await?;
    }
    // The folder must still be the one that was checked.
    let unchanged = tokio::fs::canonicalize(&parent).await.ok().as_deref() == Some(&parent)
        && tokio::fs::metadata(&parent)
            .await
            .is_ok_and(|now| same_object(&now, &parent_object));
    if !unchanged {
        let _ = tokio::fs::remove_file(&temp).await;
        anyhow::bail!("The folder changed since approval was requested; edit cancelled");
    }
    tokio::fs::rename(&temp, &file).await?;
    Ok(json!({"path":p.path,"bytes":p.after.len(),"applied":true}))
}
// Kill the entire process group on Unix, including grandchildren of the shell.
struct ProcessGroup(Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}
/// Decodes UTF-8 across read boundaries, holding back an incomplete trailing
/// sequence until the next chunk arrives. Invalid bytes become U+FFFD.
#[derive(Default)]
struct Utf8Stream {
    pending: Vec<u8>,
}
impl Utf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = self.pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    // from_utf8 reported this prefix as valid.
                    text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(len) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[len..];
                        }
                        // Incomplete sequence at the end: wait for more bytes.
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }
    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}
async fn drain<R: AsyncRead + Unpin>(mut pipe: R, tx: mpsc::Sender<String>) -> Result<String> {
    let mut output = Vec::new();
    let mut live = Utf8Stream::default();
    let mut buf = [0u8; 4096];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if output.len() < 64 * 1024 {
            let take = n.min(64 * 1024 - output.len());
            output.extend_from_slice(&buf[..take]);
            let text = live.push(&buf[..take]);
            if !text.is_empty() {
                let _ = tx.send(text).await;
            }
        }
    }
    let tail = live.finish();
    if !tail.is_empty() {
        let _ = tx.send(tail).await;
    }
    Ok(String::from_utf8_lossy(&output).to_string())
}
pub async fn command(
    root: &Path,
    script: &str,
    cancel: &CancellationToken,
    output: mpsc::Sender<String>,
) -> Result<Value> {
    let mut cmd = shell(script)?;
    run_command(root, &mut cmd, cancel, output).await
}

fn shell(script: &str) -> Result<Command> {
    ensure!(
        !script.trim().is_empty() && script.len() < 16_000,
        "Invalid command"
    );
    Ok(if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args(["/D", "/S", "/C", script]);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    })
}

async fn run_command(
    root: &Path,
    cmd: &mut Command,
    cancel: &CancellationToken,
    output: mpsc::Sender<String>,
) -> Result<Value> {
    let (mut child, group, stdout, stderr) = spawn_command(root, cmd, output)?;
    let exit = tokio::select! {
        _=cancel.cancelled()=>Err(anyhow::anyhow!("Command cancelled")),
        result=tokio::time::timeout(Duration::from_secs(120),child.wait())=>match result {
            Ok(status)=>Ok(status?),
            Err(_)=>Err(anyhow::anyhow!("Command timed out after 120 seconds")),
        }
    };
    // A daemon may retain the pipes after its parent exits.
    drop(group);
    if exit.is_err() {
        let _ = child.kill().await;
        stdout.abort();
        stderr.abort();
    }
    Ok(json!({"exit_code":exit?.code(),"stdout":stdout.await??,"stderr":stderr.await??}))
}

type OutputReader = tokio::task::JoinHandle<Result<String>>;

fn spawn_command(
    root: &Path,
    cmd: &mut Command,
    output: mpsc::Sender<String>,
) -> Result<(Child, ProcessGroup, OutputReader, OutputReader)> {
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Credentials must never leak into tool subprocesses.
    for name in [
        "SUBQ_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "BRAVE_SEARCH_API_KEY",
    ] {
        cmd.env_remove(name);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let group = ProcessGroup(child.id());
    let out = child.stdout.take().context("No stdout")?;
    let err = child.stderr.take().context("No stderr")?;
    let a = tokio::spawn(drain(out, output.clone()));
    let b = tokio::spawn(drain(err, output));
    Ok((child, group, a, b))
}
pub async fn git(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(root, args).await?).into())
}
/// Run Git and return its raw standard output.
pub async fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("git")
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(root)
            .env("GIT_PAGER", "cat")
            .env_remove("BRAVE_SEARCH_API_KEY")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        result.status.success(),
        "Git: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    ensure!(
        result.stdout.len() <= 2 * 1024 * 1024,
        "Git output exceeds 2 MiB"
    );
    Ok(result.stdout)
}
/// Arguments for a diff of the workspace folder against HEAD, with paths
/// relative to the workspace even when it is a subdirectory of the repository.
pub const WORKSPACE_DIFF: &[&str] = &[
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--relative",
    "HEAD",
    "--",
    ".",
];
/// The workspace diff against HEAD with sensitive files left out, for any
/// diff that is sent to a provider.
pub async fn workspace_diff(root: &Path) -> Result<String> {
    let diff = git(root, WORKSPACE_DIFF).await?;
    // A hunk shows only the lines near a change, so check each file's whole
    // committed and working content for private key material too.
    let mut with_keys = std::collections::HashSet::new();
    for path in policy::diff_paths(&diff) {
        let committed = git(
            root,
            &[
                "show",
                "--no-ext-diff",
                "--no-textconv",
                &format!("HEAD:./{path}"),
            ],
        )
        .await
        .unwrap_or_default();
        let working = match resolve(root, &path) {
            Ok(file)
                if tokio::fs::metadata(&file)
                    .await
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= 8 * 1024 * 1024) =>
            {
                tokio::fs::read(file).await.unwrap_or_default()
            }
            _ => Vec::new(),
        };
        if policy::contains_private_key(&committed)
            || policy::contains_private_key(&String::from_utf8_lossy(&working))
        {
            with_keys.insert(path);
        }
    }
    Ok(policy::filter_diff_with(&diff, |path| {
        with_keys.contains(path)
    }))
}
/// Changes inside the workspace folder, with workspace-relative paths. When
/// the workspace is a subdirectory of a repository, sibling changes are left
/// out and Git's repository-relative paths are rewritten.
pub async fn changes(root: &Path) -> Result<Value> {
    let prefix = git(root, &["rev-parse", "--show-prefix"]).await?;
    let prefix = prefix.trim_end_matches(['\r', '\n']);
    let output = git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ],
    )
    .await?;
    let mut parts = output.split('\0');
    let mut changes = vec![];
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        // With -z, a rename or copy is followed by its source path.
        let original = (status.contains('R') || status.contains('C'))
            .then(|| parts.next())
            .flatten();
        let Some(path) = entry[3..].strip_prefix(prefix) else {
            continue;
        };
        let mut change = json!({"status":status.trim(),"path":path});
        // A source outside the workspace cannot be shown; the file reads as new.
        if let Some(original) = original.and_then(|original| original.strip_prefix(prefix)) {
            change["original_path"] = json!(original);
        }
        changes.push(change);
    }
    Ok(json!(changes))
}
/// One side of a diff. Only `text` carries content; the others say why there
/// is none, so a missing side is never confused with an empty file.
fn diff_side(bytes: Option<std::io::Result<Vec<u8>>>, size: Option<u64>) -> (Value, &'static str) {
    if size.is_some_and(|size| size > MAX_FILE) {
        return (Value::Null, "too_large");
    }
    match bytes {
        // A genuinely added or deleted side is empty text.
        None => (json!(""), "absent"),
        Some(Err(_)) => (Value::Null, "unreadable"),
        Some(Ok(bytes)) if bytes.len() as u64 > MAX_FILE => (Value::Null, "too_large"),
        Some(Ok(bytes)) if bytes.contains(&0) => (Value::Null, "binary"),
        Some(Ok(bytes)) => match String::from_utf8(bytes) {
            Ok(text) => (json!(text), "text"),
            Err(_) => (Value::Null, "binary"),
        },
    }
}
/// HEAD and working-tree text for the Changes diff. A renamed or copied file
/// compares its source path in HEAD against the new working file. Each side
/// has a state: text, absent, binary, too_large or unreadable.
pub async fn changed_file(root: &Path, path: &str, original: Option<&str>) -> Result<Value> {
    let file = resolve(root, path)?;
    let head_path = match original {
        Some(original) => {
            resolve(root, original)?;
            original
        }
        None => path,
    };
    // "./" makes Git resolve the path from the workspace folder, which may be
    // a subdirectory of the repository.
    let object = format!("HEAD:./{head_path}");
    let (before, before_state) = match git(root, &["cat-file", "-s", &object]).await {
        // Not in HEAD (or no HEAD yet): the file is new.
        Err(_) => diff_side(None, None),
        Ok(size) => match size.trim().parse::<u64>() {
            Ok(size) if size > MAX_FILE => diff_side(None, Some(size)),
            Ok(_) => diff_side(
                Some(
                    git_bytes(root, &["cat-file", "blob", &object])
                        .await
                        .map_err(std::io::Error::other),
                ),
                None,
            ),
            Err(_) => diff_side(Some(Err(std::io::Error::other("size"))), None),
        },
    };
    let (after, after_state) = match tokio::fs::metadata(&file).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => diff_side(None, None),
        Err(error) => diff_side(Some(Err(error)), None),
        Ok(metadata) if !metadata.is_file() => {
            diff_side(Some(Err(std::io::Error::other("not a file"))), None)
        }
        Ok(metadata) if metadata.len() > MAX_FILE => diff_side(None, Some(metadata.len())),
        Ok(_) => diff_side(Some(tokio::fs::read(&file).await), None),
    };
    Ok(json!({
        "path": path,
        "original_path": original,
        "before": before,
        "after": after,
        "before_state": before_state,
        "after_state": after_state,
    }))
}
pub fn definitions() -> Vec<Value> {
    let defs = [
        (
            "read_file",
            "Read a UTF-8 workspace file. Prefer a line range around a symbol or search match. With no range, reads the whole file.",
            json!({"path":{"type":"string"},"start_line":{"type":"integer","minimum":1,"maximum":524288,"description":"First line, inclusive and 1-based; defaults to 1 when end_line is supplied."},"end_line":{"type":"integer","minimum":1,"maximum":524288,"description":"Last line, inclusive. At most 200 lines; a start without an end reads up to 200 lines."}}),
        ),
        (
            "list_files",
            "List a directory, folders first, 1,000 entries per page. Use an empty path for the workspace root. When next_offset is set, call again with that offset for the rest.",
            json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0,"maximum":200000,"description":"Entries to skip; use next_offset from the previous page."}}),
        ),
        (
            "search_repository",
            "Find text in the workspace. Use literal search for names and source text, and regex mode for patterns. Scope to a file or directory when possible.",
            json!({"query":{"type":"string"},"path":{"type":"string","description":"Optional workspace-relative file or directory. Defaults to the workspace root."},"mode":{"type":"string","enum":["literal","regex"],"description":"Defaults to literal."},"context_lines":{"type":"integer","minimum":0,"maximum":5,"description":"Lines to show on either side of each match. Defaults to zero."}}),
        ),
        (
            "web_search",
            "Search the public web with Brave Search. Returns ranked source URLs, titles, and snippets. Requires a Brave Search API key in Settings or BRAVE_SEARCH_API_KEY.",
            json!({"query":{"type":"string"}}),
        ),
        (
            "fetch_url",
            "Fetch a public HTTP(S) page or text/JSON endpoint now. Returns readable text, its final URL, and retrieval time for citation.",
            json!({"url":{"type":"string"}}),
        ),
        (
            "apply_patch",
            "Make one exact replacement, or with an empty old_text create a new file or fill an existing empty file. Approval follows the current mode.",
            json!({"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}}),
        ),
        (
            "execute_command",
            "Run a shell command in the workspace on the host. Requires approval. 120 second timeout.",
            json!({"command":{"type":"string"}}),
        ),
        (
            "run_check",
            "Run a targeted test or reproduction. State the behavior it checks. Use kind probe for exploratory checks that may deliberately fail, or verification for a check that must pass. A required command always counts as verification. Requires approval. 120 second timeout.",
            json!({"command":{"type":"string"},"purpose":{"type":"string"},"kind":{"type":"string","enum":["probe","verification"]}}),
        ),
        (
            "verify_npm_app",
            "Verify a new root npm app with a start script. First install its dependencies using an approved npm install if needed. This tool checks installed direct dependency versions against the registry and runs npm start. Electron apps must open a renderer page. Requests approval and stops only the launch it owns.",
            json!({}),
        ),
        (
            "git_diff",
            "Inspect the current tracked Git diff.",
            json!({}),
        ),
    ];
    defs.into_iter().map(|(name,description,properties)| {
        let required: Vec<_> = match name {
            "read_file" | "list_files" => vec!["path"],
            "search_repository" => vec!["query"],
            "run_check" => vec!["command", "purpose"],
            _ => properties.as_object().unwrap().keys().map(String::as_str).collect(),
        };
        json!({"type":"function","name":name,"description":description,"strict":true,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }).collect()
}

pub fn available_in_isolated_checks(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "list_files" | "search_repository" | "apply_patch" | "run_check" | "git_diff"
    )
}
pub fn validate(name: &str, args: &Value) -> Result<()> {
    let defs = definitions();
    let def = defs
        .iter()
        .find(|d| d["name"] == name)
        .context("Unknown tool")?;
    let obj = args
        .as_object()
        .context("Tool arguments must be an object")?;
    let props = def["parameters"]["properties"].as_object().unwrap();
    ensure!(
        def["parameters"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .all(|key| obj.contains_key(key.as_str().unwrap()))
            && obj
                .iter()
                .all(|(key, value)| props.get(key).is_some_and(|schema| {
                    if schema["type"] == "integer" {
                        value.as_u64().is_some_and(|n| {
                            n >= schema["minimum"].as_u64().unwrap()
                                && n <= schema["maximum"].as_u64().unwrap()
                        })
                    } else {
                        value.is_string()
                            && schema["enum"]
                                .as_array()
                                .is_none_or(|values| values.contains(value))
                    }
                })),
        "Tool arguments do not match schema"
    );
    if name == "run_check" {
        let command = string(args, "command")?;
        let command = command
            .trim()
            .trim_end_matches(';')
            .split_whitespace()
            .collect::<Vec<_>>();
        ensure!(
            !matches!(
                command.as_slice(),
                [] | ["true" | "/bin/true" | "/usr/bin/true" | ":"] | ["exit", "0"]
            ),
            "A check must exercise the workspace or validate an observable result"
        );
        let purpose = string(args, "purpose")?;
        ensure!(
            !purpose.trim().is_empty() && purpose.len() <= 512,
            "A check requires a purpose of at most 512 bytes"
        );
    }
    Ok(())
}
/// Drop ripgrep `--null` result lines from files the sensitive-source policy
/// excludes, by path or by private key content, and restore the usual
/// `path:line` layout.
fn filter_search_output(root: &Path, text: &str) -> String {
    let mut allowed = std::collections::HashMap::<String, bool>::new();
    let mut out = String::new();
    for line in text.lines() {
        match line.split_once('\0') {
            Some((path, rest)) => {
                let relative = path.strip_prefix("./").unwrap_or(path);
                let ok = *allowed.entry(relative.to_owned()).or_insert_with(|| {
                    !policy::sensitive_path(Path::new(relative))
                        && std::fs::read(root.join(relative)).is_ok_and(|bytes| {
                            !policy::contains_private_key(&String::from_utf8_lossy(&bytes))
                        })
                });
                if !ok {
                    continue;
                }
                // ripgrep separates a match's line number with ':' and a
                // context line's with '-'; use the same before the path.
                let separator = rest
                    .chars()
                    .find(|c| !c.is_ascii_digit())
                    .filter(|c| *c == '-')
                    .unwrap_or(':');
                out.push_str(path);
                out.push(separator);
                out.push_str(rest);
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}
pub async fn execute(
    root: &Path,
    name: &str,
    args: &Value,
    web: &WebTools,
    cancel: &CancellationToken,
    output: mpsc::Sender<String>,
) -> Result<Value> {
    validate(name, args)?;
    match name {
        "read_file" => read_for_model(root, args).await,
        "list_files" => {
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            entries(root, string(args, "path")?, offset).await
        }
        "web_search" => web.search(string(args, "query")?, cancel).await,
        "fetch_url" => web.fetch(string(args, "url")?, cancel).await,
        "git_diff" => Ok(json!(workspace_diff(root).await?)),
        "execute_command" | "run_check" => {
            command(root, string(args, "command")?, cancel, output).await
        }
        "verify_npm_app" => verify_npm_app(root, cancel, output).await,
        "search_repository" => {
            let path = args["path"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            let scoped = resolve(root, path)?.canonicalize()?;
            let scoped = scoped.strip_prefix(root)?;
            ensure!(
                !Path::new(path)
                    .components()
                    .chain(scoped.components())
                    .any(|part| policy::sensitive_path(Path::new(part.as_os_str()))),
                "Search path is excluded by the sensitive-source policy"
            );
            let context = args["context_lines"].as_u64().unwrap_or(0).to_string();
            let mode = if args["mode"] == "regex" {
                "--no-fixed-strings"
            } else {
                "--fixed-strings"
            };
            let result = tokio::time::timeout(
                Duration::from_secs(15),
                Command::new(std::env::var_os("SUBSTRATE_RG").unwrap_or_else(|| "rg".into()))
                    .args([
                        "--no-config",
                        "--with-filename",
                        "--line-number",
                        "--no-heading",
                        "--color",
                        "never",
                        "--max-count",
                        "30",
                        "--max-columns",
                        "300",
                        "--glob",
                        "!.env*",
                        "--glob",
                        "!*.pem",
                        // Separate the path with NUL so results can be
                        // filtered by the sensitive-source policy below.
                        "--null",
                        mode,
                        "--context",
                        &context,
                        "--",
                        string(args, "query")?,
                    ])
                    .arg(Path::new(".").join(scoped))
                    .current_dir(root)
                    .env_remove("BRAVE_SEARCH_API_KEY")
                    .kill_on_drop(true)
                    .output(),
            )
            .await??;
            ensure!(
                result.status.code().is_some_and(|c| c <= 1),
                "Search failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            let text = String::from_utf8_lossy(&result.stdout);
            Ok(json!(
                filter_search_output(root, &text)
                    .chars()
                    .take(24_000)
                    .collect::<String>()
            ))
        }
        _ => bail!("Unsupported tool"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn patches_distinguish_an_empty_file_from_no_file() {
        let root = root();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        // Insert into a known empty file.
        let fill = preview(
            &root,
            &json!({"path":"empty.txt","old_text":"","new_text":"hello\n"}),
        )
        .await
        .unwrap();
        assert_eq!(fill.existed, Some(true));
        apply(&root, &fill).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("empty.txt")).unwrap(),
            "hello\n"
        );
        // An empty old_text still cannot replace a file with content.
        assert!(
            preview(
                &root,
                &json!({"path":"empty.txt","old_text":"","new_text":"x"})
            )
            .await
            .is_err()
        );

        // A pending creation is rejected if an empty file appears first.
        let create = preview(
            &root,
            &json!({"path":"new.txt","old_text":"","new_text":"made\n"}),
        )
        .await
        .unwrap();
        assert_eq!(create.existed, Some(false));
        std::fs::write(root.join("new.txt"), "").unwrap();
        let error = apply(&root, &create).await.unwrap_err();
        assert!(error.to_string().contains("appeared"), "{error}");
        assert_eq!(std::fs::read_to_string(root.join("new.txt")).unwrap(), "");

        // A pending fill is rejected if the empty file is removed first.
        std::fs::write(root.join("gone.txt"), "").unwrap();
        let fill = preview(
            &root,
            &json!({"path":"gone.txt","old_text":"","new_text":"x"}),
        )
        .await
        .unwrap();
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        assert!(
            apply(&root, &fill)
                .await
                .unwrap_err()
                .to_string()
                .contains("removed")
        );

        // A normal creation still works, with no temporary file left behind.
        let create = preview(
            &root,
            &json!({"path":"dir/made.txt","old_text":"","new_text":"ok"}),
        )
        .await
        .unwrap();
        apply(&root, &create).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("dir/made.txt")).unwrap(),
            "ok"
        );
        assert_eq!(std::fs::read_dir(root.join("dir")).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_output_keeps_a_character_split_across_reads() {
        let mut stream = Utf8Stream::default();
        let bytes = "café".as_bytes();
        let (first, second) = bytes.split_at(bytes.len() - 1);
        assert_eq!(stream.push(first), "caf");
        assert_eq!(stream.push(second), "é");
        assert_eq!(stream.finish(), "");
        // A four-byte character split one byte at a time.
        let emoji = "🦀".as_bytes();
        let mut text = String::new();
        for byte in emoji {
            text.push_str(&stream.push(std::slice::from_ref(byte)));
        }
        assert_eq!(text, "🦀");
    }

    #[test]
    fn live_output_replaces_invalid_bytes_without_waiting() {
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"a\xffb"), "a\u{FFFD}b");
        // A truncated sequence followed by ASCII is invalid, not incomplete.
        assert_eq!(stream.push(b"\xc3x"), "\u{FFFD}x");
        // A truncated sequence left at end of stream is flushed as a replacement.
        assert_eq!(stream.push(b"\xe2\x82"), "");
        assert_eq!(stream.finish(), "\u{FFFD}");
    }

    #[tokio::test]
    async fn drain_streams_split_characters_intact() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(64);
        let (tx, mut rx) = mpsc::channel(16);
        let task = tokio::spawn(drain(reader, tx));
        let bytes = "é".as_bytes();
        writer.write_all(&bytes[..1]).await.unwrap();
        writer.flush().await.unwrap();
        tokio::task::yield_now().await;
        writer.write_all(&bytes[1..]).await.unwrap();
        drop(writer);
        let saved = task.await.unwrap().unwrap();
        let mut live = String::new();
        while let Some(chunk) = rx.recv().await {
            live.push_str(&chunk);
        }
        assert_eq!(live, "é");
        assert_eq!(saved, "é");
    }

    fn git_sync(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn git_views_stay_inside_a_subdirectory_workspace() {
        let repo = root();
        git_sync(&repo, &["init", "-q"]);
        std::fs::create_dir_all(repo.join("sub dir/nested")).unwrap();
        std::fs::write(repo.join("sibling.txt"), "sibling\n").unwrap();
        std::fs::write(repo.join("sub dir/file.txt"), "before\n").unwrap();
        std::fs::write(repo.join("sub dir/nested/moved.txt"), "moved\n").unwrap();
        std::fs::write(repo.join("outside.txt"), "outside\n").unwrap();
        git_sync(&repo, &["add", "."]);
        git_sync(&repo, &["commit", "-q", "-m", "init"]);
        std::fs::write(repo.join("sibling.txt"), "changed sibling\n").unwrap();
        std::fs::write(repo.join("sub dir/file.txt"), "after\n").unwrap();
        std::fs::write(repo.join("sub dir/new.txt"), "new\n").unwrap();
        git_sync(
            &repo,
            &["mv", "sub dir/nested/moved.txt", "sub dir/renamed.txt"],
        );
        git_sync(&repo, &["mv", "outside.txt", "sub dir/arrived.txt"]);

        let workspace = repo.join("sub dir");
        let scoped = changes(&workspace).await.unwrap();
        let mut paths: Vec<_> = scoped
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["path"].as_str().unwrap(), c["original_path"].as_str()))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                ("arrived.txt", None),
                ("file.txt", None),
                ("new.txt", None),
                ("renamed.txt", Some("nested/moved.txt")),
            ]
        );

        let diff = changed_file(&workspace, "file.txt", None).await.unwrap();
        assert_eq!(diff["before"], "before\n");
        assert_eq!(diff["after"], "after\n");
        let diff = changed_file(&workspace, "renamed.txt", Some("nested/moved.txt"))
            .await
            .unwrap();
        assert_eq!(diff["before"], "moved\n");

        let patch = git(&workspace, WORKSPACE_DIFF).await.unwrap();
        assert!(patch.contains("a/file.txt"), "{patch}");
        assert!(!patch.contains("sibling"), "{patch}");
        assert!(!patch.contains("sub dir/"), "{patch}");

        // At the repository root nothing is filtered or rewritten.
        let all = changes(&repo).await.unwrap();
        assert!(
            all.as_array()
                .unwrap()
                .iter()
                .any(|c| c["path"] == "sibling.txt")
        );
        assert!(
            all.as_array()
                .unwrap()
                .iter()
                .any(|c| c["path"] == "sub dir/file.txt")
        );
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn workspace_diff_checks_whole_files_for_private_keys() {
        let root = root();
        git_sync(&root, &["init", "-q"]);
        let filler = "line\n".repeat(40);
        let keyed = format!("-----BEGIN PRIVATE KEY-----\nSYNTHETIC_FAR_SECRET\n{filler}end\n");
        std::fs::write(root.join("notes.txt"), &keyed).unwrap();
        std::fs::write(root.join("old.txt"), &keyed).unwrap();
        std::fs::write(root.join("app.txt"), "public\n").unwrap();
        git_sync(&root, &["add", "."]);
        git_sync(&root, &["commit", "-q", "-m", "init"]);
        // Changes far from the key marker, so no hunk shows it.
        std::fs::write(root.join("notes.txt"), keyed.replace("end\n", "changed\n")).unwrap();
        std::fs::write(root.join("old.txt"), format!("{filler}end\n")).unwrap();
        std::fs::write(root.join("app.txt"), "public changed\n").unwrap();

        let diff = workspace_diff(&root).await.unwrap();
        assert!(diff.contains("public changed"), "{diff}");
        assert_eq!(diff.matches("diff --git").count(), 1, "{diff}");
        assert!(
            diff.contains("sensitive-source policy: notes.txt, old.txt"),
            "{diff}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn diff_sides_distinguish_missing_from_unavailable_content() {
        let root = root();
        git_sync(&root, &["init", "-q"]);
        let large = "x".repeat(MAX_FILE as usize + 10);
        std::fs::write(root.join("large.txt"), &large).unwrap();
        std::fs::write(root.join("deleted.txt"), "gone\n").unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        std::fs::write(root.join("image.bin"), [0u8, 1, 2]).unwrap();
        git_sync(&root, &["add", "."]);
        git_sync(&root, &["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("large.txt"), format!("{large}y")).unwrap();
        std::fs::remove_file(root.join("deleted.txt")).unwrap();
        std::fs::write(root.join("empty.txt"), "now text\n").unwrap();
        std::fs::write(root.join("image.bin"), [0u8, 3]).unwrap();
        std::fs::write(root.join("added.txt"), "new\n").unwrap();
        let side = |diff: &Value| {
            (
                diff["before_state"].as_str().unwrap().to_owned(),
                diff["after_state"].as_str().unwrap().to_owned(),
            )
        };

        let diff = changed_file(&root, "large.txt", None).await.unwrap();
        assert_eq!(side(&diff), ("too_large".into(), "too_large".into()));
        assert!(diff["before"].is_null() && diff["after"].is_null());

        let diff = changed_file(&root, "deleted.txt", None).await.unwrap();
        assert_eq!(side(&diff), ("text".into(), "absent".into()));
        assert_eq!(
            (diff["before"].as_str(), diff["after"].as_str()),
            (Some("gone\n"), Some(""))
        );

        let diff = changed_file(&root, "added.txt", None).await.unwrap();
        assert_eq!(side(&diff), ("absent".into(), "text".into()));

        // A known empty file is text, not absent.
        let diff = changed_file(&root, "empty.txt", None).await.unwrap();
        assert_eq!(side(&diff), ("text".into(), "text".into()));
        assert_eq!(diff["before"], "");

        let diff = changed_file(&root, "image.bin", None).await.unwrap();
        assert_eq!(side(&diff), ("binary".into(), "binary".into()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn directory_listings_page_through_every_entry() {
        let root = root();
        std::fs::create_dir_all(root.join("big/zz-folder")).unwrap();
        for index in 0..LIST_PAGE + 1 {
            std::fs::write(root.join(format!("big/file-{index:04}.txt")), "").unwrap();
        }
        let first = entries(&root, "big", 0).await.unwrap();
        assert_eq!(first["total"], LIST_PAGE + 2);
        assert_eq!(first["next_offset"], LIST_PAGE);
        let page = first["entries"].as_array().unwrap();
        assert_eq!(page.len(), LIST_PAGE);
        // Folders sort first, then names in order, whatever the disk order.
        assert_eq!(page[0]["path"], "big/zz-folder");
        assert_eq!(page[1]["name"], "file-0000.txt");
        let second = entries(&root, "big", LIST_PAGE).await.unwrap();
        assert!(second["next_offset"].is_null());
        let rest = second["entries"].as_array().unwrap();
        assert_eq!(rest.len(), 2);
        assert_eq!(rest[1]["name"], format!("file-{:04}.txt", LIST_PAGE));
        assert!(validate("list_files", &json!({"path":"big"})).is_ok());
        assert!(validate("list_files", &json!({"path":"big","offset":LIST_PAGE})).is_ok());
        let past = entries(&root, "big", 5000).await.unwrap();
        assert!(past["entries"].as_array().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn model_tools_apply_the_sensitive_source_policy() {
        let root = root();
        git_sync(&root, &["init", "-q"]);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("app.txt"), "needle public\n").unwrap();
        std::fs::write(root.join(".env"), "needle SYNTHETIC_ENV_SECRET\n").unwrap();
        std::fs::write(
            root.join("config/server.key"),
            "needle SYNTHETIC_KEYFILE_SECRET\n",
        )
        .unwrap();
        std::fs::write(
            root.join("notes.txt"),
            "-----BEGIN PRIVATE KEY-----\nneedle SYNTHETIC_BLOCK_SECRET\n",
        )
        .unwrap();
        git_sync(&root, &["add", "-f", "."]);
        git_sync(&root, &["commit", "-q", "-m", "init"]);
        std::fs::write(root.join("app.txt"), "needle changed\n").unwrap();
        std::fs::write(root.join(".env"), "needle SYNTHETIC_ENV_SECRET_2\n").unwrap();

        for path in [".env", "config/server.key", "notes.txt"] {
            let error = read_for_model(&root, &json!({"path":path}))
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("sensitive-source policy"),
                "{error}"
            );
        }
        assert!(
            read_for_model(&root, &json!({"path":"app.txt"}))
                .await
                .is_ok()
        );

        let web = WebTools::new("").unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let search = execute(
            &root,
            "search_repository",
            &json!({"query":"needle","context_lines":1}),
            &web,
            &CancellationToken::new(),
            tx.clone(),
        )
        .await
        .unwrap()
        .to_string();
        assert!(search.contains("app.txt:1:needle changed"), "{search}");
        assert!(!search.contains("SYNTHETIC"), "{search}");
        assert!(!search.contains('\0'));

        let diff = execute(
            &root,
            "git_diff",
            &json!({}),
            &web,
            &CancellationToken::new(),
            tx,
        )
        .await
        .unwrap()
        .to_string();
        assert!(diff.contains("needle changed"), "{diff}");
        assert!(!diff.contains("SYNTHETIC"), "{diff}");
        assert!(diff.contains("sensitive-source policy: .env"), "{diff}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn renamed_changes_diff_against_the_original_head_path() {
        let root = root();
        git_sync(&root, &["init", "-q"]);
        std::fs::create_dir_all(root.join("old dir")).unwrap();
        std::fs::write(root.join("old dir/a file.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("pure.txt"), "same\n").unwrap();
        git_sync(&root, &["add", "."]);
        git_sync(&root, &["commit", "-q", "-m", "init"]);
        git_sync(&root, &["mv", "old dir/a file.txt", "new name.txt"]);
        git_sync(&root, &["mv", "pure.txt", "moved.txt"]);
        std::fs::write(root.join("new name.txt"), "one\ntwo\nthree\n").unwrap();

        let changes = changes(&root).await.unwrap();
        let changes = changes.as_array().unwrap();
        let edited = changes
            .iter()
            .find(|c| c["path"] == "new name.txt")
            .unwrap();
        assert_eq!(edited["status"], "RM");
        assert_eq!(edited["original_path"], "old dir/a file.txt");
        let pure = changes.iter().find(|c| c["path"] == "moved.txt").unwrap();
        assert_eq!(pure["status"], "R");
        assert_eq!(pure["original_path"], "pure.txt");
        assert_eq!(changes.len(), 2);

        let diff = changed_file(&root, "new name.txt", Some("old dir/a file.txt"))
            .await
            .unwrap();
        assert_eq!(diff["before"], "one\ntwo\n");
        assert_eq!(diff["after"], "one\ntwo\nthree\n");
        let diff = changed_file(&root, "moved.txt", Some("pure.txt"))
            .await
            .unwrap();
        assert_eq!(diff["before"], diff["after"]);
        // Without the source path the new name has no HEAD content.
        let diff = changed_file(&root, "moved.txt", None).await.unwrap();
        assert_eq!(diff["before"], "");
        assert_eq!(diff["before_state"], "absent");
        assert!(
            changed_file(&root, "moved.txt", Some("../escape"))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn root() -> PathBuf {
        let p = std::env::temp_dir().join(format!("substrate-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::canonicalize(p).unwrap()
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn git_metadata_and_confinement_hold_on_the_effective_path() {
        use std::os::unix::fs::symlink;
        let root = root();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(root.join("ok.txt"), "fine").unwrap();
        // Case and trailing-dot aliases of .git.
        for path in [".GIT/config", ".Git/HEAD", ".git./config", "sub/.GIT"] {
            assert!(resolve(&root, path).is_err(), "{path}");
        }
        // A harmless-looking name that leads into .git.
        symlink(root.join(".git"), root.join("meta")).unwrap();
        let error = resolve(&root, "meta/config").unwrap_err().to_string();
        assert!(error.contains("Git internals"), "{error}");
        assert!(read(&root, "meta/config").await.is_err());
        // A file inside the workspace replaced by a link to outside.
        let outside =
            std::env::temp_dir().join(format!("substrate-outside-{}", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "outside secret").unwrap();
        std::fs::remove_file(root.join("ok.txt")).unwrap();
        symlink(&outside, root.join("ok.txt")).unwrap();
        assert!(read(&root, "ok.txt").await.is_err());
        std::fs::remove_file(outside).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reads_are_limited_by_the_bytes_actually_read() {
        let root = root();
        let file = root.join("big.txt");
        std::fs::write(&file, "x".repeat(MAX_FILE as usize + 1)).unwrap();
        assert!(read(&root, "big.txt").await.is_err());
        // Validation is tied to the opened file: the confined read refuses a
        // path whose object differs from what was opened.
        std::fs::write(&file, "small").unwrap();
        assert_eq!(read_confined(&root, &file, 8).await.unwrap(), b"small");
        assert!(read_confined(&root, &file, 3).await.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_approved_edit_is_cancelled_when_its_folder_is_replaced() {
        use std::os::unix::fs::symlink;
        let root = root();
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/a.txt"), "old").unwrap();
        let approved = preview(
            &root,
            &json!({"path":"dir/a.txt","old_text":"old","new_text":"new"}),
        )
        .await
        .unwrap();
        // During approval the folder becomes a link into .git.
        std::fs::create_dir_all(root.join(".git/dir")).unwrap();
        std::fs::write(root.join(".git/dir/a.txt"), "old").unwrap();
        std::fs::rename(root.join("dir"), root.join("moved")).unwrap();
        symlink(root.join(".git/dir"), root.join("dir")).unwrap();
        assert!(apply(&root, &approved).await.is_err());
        assert_eq!(
            std::fs::read_to_string(root.join(".git/dir/a.txt")).unwrap(),
            "old"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn blocks_escape_and_invalid_args() {
        let p = root();
        assert!(resolve(&p, "../secret").is_err());
        assert!(resolve(&p, "/etc/passwd").is_err());
        assert!(resolve(&p, ".git/config").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/tmp", p.join("escape")).unwrap();
            assert!(resolve(&p, "escape/file").is_err());
        }
        assert!(validate("read_file", &json!({"path":"a","extra":1})).is_err());
        assert!(validate("execute_command", &json!({"command":1})).is_err());
        for command in ["true", ":", "exit 0"] {
            assert!(validate("run_check", &json!({"command":command,"purpose":"verify"})).is_err());
        }
        std::fs::remove_dir_all(p).unwrap();
    }
    #[tokio::test]
    async fn exact_patch_and_stale_approval() {
        let p = root();
        std::fs::write(p.join("file"), "hello hello").unwrap();
        assert!(
            preview(
                &p,
                &json!({"path":"file","old_text":"hello","new_text":"bye"})
            )
            .await
            .is_err()
        );
        let patch = preview(
            &p,
            &json!({"path":"file","old_text":"hello hello","new_text":"bye"}),
        )
        .await
        .unwrap();
        std::fs::write(p.join("file"), "changed").unwrap();
        assert!(apply(&p, &patch).await.is_err());
        let patch = preview(
            &p,
            &json!({"path":"new.txt","old_text":"","new_text":"new"}),
        )
        .await
        .unwrap();
        apply(&p, &patch).await.unwrap();
        assert_eq!(read(&p, "new.txt").await.unwrap(), "new");
        std::fs::remove_dir_all(p).unwrap();
    }
}
