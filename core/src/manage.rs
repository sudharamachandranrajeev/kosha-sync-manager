//! What the app shows and does around a folder: conflict copies to settle, the folder's
//! trash to restore from, and this device's activity log.
//!
//! None of it deletes anything. Settling a conflict moves the version not kept into the
//! folder's `.kosha-trash`, the same as a sync would.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::engine::{Kosha, TRASH, rel_path, remove_empty_parents, safe_join, to_trash};
use crate::local::{Activity, Local};
use crate::{Error, Result, now_secs};

const MARK: &str = ".kosha-conflict-";

/// A conflict copy beside the file it clashed with.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Conflict {
    /// The file, relative to the folder.
    pub path: String,
    /// The other device's version, relative to the folder.
    pub copy: String,
    /// The start of the other device's id.
    pub device: String,
    /// When the copy was made (seconds since 1970).
    pub at: u64,
}

/// What to keep when settling a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// This device's version; the other goes to the trash.
    Mine,
    /// The other version takes the file's place; this device's goes to the trash.
    Theirs,
    /// Both, the other under a plain name of its own.
    Both,
}

/// A file in a folder's `.kosha-trash`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Trashed {
    /// The trash folder it is in, named for when it went there (`YYYY-MM-DD HH.MM.SS`, UTC).
    pub when: String,
    /// Where it was, relative to the folder.
    pub path: String,
    pub size: u64,
}

/// `name.kosha-conflict-<device>-<secs>.ext` back to (`name.ext`, device, secs).
fn parse_copy(name: &str) -> Option<(String, String, u64)> {
    let (stem, rest) = name.split_once(MARK)?;
    let (device, rest) = rest.split_once('-')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let at = rest[..digits].parse().ok()?;
    let ext = &rest[digits..];
    if !(ext.is_empty() || ext.starts_with('.')) {
        return None;
    }
    Some((format!("{stem}{ext}"), device.to_string(), at))
}

/// Every conflict copy in folder `dir`, oldest first.
pub fn conflicts(dir: &Path) -> Vec<Conflict> {
    let mut out: Vec<Conflict> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|e| !(e.depth() == 1 && e.file_name() == TRASH))
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let copy = rel_path(dir, e.path())?;
            let (name, device, at) = parse_copy(e.file_name().to_str()?)?;
            let path = match copy.rsplit_once('/') {
                Some((parent, _)) => format!("{parent}/{name}"),
                None => name,
            };
            Some(Conflict {
                path,
                copy,
                device,
                at,
            })
        })
        .collect();
    out.sort_by(|a, b| (a.at, &a.copy).cmp(&(b.at, &b.copy)));
    out
}

/// A name beside `path` that is free: `name (2).ext`, `name (3).ext`, …
fn free_name(path: &Path, label: &str) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    (1..)
        .map(|n| {
            let tail = if n == 1 {
                String::new()
            } else {
                format!(" {n}")
            };
            path.with_file_name(format!("{stem} ({label}{tail}){ext}"))
        })
        .find(|p| p.symlink_metadata().is_err())
        .expect("some name is free")
}

/// Settle one conflict in folder `dir`. The next sync sends the result.
pub fn resolve(dir: &Path, c: &Conflict, keep: Keep) -> Result<()> {
    let (Some(file), Some(copy)) = (safe_join(dir, &c.path), safe_join(dir, &c.copy)) else {
        return Err(Error::Message(
            "that is not a path inside the folder".into(),
        ));
    };
    if !copy.is_file() {
        return Err(Error::Message(format!("{} is no longer there", c.copy)));
    }
    let now = now_secs();
    match keep {
        Keep::Mine => to_trash(dir, &c.copy, now)?,
        Keep::Theirs => {
            if file.symlink_metadata().is_ok() {
                to_trash(dir, &c.path, now)?;
            }
            std::fs::rename(&copy, &file)?;
        }
        Keep::Both => std::fs::rename(&copy, free_name(&file, &format!("from {}", c.device)))?,
    }
    Ok(())
}

/// Everything in folder `dir`'s trash, newest first.
pub fn trash(dir: &Path) -> Vec<Trashed> {
    let base = dir.join(TRASH);
    let Ok(stamps) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in stamps.filter_map(|e| e.ok()) {
        let Some(when) = s.file_name().to_str().map(str::to_string) else {
            continue;
        };
        for e in walkdir::WalkDir::new(s.path())
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if e.file_type().is_file()
                && let Some(path) = rel_path(&s.path(), e.path())
            {
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(Trashed {
                    when: when.clone(),
                    path,
                    size,
                });
            }
        }
    }
    out.sort_by(|a, b| (&b.when, &a.path).cmp(&(&a.when, &b.path)));
    out
}

/// Put a file from the trash back where it was, or at `to` (relative to the folder). Nothing
/// is overwritten: if the place is taken, the restored file gets a name of its own beside it.
/// Returns where it went, relative to the folder.
pub fn untrash(dir: &Path, t: &Trashed, to: Option<&str>) -> Result<String> {
    let from = safe_join(&dir.join(TRASH).join(&t.when), &t.path)
        .filter(|_| !t.when.contains(['/', '\\']) && t.when != "..")
        .ok_or_else(|| Error::Message("that is not a file in the trash".into()))?;
    let want = to.unwrap_or(&t.path);
    let mut dest = safe_join(dir, want)
        .ok_or_else(|| Error::Message(format!("'{want}' is not inside the folder")))?;
    if want.split('/').next() == Some(TRASH) {
        return Err(Error::Message("cannot restore into the trash".into()));
    }
    if dest.symlink_metadata().is_ok() {
        dest = free_name(&dest, "restored");
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::rename(&from, &dest)?;
    remove_empty_parents(&dir.join(TRASH), &from);
    rel_path(dir, &dest)
        .ok_or_else(|| Error::Message("restored, under a name that is not UTF-8".into()))
}

impl Kosha {
    /// What syncs on this device did lately, newest first, for one folder or all.
    pub fn activity(&self, root: Option<&str>, limit: u32) -> Result<Vec<Activity>> {
        Local::open(self.home())?.activity(root, limit)
    }

    /// When folder `root` last finished a sync on this device (seconds since 1970).
    pub fn last_synced(&self, root: &str) -> Result<Option<u64>> {
        Ok(Local::open(self.home())?
            .get(&format!("synced:{root}"))?
            .and_then(|v| v.parse().ok()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn names_parse() {
        assert_eq!(
            parse_copy("plan.kosha-conflict-ab12cd-1700000000.txt"),
            Some(("plan.txt".into(), "ab12cd".into(), 1_700_000_000))
        );
        assert_eq!(
            parse_copy("Makefile.kosha-conflict-x1-5"),
            Some(("Makefile".into(), "x1".into(), 5))
        );
        assert_eq!(parse_copy("plan.txt"), None);
        assert_eq!(parse_copy("a.kosha-conflict-x-12abc"), None);
    }

    #[test]
    fn settle_conflicts_three_ways() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        for f in ["a", "b", "c"] {
            write(dir, &format!("docs/{f}.txt"), &format!("mine {f}"));
            write(
                dir,
                &format!("docs/{f}.kosha-conflict-dev1-100.txt"),
                &format!("theirs {f}"),
            );
        }
        write(
            dir,
            ".kosha-trash/old/docs/x.kosha-conflict-dev1-1.txt",
            "ignored",
        );
        let cs = conflicts(dir);
        assert_eq!(cs.len(), 3, "{cs:?}");
        assert_eq!(cs[0].path, "docs/a.txt");

        resolve(dir, &cs[0], Keep::Mine).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("docs/a.txt")).unwrap(),
            "mine a"
        );
        resolve(dir, &cs[1], Keep::Theirs).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("docs/b.txt")).unwrap(),
            "theirs b"
        );
        resolve(dir, &cs[2], Keep::Both).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("docs/c (from dev1).txt")).unwrap(),
            "theirs c"
        );
        assert!(conflicts(dir).is_empty());

        // Nothing was deleted: what was not kept is in the trash, and can come back.
        let t = trash(dir);
        let mut bodies: Vec<String> = t
            .iter()
            .map(|t| std::fs::read_to_string(dir.join(TRASH).join(&t.when).join(&t.path)).unwrap())
            .collect();
        bodies.sort();
        assert_eq!(bodies, ["ignored", "mine b", "theirs a"]);
        let mine_b = t.iter().find(|t| t.path == "docs/b.txt").unwrap();
        assert_eq!(untrash(dir, mine_b, None).unwrap(), "docs/b (restored).txt");
        assert_eq!(
            std::fs::read_to_string(dir.join("docs/b (restored).txt")).unwrap(),
            "mine b"
        );
        assert_eq!(trash(dir).len(), 2);
    }

    #[test]
    fn untrash_stays_inside() {
        let d = tempfile::tempdir().unwrap();
        let t = Trashed {
            when: "..".into(),
            path: "x".into(),
            size: 0,
        };
        assert!(untrash(d.path(), &t, None).is_err());
        write(d.path(), ".kosha-trash/s/x", "x");
        let t = Trashed {
            when: "s".into(),
            path: "x".into(),
            size: 1,
        };
        assert!(untrash(d.path(), &t, Some("../out")).is_err());
        assert!(untrash(d.path(), &t, Some(".kosha-trash/y")).is_err());
        assert_eq!(untrash(d.path(), &t, Some("back/x")).unwrap(), "back/x");
    }
}
