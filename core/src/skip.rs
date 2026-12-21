//! Which parts of a folder sync to this computer ("every node_modules, wherever it is", is backed
//! up but not synced here), which files are never sent at all (they only exist while a program
//! runs), and which names this computer cannot hold (Windows refuses `a:b.txt`, `CON`, a name
//! ending in a dot, and two names that differ only in capitals).

use std::collections::{HashMap, HashSet};

/// Not synced to a new folder's computer unless the person ticks them: things each computer
/// makes for itself (build output, downloaded packages, caches, system clutter). They are still
/// backed up. The checkbox screen adds what it finds in the folder (models, tools, recordings).
pub const DEFAULT_SKIP: &[&str] = &[
    // Downloaded packages: each computer installs its own.
    "node_modules",
    ".venv",
    "site-packages",
    "__pycache__",
    "*.pyc",
    ".gradle",
    ".dart_tool",
    ".pub-cache",
    "pub-cache",
    // Build output and caches: each computer makes its own.
    "target",
    ".svelte-kit",
    ".next",
    ".turbo",
    ".parcel-cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "*.pdb",
    "*.ilk",
    // System clutter.
    "Thumbs.db",
    "desktop.ini",
    ".DS_Store",
];

/// Never sent, not even to the backup: files that only exist while a program runs. A git lock
/// copied to another computer would stop git there ("Another git process seems to be running").
pub const TRANSIENT: &[&str] = &[".git/**/*.lock", "~$*", "*.swp"];

/// The default list, as stored in a folder.
pub fn default_skip() -> Vec<String> {
    DEFAULT_SKIP.iter().map(|s| s.to_string()).collect()
}

/// Whether `path` is a file that only exists while a program runs.
pub fn transient(path: &str) -> bool {
    TRANSIENT.iter().any(|p| matches_one(p, path))
}

/// Whether `path` (`/`-separated, inside the folder) falls under one of `patterns`.
///
/// A pattern without `/` matches any one name in the path, so `node_modules` covers every
/// `node_modules` folder and all that is inside it. A pattern with `/` matches names in a row
/// anywhere in the path, or from the top of the folder when it starts with `/`; `**` stands for
/// any number of folders. `*` and `?` work inside a name.
pub fn matches(patterns: &[String], path: &str) -> bool {
    depth(patterns, path).is_some()
}

/// How many names of `path` lead to the outermost part a pattern covers (`a/node_modules/x`
/// under `node_modules`: 2), or `None` when no pattern covers it.
pub fn depth(patterns: &[String], path: &str) -> Option<usize> {
    let names: Vec<&str> = path.split('/').filter(|n| !n.is_empty()).collect();
    patterns.iter().filter_map(|p| depth_one(p, &names)).min()
}

fn matches_one(pattern: &str, path: &str) -> bool {
    let names: Vec<&str> = path.split('/').filter(|n| !n.is_empty()).collect();
    depth_one(pattern, &names).is_some()
}

fn depth_one(pattern: &str, names: &[&str]) -> Option<usize> {
    // Fast path for plain segment names like `node_modules`, `target`, `.venv`: zero allocations.
    if !pattern.contains(['/', '*', '?']) {
        if pattern.is_empty() {
            return None;
        }
        return names.iter().position(|n| *n == pattern).map(|i| i + 1);
    }
    let parts: Vec<&str> = pattern.split('/').filter(|n| !n.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    // A match may end before the last name: then the rest is inside a matched folder.
    if pattern.starts_with('/') {
        run(&parts, names)
    } else {
        (0..names.len())
            .filter_map(|start| run(&parts, &names[start..]).map(|end| start + end))
            .min()
    }
}

/// How many names from the start of `names` the shortest match of `parts` takes (more names
/// may follow), if it matches.
fn run(parts: &[&str], names: &[&str]) -> Option<usize> {
    match parts.split_first() {
        None => Some(0),
        Some((&"**", rest)) => (0..=names.len())
            .filter_map(|i| run(rest, &names[i..]).map(|end| i + end))
            .min(),
        Some((p, rest)) => {
            let (n, more) = names.split_first()?;
            if glob(p.as_bytes(), n.as_bytes()) {
                run(rest, more).map(|end| end + 1)
            } else {
                None
            }
        }
    }
}

/// Linear-time `*` and `?` matcher inside one name (no exponential backtracking).
fn glob(p: &[u8], n: &[u8]) -> bool {
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star_pi, mut star_ni) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ni = ni;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ni += 1;
            ni = star_ni;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Why Windows cannot hold a file at `path`, if it cannot.
pub fn windows_refuses(path: &str) -> Option<&'static str> {
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    for name in path.split('/') {
        if name
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
        {
            return Some("its name has a character Windows does not allow (< > : \" \\ | ? *)");
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Some("its name ends in a dot or a space, which Windows does not allow");
        }
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            return Some("its name is reserved on Windows (like CON, NUL or COM1)");
        }
    }
    None
}

/// Paths that a computer whose disk ignores capitals cannot hold beside another path: `Notes.txt`
/// next to `notes.txt`, or `Docs/a` next to `docs/b` (one folder there). The spelling already on
/// disk wins, then the first in name order; the others are returned with the path they clash with.
pub fn case_clashes<'a>(
    on_disk: impl IntoIterator<Item = &'a String>,
    others: impl IntoIterator<Item = &'a String>,
) -> HashMap<String, String> {
    let mut disk: Vec<&String> = on_disk.into_iter().collect();
    disk.sort();
    let seen: HashSet<&String> = disk.iter().copied().collect();
    let mut rest: Vec<&String> = others.into_iter().filter(|p| !seen.contains(p)).collect();
    rest.sort();
    rest.dedup();
    // Each folder and file, by its lower-case spelling, to the spelling that keeps it.
    let mut keep: HashMap<String, (String, String)> = HashMap::new();
    let mut out = HashMap::new();
    for path in disk.into_iter().chain(rest) {
        let mut prefix = String::new();
        for name in path.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            let (spelling, owner) = keep
                .entry(prefix.to_lowercase())
                .or_insert_with(|| (prefix.clone(), path.clone()));
            if *spelling != prefix {
                out.insert(path.clone(), owner.clone());
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn patterns() {
        let d = default_skip();
        assert!(matches(&d, "app/node_modules"));
        assert!(matches(&d, "app/node_modules/x/index.js"));
        assert!(transient("Kosha/Code/.git/index.lock"));
        assert!(transient(".git/refs/heads/main.lock"));
        assert!(transient("docs/~$report.docx"));
        assert!(!transient("Cargo.lock"));
        // Secrets sync like any other file now.
        assert!(!matches(&d, "web/.env"));
        assert!(!matches(&d, "keys/id_ed25519.pub"));
        assert!(matches(&d, "a/__pycache__/m.cpython-312.pyc"));
        assert!(!matches(&d, "Kosha/Code/.git/HEAD"));
        // A pattern starting with / matches from the top only.
        assert!(matches(&s(&["/a/models"]), "a/models/x.bin"));
        assert!(!matches(&s(&["/a/models"]), "b/a/models/x.bin"));
        assert!(matches(&s(&["/a/**/*.mkv"]), "a/x/y.mkv"));
        assert!(!matches(&s(&["/a/**/*.mkv"]), "b/a/y.mkv"));
        assert!(!matches(&d, "Kosha/Code/.git/objects/ab/cdef"));
        assert!(!matches(&d, "Cargo.lock"));
        assert!(!matches(&d, "app/package-lock.json"));
        assert!(!matches(&d, "notes/environment.md"));
        assert!(!matches(&d, "targets/a.txt"));
        assert!(matches(&s(&["docs/*.tmp"]), "x/docs/a.tmp"));
        assert!(!matches(&s(&["docs/*.tmp"]), "x/docs/sub/a.tmp"));
        assert!(matches(&s(&["a/**/b"]), "a/b"));
        assert!(matches(&s(&["a/**/b"]), "z/a/x/y/b/c"));
        assert!(!matches(&s(&[""]), "anything"));
    }

    #[test]
    fn windows_names() {
        assert!(windows_refuses("notes/a:b.txt").is_some());
        assert!(windows_refuses("CON").is_some());
        assert!(windows_refuses("x/nul.txt").is_some());
        assert!(windows_refuses("x/com1.log").is_some());
        assert!(windows_refuses("x/name.").is_some());
        assert!(windows_refuses("x/name /a").is_some());
        assert!(windows_refuses("x/what?.md").is_some());
        assert!(windows_refuses("x/console.txt").is_none());
        assert!(windows_refuses("x/.gitignore").is_none());
        assert!(windows_refuses("Kosha/Code/a b.txt").is_none());
    }

    #[test]
    fn clashes() {
        let disk = s(&["docs/a.txt", "Notes.txt"]);
        let index = s(&["Docs/b.txt", "notes.txt", "Notes.txt", "x/A", "x/a"]);
        let c = case_clashes(&disk, &index);
        assert_eq!(c.get("Docs/b.txt").map(String::as_str), Some("docs/a.txt"));
        assert_eq!(c.get("notes.txt").map(String::as_str), Some("Notes.txt"));
        assert_eq!(c.get("x/a").map(String::as_str), Some("x/A"));
        assert!(
            !c.contains_key("Notes.txt") && !c.contains_key("docs/a.txt") && !c.contains_key("x/A")
        );
        assert_eq!(c.len(), 3);
    }
}
