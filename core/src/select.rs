//! The checkbox screen's list: what is in a folder, by project and by kind, with what a project
//! needs to build ticked and what can be downloaded or made again unticked. Every part is backed
//! up either way; the ticks say what syncs to this computer. Plain rules, no AI.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::hub::FolderRow;

/// What a part of a project is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Files,
    Git,
    Secrets,
    Media,
    Models,
    Packages,
    Build,
    Tools,
    Cache,
    Images,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Files => "Code, notes and project files",
            Kind::Git => "Git history",
            Kind::Secrets => "Keys and secrets",
            Kind::Media => "Recordings and videos",
            Kind::Models => "AI models",
            Kind::Packages => "Downloaded packages",
            Kind::Build => "Build output",
            Kind::Tools => "Downloaded tools",
            Kind::Cache => "Caches and temporary files",
            Kind::Images => "Disk images",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Kind::Files => "Needed to build and work on the project.",
            Kind::Git => "The project's history, branches and commits.",
            Kind::Secrets => "Signing and API keys. Needed to release.",
            Kind::Media => "Large recordings. Not needed to build.",
            Kind::Models => "Can be downloaded again.",
            Kind::Packages => "Installed again by the project's package manager.",
            Kind::Build => "Made again when you build.",
            Kind::Tools => "Programs and kits you can download again.",
            Kind::Cache => "Made again when needed.",
            Kind::Images => "Large disk images, usually tied to one computer.",
        }
    }

    /// Ticked unless the person says otherwise: what a project needs to build.
    pub fn synced_by_default(self) -> bool {
        matches!(self, Kind::Files | Kind::Git | Kind::Secrets)
    }
}

/// One thing to tick: a folder, or files of one type in a project.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// As the skip list stores it: `/Project/models`, `/Project/**/*.mkv`.
    pub pattern: String,
    /// One file inside it, to read its tick from the folder's settings.
    pub sample: String,
    pub size: u64,
    pub files: u64,
    pub synced: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub kind: Kind,
    pub label: &'static str,
    pub reason: &'static str,
    pub size: u64,
    pub files: u64,
    /// Empty for the project's own files: they go with the project's tick.
    pub items: Vec<Item>,
    pub synced_by_default: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    /// The folder's top-level name, or empty for the files at the top.
    pub name: String,
    pub pattern: String,
    pub sample: String,
    pub size: u64,
    pub files: u64,
    pub synced: bool,
    pub groups: Vec<Group>,
}

const PACKAGES: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "site-packages",
    "__pycache__",
    ".gradle",
    ".dart_tool",
    ".pub-cache",
    "pub-cache",
    "cargo-home",
    ".cargo",
    "gopath",
    ".m2",
    "bower_components",
    "python_embeded",
    "vendor",
    "Pods",
];
const BUILD: &[&str] = &[
    "target",
    ".svelte-kit",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    ".angular",
];
const CACHE: &[&str] = &[
    "cache",
    ".cache",
    "caches",
    "scratch",
    "tmp",
    "temp",
    ".tmp",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".stversions",
    "gpucache",
];
const TOOLS: &[&str] = &[
    "_vendor",
    ".vendor",
    ".tools",
    "toolchain",
    "downloads",
    "_dl",
    "jdk",
];
const MODEL_DIRS: &[&str] = &["models", "checkpoints", "weights"];
const MODEL_EXT: &[&str] = &["safetensors", "gguf", "ckpt", "pth", "pt", "onnx", "bin"];
const MEDIA_EXT: &[&str] = &[
    "mkv", "mp4", "mov", "webm", "avi", "flac", "wav", "m4a", "mp3", "opus",
];
const MEDIA_DIRS: &[&str] = &["recordings", "replays", "clips", "captures", "videos"];
const IMAGE_EXT: &[&str] = &["vhdx", "vhd", "vmdk", "qcow2", "vdi", "img", "iso"];
const SECRET_DIRS: &[&str] = &["_secrets", ".secrets", "secrets", ".signing"];
/// Folders whose own build output sits beside them as `build`, `out`, `dist`, `bin` or `obj`.
const BUILD_MARKERS: &[&str] = &[
    "pubspec.yaml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "package.json",
    "setup.py",
    "pyproject.toml",
    "meson.build",
    "Cargo.toml",
];
/// Files under this size are left with the project's own files, whatever their type.
const BIG_MEDIA: u64 = 20 << 20;
const BIG_IMAGE: u64 = 100 << 20;
const BIG_MODEL_BIN: u64 = 50 << 20;
/// The name of the made-up file a project's own tick is read from.
const PROBE: &str = ".kosha-project";

fn ext(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".env"
        || n.starts_with(".env.")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || matches!(
            ext(&n).as_str(),
            "pem" | "key" | "keystore" | "jks" | "p12" | "pfx"
        )
}

/// Facts about the whole folder the rules look at: which folders hold build markers, a .NET
/// project, a model file, or a Flutter or Go kit.
struct Context {
    dirs_with: HashMap<&'static str, HashSet<String>>,
    dotnet: HashSet<String>,
    holds_model: HashSet<String>,
    sdk: HashSet<String>,
    /// Folders holding a CACHEDIR.TAG.
    tagged: HashSet<String>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

impl Context {
    fn new(entries: &[(String, u64)]) -> Context {
        let mut c = Context {
            dirs_with: HashMap::new(),
            dotnet: HashSet::new(),
            holds_model: HashSet::new(),
            sdk: HashSet::new(),
            tagged: HashSet::new(),
        };
        for (path, size) in entries {
            let name = path.rsplit('/').next().unwrap_or("");
            let dir = parent(path);
            if let Some(m) = BUILD_MARKERS.iter().find(|m| **m == name) {
                c.dirs_with.entry(m).or_default().insert(dir.to_string());
            }
            // The standard mark of a folder of made-again files (cargo's target has one).
            if name == "CACHEDIR.TAG" {
                c.tagged.insert(dir.to_string());
            }
            if name.ends_with(".csproj") || name.ends_with(".sln") {
                c.dotnet.insert(dir.to_string());
            }
            // A kit: flutter/bin/flutter(.bat), go/bin/go(.exe).
            for kit in ["flutter", "go"] {
                let stem = name.split('.').next().unwrap_or("");
                let bin = format!("{kit}/bin");
                if stem == kit && (dir == bin || dir.ends_with(&format!("/{bin}"))) {
                    c.sdk.insert(parent(dir).to_string());
                }
            }
            let e = ext(name);
            // A `.bin` counts as a model only when it is big: games and tools use the name too.
            if MODEL_EXT.contains(&e.as_str()) && (e != "bin" || *size >= BIG_MODEL_BIN) {
                // Every folder above a model file holds a model.
                let mut d = dir;
                loop {
                    if !c.holds_model.insert(d.to_string()) || d.is_empty() {
                        break;
                    }
                    d = parent(d);
                }
            }
        }
        c
    }

    fn has_marker(&self, dir: &str) -> bool {
        self.dirs_with.values().any(|s| s.contains(dir))
    }

    /// The kind of the folder at `dir` (named `name`), if it decides for all that is inside.
    fn dir_kind(&self, dir: &str, name: &str) -> Option<Kind> {
        let lower = name.to_ascii_lowercase();
        let up = parent(dir);
        let n = lower.as_str();
        if name == ".git" {
            return Some(Kind::Git);
        }
        if SECRET_DIRS.contains(&n) {
            return Some(Kind::Secrets);
        }
        if PACKAGES.contains(&name) || PACKAGES.contains(&n) {
            return Some(Kind::Packages);
        }
        if self.sdk.contains(dir) || TOOLS.contains(&n) || n.ends_with("_portable") {
            return Some(Kind::Tools);
        }
        if self.tagged.contains(dir) {
            return Some(if name == "target" || n == "build" {
                Kind::Build
            } else {
                Kind::Cache
            });
        }
        if BUILD.contains(&name) && (name != "target" || self.dirs_with_has("Cargo.toml", up)) {
            return Some(Kind::Build);
        }
        if matches!(n, "build" | "out" | "dist") && self.has_marker(up)
            || matches!(n, "bin" | "obj") && self.dotnet.contains(up)
            || n.starts_with("cmake-build-")
        {
            return Some(Kind::Build);
        }
        if CACHE.contains(&n) {
            return Some(Kind::Cache);
        }
        if MODEL_DIRS.contains(&n) && self.holds_model.contains(dir) {
            return Some(Kind::Models);
        }
        if MEDIA_DIRS.contains(&n) || n.ends_with(" recordings") || n.ends_with(" clips") {
            return Some(Kind::Media);
        }
        None
    }

    fn dirs_with_has(&self, marker: &str, dir: &str) -> bool {
        self.dirs_with.get(marker).is_some_and(|s| s.contains(dir))
    }
}

/// The kind of one file, and the item it belongs to (pattern, from the top of the folder).
fn classify_one(c: &Context, path: &str, size: u64) -> (Kind, Option<String>) {
    let names: Vec<&str> = path.split('/').collect();
    let mut dir = String::new();
    for name in &names[..names.len() - 1] {
        if !dir.is_empty() {
            dir.push('/');
        }
        dir.push_str(name);
        if let Some(k) = c.dir_kind(&dir, name) {
            return (k, Some(format!("/{dir}")));
        }
    }
    let name = names[names.len() - 1];
    let e = ext(name);
    let project = names[0];
    let top = names.len() == 1;
    if is_secret_name(name) {
        return (Kind::Secrets, Some(format!("/{path}")));
    }
    if IMAGE_EXT.contains(&e.as_str()) && size >= BIG_IMAGE {
        return (Kind::Images, Some(format!("/{path}")));
    }
    if !top && MODEL_EXT.contains(&e.as_str()) && e != "bin" {
        return (Kind::Models, Some(format!("/{project}/**/*.{e}")));
    }
    if !top && MEDIA_EXT.contains(&e.as_str()) && size >= BIG_MEDIA {
        return (Kind::Media, Some(format!("/{}/*.{e}", parent(path))));
    }
    if matches!(e.as_str(), "pdb" | "ilk") {
        return (Kind::Build, Some(format!("*.{e}")));
    }
    (Kind::Files, None)
}

/// Sort the folder's files (path and size) into projects, kinds and items, ticked as `folder`
/// says (or as recommended when `folder` is `None`).
pub fn classify(entries: &[(String, u64)], folder: Option<&FolderRow>) -> Vec<Project> {
    let c = Context::new(entries);
    /// Bytes, files and one path inside, per item pattern.
    type Items = BTreeMap<String, (u64, u64, String)>;
    #[derive(Default)]
    struct Acc {
        size: u64,
        files: u64,
        groups: BTreeMap<Kind, (u64, u64, Items)>,
    }
    let mut projects: BTreeMap<String, Acc> = BTreeMap::new();
    for (path, size) in entries {
        if crate::skip::transient(path) {
            continue;
        }
        let name = if path.contains('/') {
            path.split('/').next().unwrap_or("").to_string()
        } else {
            String::new()
        };
        let p = projects.entry(name).or_default();
        p.size += size;
        p.files += 1;
        let (kind, item) = classify_one(&c, path, *size);
        let g = p.groups.entry(kind).or_default();
        g.0 += size;
        g.1 += 1;
        if let Some(item) = item {
            let i = g.2.entry(item).or_insert((0, 0, path.clone()));
            i.0 += size;
            i.1 += 1;
        }
    }
    let synced = |sample: &str, kind: Kind| match folder {
        Some(f) => f.synced_here(sample),
        None => kind.synced_by_default(),
    };
    let mut out: Vec<Project> = projects
        .into_iter()
        .map(|(name, p)| {
            let (pattern, sample) = if name.is_empty() {
                (String::new(), String::new())
            } else {
                // A made-up path inside the project: its own tick, not any part's.
                (format!("/{name}"), format!("{name}/{PROBE}"))
            };
            let groups = p
                .groups
                .into_iter()
                .map(|(kind, (size, files, items))| {
                    let mut items: Vec<Item> = items
                        .into_iter()
                        .map(|(pattern, (size, files, sample))| Item {
                            synced: synced(&sample, kind),
                            pattern,
                            sample,
                            size,
                            files,
                        })
                        .collect();
                    items.sort_by_key(|i| std::cmp::Reverse(i.size));
                    Group {
                        kind,
                        label: kind.label(),
                        reason: kind.reason(),
                        size,
                        files,
                        items,
                        synced_by_default: kind.synced_by_default(),
                    }
                })
                .collect();
            Project {
                synced: match folder {
                    Some(f) => name.is_empty() || f.synced_here(&sample),
                    None => true,
                },
                name,
                pattern,
                sample,
                size: p.size,
                files: p.files,
                groups,
            }
        })
        .collect();
    out.sort_by_key(|p| std::cmp::Reverse(p.size));
    out
}

/// Read the ticks again from `folder`, after a change.
pub fn refresh(projects: &mut [Project], folder: &FolderRow) {
    for p in projects {
        p.synced = p.name.is_empty() || folder.synced_here(&p.sample);
        for g in &mut p.groups {
            for i in &mut g.items {
                i.synced = folder.synced_here(&i.sample);
            }
        }
    }
}

/// What the screen sums up: all of it (bytes, files), and what syncs to this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub bytes: u64,
    pub files: u64,
    pub synced_bytes: u64,
    pub synced_files: u64,
}

pub fn totals(projects: &[Project]) -> Totals {
    let mut t = Totals::default();
    for p in projects {
        t.bytes += p.size;
        t.files += p.files;
        if !p.synced {
            continue;
        }
        for g in &p.groups {
            if g.items.is_empty() {
                t.synced_bytes += g.size;
                t.synced_files += g.files;
            }
            for i in g.items.iter().filter(|i| i.synced) {
                t.synced_bytes += i.size;
                t.synced_files += i.files;
            }
        }
    }
    t
}

/// Every file of a folder with its size: those in `dir` on this computer, and those other
/// devices have put in Kosha under `root`. `progress` is told the count now and then, and
/// stops the count when it returns false.
pub fn entries(
    k: &crate::engine::Kosha,
    dir: &std::path::Path,
    root: &str,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> crate::Result<Vec<(String, u64)>> {
    let mut out: HashMap<String, u64> = HashMap::new();
    let (mut files, mut bytes) = (0u64, 0u64);
    if dir.is_dir() {
        let walk = walkdir::WalkDir::new(dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| e.depth() != 1 || e.file_name() != crate::engine::TRASH);
        for e in walk.filter_map(|e| e.ok()) {
            if !e.file_type().is_file() {
                continue;
            }
            let Ok(rel) = e.path().strip_prefix(dir) else {
                continue;
            };
            let Some(rel) = rel.to_str() else { continue };
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            out.insert(rel.replace('\\', "/"), size);
            files += 1;
            bytes += size;
            if files.is_multiple_of(5000) && !progress(files, bytes) {
                return Err(crate::Error::Stopped);
            }
        }
    }
    // Files only other devices have so far (the index is as of the last sync with Brahma).
    if !root.is_empty() {
        for r in k.hub.files()?.into_values() {
            if r.root == root && r.deleted.is_none() {
                out.entry(r.path).or_insert(r.size);
            }
        }
    }
    progress(files, bytes);
    Ok(out.into_iter().collect())
}

/// The skip list for a new folder: the default patterns, and every part the screen found that
/// is not synced by default and that those patterns do not already cover.
pub fn recommended_skip(projects: &[Project]) -> Vec<String> {
    let mut skip = crate::skip::default_skip();
    for p in projects {
        for g in p.groups.iter().filter(|g| !g.synced_by_default) {
            for i in &g.items {
                if !crate::skip::matches(&skip, &i.sample) {
                    skip.push(i.pattern.clone());
                }
            }
        }
    }
    skip
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(v: &[(&str, u64)]) -> Vec<(String, u64)> {
        v.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    fn group<'a>(p: &'a [Project], project: &str, kind: Kind) -> &'a Group {
        p.iter()
            .find(|x| x.name == project)
            .and_then(|x| x.groups.iter().find(|g| g.kind == kind))
            .unwrap_or_else(|| panic!("{project}: no {kind:?}"))
    }

    #[test]
    fn sorts_a_work_folder() {
        let mb = 1 << 20;
        let files = e(&[
            ("Kosha/Code/Cargo.toml", 1),
            ("Kosha/Code/src/main.rs", 10),
            ("Kosha/Code/target/debug/kosha.exe", 30 * mb),
            ("Kosha/Code/.git/HEAD", 1),
            ("Kosha/Code/.git/index.lock", 1),
            ("Kosha/Code/app/package.json", 1),
            ("Kosha/Code/app/node_modules/x/index.js", 5),
            ("Kosha/Code/app/build/out.js", 5),
            ("Kosha/Code/src/models/user.rs", 3),
            ("Kosha/target/CACHEDIR.TAG", 1),
            ("Kosha/target/release/kosha.exe", 9 * mb),
            ("Pak/models/vae/w.safetensors", 900 * mb),
            ("Pak/run/m.gguf", 400 * mb),
            ("Pak/outputs/a.png", 2 * mb),
            ("Pak/ComfyUI_windows_portable/x.py", 1),
            ("Ujw/Replays/r.mkv", 900 * mb),
            ("Ujw/docs/demo.mp4", 30 * mb),
            ("Ujw/assets/click.wav", 1000),
            ("Ujw/.wsl/arch/ext4.vhdx", 4000 * mb),
            ("Ujw/scratch/t.bin", 7),
            ("Art/Test/flutter/bin/flutter.bat", 1),
            ("Art/Test/flutter/packages/a.dart", 1),
            ("_Secrets/API keys/openai.txt", 1),
            ("_Vendor/qt/bin/qt.dll", mb),
            ("Web/.env", 1),
            ("README.md", 1),
        ]);
        let p = classify(&files, None);
        assert_eq!(p[0].name, "Ujw", "biggest first");
        let k = |proj, kind| group(&p, proj, kind);
        assert_eq!(
            k("Kosha", Kind::Build).items[0].pattern,
            "/Kosha/Code/target"
        );
        assert!(
            k("Kosha", Kind::Build)
                .items
                .iter()
                .any(|i| i.pattern == "/Kosha/Code/app/build")
        );
        assert_eq!(k("Kosha", Kind::Packages).files, 1);
        // A target folder away from its Cargo.toml, known by its CACHEDIR.TAG.
        assert!(
            k("Kosha", Kind::Build)
                .items
                .iter()
                .any(|i| i.pattern == "/Kosha/target")
        );
        assert_eq!(k("Kosha", Kind::Git).files, 1, "the git lock is never sent");
        // Source in a folder called models stays with the code.
        assert_eq!(k("Kosha", Kind::Files).files, 4);
        assert_eq!(k("Pak", Kind::Models).size, 1300 * mb);
        assert!(
            k("Pak", Kind::Models)
                .items
                .iter()
                .any(|i| i.pattern == "/Pak/models")
        );
        assert!(
            k("Pak", Kind::Models)
                .items
                .iter()
                .any(|i| i.pattern == "/Pak/**/*.gguf")
        );
        assert_eq!(k("Pak", Kind::Tools).files, 1);
        assert_eq!(k("Ujw", Kind::Media).files, 2);
        assert_eq!(k("Ujw", Kind::Images).files, 1);
        assert_eq!(k("Ujw", Kind::Cache).files, 1);
        assert_eq!(
            k("Ujw", Kind::Files).files,
            1,
            "a small sound stays with the project"
        );
        assert_eq!(k("Art", Kind::Tools).files, 2);
        assert_eq!(k("_Secrets", Kind::Secrets).files, 1);
        assert_eq!(k("Web", Kind::Secrets).files, 1);
        assert_eq!(k("_Vendor", Kind::Tools).files, 1);
        assert_eq!(k("", Kind::Files).files, 1);

        // Recommended: what a project needs to build syncs; the rest is backed up only.
        let mut folder = FolderRow {
            skip: recommended_skip(&p),
            ..Default::default()
        };
        for (path, on) in [
            ("Kosha/Code/src/main.rs", true),
            ("Kosha/Code/.git/HEAD", true),
            ("Web/.env", true),
            ("_Secrets/API keys/openai.txt", true),
            ("Kosha/Code/target/debug/kosha.exe", false),
            ("Kosha/Code/app/build/out.js", false),
            ("Pak/models/vae/w.safetensors", false),
            ("Pak/run/m.gguf", false),
            ("Pak/outputs/a.png", true),
            ("Ujw/Replays/r.mkv", false),
            ("Ujw/docs/demo.mp4", false),
            ("Ujw/assets/click.wav", true),
            ("Ujw/.wsl/arch/ext4.vhdx", false),
            ("Art/Test/flutter/packages/a.dart", false),
        ] {
            assert_eq!(folder.synced_here(path), on, "{path}");
        }
        // The screen reads the ticks back from the folder.
        let again = classify(&files, Some(&folder));
        let models = group(&again, "Pak", Kind::Models);
        assert!(models.items.iter().all(|i| !i.synced));
        assert!(
            group(&again, "Kosha", Kind::Git)
                .items
                .iter()
                .all(|i| i.synced)
        );
        folder.set_synced("/Pak/models", "Pak/models/vae/w.safetensors", true);
        assert!(folder.synced_here("Pak/models/vae/w.safetensors"));
        let kosha = again.iter().find(|x| x.name == "Kosha").unwrap();
        assert!(kosha.synced);
        folder.set_synced(&kosha.pattern, &kosha.sample, false);
        assert!(!folder.synced_here("Kosha/Code/src/main.rs"));
        let mut again = classify(&files, Some(&folder));
        assert!(!again.iter().find(|x| x.name == "Kosha").unwrap().synced);
        let t = totals(&again);
        assert_eq!(t.files, files.len() as u64 - 1, "all but the git lock");
        assert!(t.synced_bytes < t.bytes);
        // Ticks read again after a change.
        folder.set_synced("/Kosha", &format!("Kosha/{PROBE}"), true);
        refresh(&mut again, &folder);
        assert!(again.iter().find(|x| x.name == "Kosha").unwrap().synced);
        assert!(totals(&again).synced_bytes > t.synced_bytes);
    }
}
