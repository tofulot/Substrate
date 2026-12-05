//! The sensitive-source policy for repository data sent to model providers.
//!
//! Every automatic path that sends repository content to a provider (the
//! context snapshot and selection, `read_file`, `search_repository`,
//! `git_diff`, and the verification diff) applies these checks. The only
//! exception is output of a shell command the user approved, whose command
//! line is shown before it runs.

use std::path::Path;

/// File and directory names that hold credentials or local data.
const SENSITIVE_NAMES: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".git-credentials",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "auth.json",
];
/// Name prefixes for environment and secrets files.
const SENSITIVE_PREFIXES: &[&str] = &[".env", "secrets.", "credentials."];
/// Extensions for keys, certificates, keystores and databases.
const SENSITIVE_SUFFIXES: &[&str] = &[
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".keystore",
    ".jks",
    ".db",
    ".sqlite",
    ".sqlite3",
    ".db-wal",
    ".db-shm",
    ".sqlite-wal",
    ".sqlite-shm",
];

/// Whether any component of a workspace-relative path is sensitive.
pub fn sensitive_path(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        name == ".git"
            || SENSITIVE_NAMES.contains(&name.as_str())
            || SENSITIVE_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || SENSITIVE_SUFFIXES
                .iter()
                .any(|suffix| name.ends_with(suffix))
    })
}

/// Whether text contains a PEM or PGP private key block.
pub fn contains_private_key(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.starts_with("-----BEGIN ")
            && (line.ends_with("PRIVATE KEY-----") || line.ends_with("PRIVATE KEY BLOCK-----"))
    })
}

/// Why content from `path` may not be sent automatically, if it may not.
pub fn provider_exclusion(path: &Path, content: &str) -> Option<&'static str> {
    if sensitive_path(path) {
        Some("sensitive path")
    } else if contains_private_key(content) {
        Some("private key material")
    } else {
        None
    }
}

/// Remove the sections of a unified Git diff whose paths are sensitive or
/// whose text contains a private key. Each removed file is named in a note so
/// the model knows the diff is incomplete.
pub fn filter_diff(diff: &str) -> String {
    filter_diff_with(diff, |_| false)
}

/// The new and old paths named by each section of a unified Git diff.
pub fn diff_paths(diff: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for section in split_diff(diff) {
        for path in [diff_path(section), diff_old_path(section)]
            .into_iter()
            .flatten()
        {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// Like [`filter_diff`], and also removes a section when `has_private_key`
/// reports a private key in the full content of its new or old file. A hunk
/// shows only a few lines around each change, so a key marker elsewhere in
/// the file would otherwise go unseen.
pub fn filter_diff_with(diff: &str, has_private_key: impl Fn(&str) -> bool) -> String {
    let mut out = String::new();
    let mut omitted = Vec::new();
    for section in split_diff(diff) {
        let path = diff_path(section);
        let excluded = path
            .as_deref()
            .is_some_and(|p| sensitive_path(Path::new(p)))
            || diff_old_path(section).is_some_and(|p| sensitive_path(Path::new(&p)))
            || path.as_deref().is_some_and(&has_private_key)
            || diff_old_path(section).is_some_and(|p| has_private_key(&p))
            || contains_private_key(section)
            // Diff lines carry a leading '+', '-' or ' ' before the content.
            || section
                .lines()
                .any(|line| contains_private_key(line.get(1..).unwrap_or("")));
        if excluded {
            omitted.push(path.unwrap_or_else(|| "(unknown path)".into()));
        } else {
            out.push_str(section);
        }
    }
    if !omitted.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "[Diff omitted for {} by the sensitive-source policy: {}]\n",
            if omitted.len() == 1 {
                "1 file"
            } else {
                "files"
            },
            omitted.join(", ")
        ));
    }
    out
}

fn split_diff(diff: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = diff
        .match_indices("diff --git ")
        .map(|(index, _)| index)
        .filter(|index| *index == 0 || diff.as_bytes()[index - 1] == b'\n')
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
        .iter()
        .zip(starts.iter().skip(1).chain(std::iter::once(&diff.len())))
        .map(|(start, end)| &diff[*start..*end])
        .filter(|section| !section.is_empty())
        .collect()
}

fn unquote(path: &str) -> String {
    path.trim().trim_matches('"').to_owned()
}

/// The new path of a diff section, from its `+++ b/` line or header.
fn diff_path(section: &str) -> Option<String> {
    for line in section.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            let path = unquote(path);
            if path != "/dev/null" {
                return Some(path.strip_prefix("b/").unwrap_or(&path).to_owned());
            }
        }
        if line.starts_with("@@") {
            break;
        }
    }
    let header = section.lines().next()?.strip_prefix("diff --git ")?;
    let index = header.rfind(" b/")?;
    Some(unquote(&header[index + 3..]))
}

fn diff_old_path(section: &str) -> Option<String> {
    let mut old = None;
    for line in section.lines() {
        if let Some(path) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("rename from "))
        {
            let path = unquote(path);
            if path != "/dev/null" {
                old = Some(path.strip_prefix("a/").unwrap_or(&path).to_owned());
            }
        }
        if line.starts_with("@@") {
            break;
        }
    }
    old
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_sensitive_paths() {
        for path in [
            ".env",
            "config/.env.local",
            "deploy/secrets.yaml",
            "certs/server.PEM",
            "home/.ssh/config",
            ".aws/credentials",
            "data/app.sqlite3",
            ".git/config",
            ".git-credentials",
        ] {
            assert!(sensitive_path(Path::new(path)), "{path}");
        }
        for path in ["src/env.rs", "docs/keys.md", "environment.ts", "README.md"] {
            assert!(!sensitive_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn detects_private_keys() {
        assert!(contains_private_key(
            "x\n  -----BEGIN OPENSSH PRIVATE KEY-----\nabc"
        ));
        assert!(contains_private_key(
            "-----BEGIN PGP PRIVATE KEY BLOCK-----"
        ));
        assert!(!contains_private_key("-----BEGIN PUBLIC KEY-----"));
        assert_eq!(
            provider_exclusion(Path::new("a.txt"), "-----BEGIN RSA PRIVATE KEY-----"),
            Some("private key material")
        );
        assert_eq!(provider_exclusion(Path::new("a.txt"), "fine"), None);
    }

    #[test]
    fn filters_sensitive_sections_from_diffs() {
        let diff = "diff --git a/src/app.rs b/src/app.rs\n--- a/src/app.rs\n+++ b/src/app.rs\n@@ -1 +1 @@\n-a\n+b\n\
diff --git a/.env b/.env\n--- a/.env\n+++ b/.env\n@@ -1 +1 @@\n-TOKEN=old\n+TOKEN=SYNTHETIC_DIFF_SECRET\n\
diff --git a/notes.txt b/notes.txt\nnew file mode 100644\n--- /dev/null\n+++ b/notes.txt\n@@ -0,0 +1 @@\n+-----BEGIN PRIVATE KEY-----\n\
diff --git a/old.key b/moved.txt\nsimilarity index 100%\nrename from old.key\nrename to moved.txt\n";
        let filtered = filter_diff(diff);
        assert!(filtered.contains("+b\n"));
        assert!(!filtered.contains("SYNTHETIC_DIFF_SECRET"));
        assert!(!filtered.contains("BEGIN PRIVATE KEY"));
        assert!(!filtered.contains("rename to moved.txt"));
        assert!(filtered.contains("sensitive-source policy: .env, notes.txt, moved.txt"));
        assert_eq!(filter_diff(""), "");
        let clean = "diff --git a/x b/x\n--- a/x\n+++ b/x\n";
        assert_eq!(filter_diff(clean), clean);
    }
}
