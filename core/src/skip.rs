//! What a folder leaves out by pattern ("every node_modules, wherever it is"), and which names
//! this computer cannot hold (Windows refuses `a:b.txt`, `CON`, a name ending in a dot, and two
//! names that differ only in capitals).

use std::collections::{HashMap, HashSet};

/// Left out of a new folder unless the person changes the list: things each computer makes for
/// itself (build output, downloaded packages, system clutter), files that only exist while a
/// program runs, and secrets.
pub const DEFAULT_SKIP: &[&str] = &[
    // Build output and downloaded packages: each computer makes its own.
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    "*.pyc",
    ".gradle",
    // System clutter.
    "Thumbs.db",
    "desktop.ini",
    ".DS_Store",
    // Files that only exist while a program runs. A git lock copied to another computer would
    // stop git there ("Another git process seems to be running").
    ".git/**/*.lock",
    "~$*",
    "*.swp",
    // Secrets: sync one on purpose with a rule on its path.
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_rsa*",
    "id_ed25519*",
    "*.keystore",
    "*.jks",
];

/// The default list, as stored in a folder.
pub fn default_skip() -> Vec<String> {
    DEFAULT_SKIP.iter().map(|s| s.to_string()).collect()
}

/// Whether `path` (`/`-separated, inside the folder) falls under one of `patterns`.
///
/// A pattern without `/` matches any one name in the path, so `node_modules` covers every
/// `node_modules` folder and all that is inside it. A pattern with `/` matches names in a row
/// anywhere in the path; `**` stands for any number of folders. `*` and `?` work inside a name.
pub fn matches(patterns: &[String], path: &str) -> bool {
    let names: Vec<&str> = path.split('/').filter(|n| !n.is_empty()).collect();
    patterns.iter().any(|p| {
        let parts: Vec<&str> = p.split('/').filter(|n| !n.is_empty()).collect();
        // A match may end before the last name: then the rest is inside a skipped folder.
        !parts.is_empty() && (0..names.len()).any(|start| run(&parts, &names[start..]))
    })
}

/// Whether `parts` matches names from the start of `names` (more names may follow).
fn run(parts: &[&str], names: &[&str]) -> bool {
    match parts.split_first() {
        None => true,
        Some((&"**", rest)) => (0..=names.len()).any(|i| run(rest, &names[i..])),
        Some((p, rest)) => names
            .split_first()
            .is_some_and(|(n, more)| glob(p.as_bytes(), n.as_bytes()) && run(rest, more)),
    }
}

/// `*` and `?` inside one name.
fn glob(p: &[u8], n: &[u8]) -> bool {
    match (p.first(), n.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&p[1..], n) || (!n.is_empty() && glob(p, &n[1..])),
        (Some(b'?'), Some(_)) => glob(&p[1..], &n[1..]),
        (Some(a), Some(b)) if a == b => glob(&p[1..], &n[1..]),
        _ => false,
    }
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
        assert!(matches(&d, "Kosha/Code/.git/index.lock"));
        assert!(matches(&d, ".git/refs/heads/main.lock"));
        assert!(matches(&d, "web/.env"));
        assert!(matches(&d, "web/.env.local"));
        assert!(matches(&d, "keys/id_ed25519.pub"));
        assert!(matches(&d, "a/__pycache__/m.cpython-312.pyc"));
        assert!(!matches(&d, "Kosha/Code/.git/HEAD"));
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
