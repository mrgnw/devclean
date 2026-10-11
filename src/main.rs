use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use bytesize::ByteSize;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{prelude::*, widgets::*};

const TARGET_DIRS: &[&str] = &["node_modules", ".venv", ".git", "docker"];
const MIN_SIZE_MB: u64 = 50;

// Home-relative caches outside the scan root. cargo's own GC (`[cache]
// auto-clean-frequency`) is nightly-only, so build-dir grows unbounded on stable.
const GLOBAL_CACHES: &[&str] = &[
    ".cargo/build",
    ".cargo/registry/cache",
    ".cargo/registry/src",
    "Library/Caches/Mozilla.sccache",
];

// Only sccache and the Go build cache evict themselves. cargo, uv and pnpm all grow
// forever, so `--prune` gives them the LRU ceiling they don't ship with.
const STALE_DAYS: u64 = 14;

#[derive(Clone)]
struct DirInfo {
    path: PathBuf,
    rel_path: String,
    size: u64,
    dtype: String,
    protected: bool,
}

impl DirInfo {
    fn selectable(&self) -> bool {
        !self.protected || self.dtype == ".git"
    }

    fn action(&self) -> &'static str {
        if self.dtype == ".git" {
            "gc"
        } else if self.protected {
            "in use"
        } else {
            "rm"
        }
    }
}

// kagaya (ky) is being migrated to pitchfork; read both configs and union their roots
// until the migration finishes. Missing config files are fine — each is independent.
fn protected_roots() -> Vec<PathBuf> {
    let home = env::var("HOME").unwrap_or_default();
    let mut roots = Vec::new();
    if let Ok(text) = fs::read_to_string(PathBuf::from(&home).join(".config/kagaya/projects.toml"))
    {
        roots.extend(parse_roots(&text, &home));
    }
    if let Ok(text) = fs::read_to_string(PathBuf::from(&home).join(".config/pitchfork/config.toml"))
    {
        roots.extend(parse_pitchfork_roots(&text, &home));
    }
    // Global daemons often carry dir = "~" (their run cwd, not a project root) — never
    // let that become a protected root, since it would match everything under home.
    let home_path = PathBuf::from(&home);
    roots.retain(|p| p != &home_path);
    roots
}

fn expand_home(dir: &str, home: &str) -> PathBuf {
    match dir.strip_prefix("~/") {
        Some(rest) => PathBuf::from(home).join(rest),
        None if dir == "~" => PathBuf::from(home),
        None => PathBuf::from(dir),
    }
}

fn parse_roots(text: &str, home: &str) -> Vec<PathBuf> {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for value in table.values() {
        let dir = match value {
            toml::Value::String(s) => Some(s.as_str()),
            toml::Value::Table(t) => t.get("dir").and_then(|v| v.as_str()),
            _ => None,
        };
        let Some(dir) = dir else { continue };
        roots.push(expand_home(dir, home));
    }
    roots
}

// pitchfork's global config keys project roots under [namespaces.<name>].dir. Global
// daemons under [daemons.<name>] and [settings.*] are not project roots — skip both.
fn parse_pitchfork_roots(text: &str, home: &str) -> Vec<PathBuf> {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(toml::Value::Table(namespaces)) = table.get("namespaces") else {
        return Vec::new();
    };
    namespaces
        .values()
        .filter_map(|v| v.as_table())
        .filter_map(|t| t.get("dir").and_then(|v| v.as_str()))
        .map(|dir| expand_home(dir, home))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_drops_only_idle_build_dirs() {
        let root = env::temp_dir().join(format!("devclean-prune-{}", std::process::id()));
        let stale = root.join("aa");
        let active = root.join("bb");
        fs::create_dir_all(stale.join("debug")).unwrap();
        fs::create_dir_all(active.join("debug")).unwrap();
        fs::write(stale.join("debug/lib.rlib"), vec![0u8; 4096]).unwrap();
        fs::write(active.join("debug/lib.rlib"), vec![0u8; 4096]).unwrap();

        // Both dirs were just written, so nothing is idle yet at any positive threshold.
        let p = prune_stale_build_dirs(&root, &HashSet::new(), 1);
        assert_eq!((p.freed, p.gone, p.idle), (0, 0, 0));
        assert!(stale.is_dir() && active.is_dir());

        // A zero-day threshold makes everything idle — proves removal actually fires.
        let p = prune_stale_build_dirs(&root, &HashSet::new(), 0);
        assert_eq!((p.gone, p.idle), (0, 2));
        assert!(
            p.freed >= 8192,
            "expected both trees counted, got {}",
            p.freed
        );
        assert!(!stale.exists() && !active.exists());

        fs::remove_dir_all(&root).ok();
    }

    fn fake_build_dir(root: &Path, key: &str) -> PathBuf {
        let dir = root.join(key);
        fs::create_dir_all(dir.join("release")).unwrap();
        fs::write(
            dir.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(dir.join("release/lib.rlib"), vec![0u8; 4096]).unwrap();
        dir
    }

    #[test]
    fn workspace_hash_matches_cargo() {
        // cargo 1.97's `{workspace-path-hash}` for this manifest path (observed on disk).
        assert_eq!(
            workspace_hash(Path::new("/Users/m/dev/enframe/src-tauri/Cargo.toml")),
            "bf/0ba95789b4d32f"
        );
    }

    #[test]
    fn prune_drops_build_dirs_without_a_live_manifest() {
        let home = env::temp_dir().join(format!("devclean-gone-{}", std::process::id()));
        let root = home.join("cache/cargo-build");
        let ws = home.join("dev/live");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"live\"\n").unwrap();
        let key = workspace_hash(&ws.join("Cargo.toml"));

        let live_dir = fake_build_dir(&root, &key);
        let gone_dir = fake_build_dir(&root, "ab/00000000000000");
        let named = fake_build_dir(&root, "shared");

        let live = live_workspace_hashes(&home, &[]);
        assert!(live.contains(&key));
        assert_eq!(workspace_build_dirs(&root).len(), 3);
        assert_eq!(build_dir_key(&root, &named), None);

        let p = prune_stale_build_dirs(&root, &live, 1000);
        assert_eq!((p.gone, p.idle), (1, 0));
        assert!(!gone_dir.exists() && live_dir.exists() && named.exists());

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn sweep_removes_only_old_regenerable_files() {
        let dir = env::temp_dir().join(format!("devclean-artifacts-{}", std::process::id()));
        let deps = dir.join("release/deps");
        fs::create_dir_all(&deps).unwrap();
        fs::create_dir_all(dir.join("release/build/x-1/out")).unwrap();
        fs::write(deps.join("old.rlib"), vec![0u8; 1000]).unwrap();
        fs::write(deps.join("new.rlib"), vec![0u8; 1000]).unwrap();
        fs::write(dir.join("release/build/x-1/out/gen.rs"), b"x").unwrap();
        fs::write(dir.join("release/app"), b"final binary").unwrap();
        let old = SystemTime::now() - Duration::from_secs(40 * 86_400);
        for f in [
            deps.join("old.rlib"),
            dir.join("release/build/x-1/out/gen.rs"),
            dir.join("release/app"),
        ] {
            fs::File::open(&f).unwrap().set_modified(old).unwrap();
        }

        let freed = sweep_old_artifacts(&dir, 30);
        assert_eq!(freed, 1001);
        assert!(!deps.join("old.rlib").exists());
        assert!(deps.join("new.rlib").exists());
        assert!(
            !dir.join("release/build/x-1").exists(),
            "emptied unit dir is removed"
        );
        assert!(
            dir.join("release/app").exists(),
            "only the listed subdirs are swept"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn configured_build_root_reads_cargo_config() {
        let home = env::temp_dir().join(format!("devclean-cfg-{}", std::process::id()));
        fs::create_dir_all(home.join(".cargo")).unwrap();
        assert_eq!(configured_build_root(&home), home.join(".cargo/build"));

        fs::write(
            home.join(".cargo/config.toml"),
            "[build]\nbuild-dir = \"/Volumes/wd/cache/cargo-build/{workspace-path-hash}\"\n",
        )
        .unwrap();
        assert_eq!(
            configured_build_root(&home),
            PathBuf::from("/Volumes/wd/cache/cargo-build")
        );

        fs::write(
            home.join(".cargo/config.toml"),
            "[build]\nbuild-dir = \"{cargo-cache-home}/build/{workspace-path-hash}\"\n",
        )
        .unwrap();
        assert_eq!(configured_build_root(&home), home.join(".cargo/build"));

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn newest_mtime_sees_child_writes() {
        let root = env::temp_dir().join(format!("devclean-mtime-{}", std::process::id()));
        fs::create_dir_all(root.join("debug")).unwrap();
        let dir_only = fs::metadata(&root).unwrap().modified().unwrap();
        fs::write(root.join("debug/fresh"), b"x").unwrap();
        assert!(newest_mtime(&root) >= dir_only);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn global_caches_are_home_relative_and_deletable() {
        for rel in GLOBAL_CACHES {
            assert!(!rel.starts_with('/'), "{rel} must be home-relative");
        }

        let (tx, rx) = mpsc::channel();
        scan_global_caches(&tx);
        drop(tx);

        let home = PathBuf::from(env::var("HOME").unwrap_or_default());
        let build_root = configured_build_root(&home);
        for msg in rx {
            let ScanMsg::Found(dir) = msg else { continue };
            assert_eq!(dir.dtype, "cache");
            assert_eq!(dir.action(), "rm");
            assert!(dir.selectable());
            assert!(dir.path.starts_with(&home) || dir.path == build_root);
            assert!(dir.size >= MIN_SIZE_MB * 1024 * 1024);
        }
    }

    #[test]
    fn parse_roots_covers_kagaya_forms() {
        let config = r#"
drover = "/Users/m/dev/drover"
speed = "~/dev/tailnet-speedtest"
# gone = "/Users/m/dev/gone"

[markito]
dir = "/Users/m/dev/markito"
autostart = true

[meridian]
run = "/Users/m/Library/pnpm/meridian"
autostart = true
"#;
        let roots = parse_roots(config, "/Users/m");
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/Users/m/dev/drover"),
                PathBuf::from("/Users/m/dev/markito"),
                PathBuf::from("/Users/m/dev/tailnet-speedtest"),
            ]
        );

        let hit = PathBuf::from("/Users/m/dev/drover/target");
        assert!(roots.iter().any(|r| hit.starts_with(r)));
        let miss = PathBuf::from("/Users/m/dev/drover-old/target");
        assert!(!roots.iter().any(|r| miss.starts_with(r)));
    }

    #[test]
    fn parse_pitchfork_roots_covers_namespace_form() {
        let config = r#"
[namespaces.markito]
dir = "~/dev/markito"

[namespaces.drover]
dir = "/Users/m/dev/drover"

[daemons.tunnel]
run = "exec cloudflared tunnel run"
dir = "~"

[settings.web]
bind_port = 13380
"#;
        let roots = parse_pitchfork_roots(config, "/Users/m");
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/Users/m/dev/drover"),
                PathBuf::from("/Users/m/dev/markito"),
            ]
        );
    }

    #[test]
    fn protected_roots_never_includes_home_itself() {
        let home = "/Users/m";
        let pitchfork = r#"
[daemons.tunnel]
dir = "~"
"#;
        let mut roots = parse_pitchfork_roots(pitchfork, home);
        roots.retain(|p| p != &PathBuf::from(home));
        assert!(roots.is_empty());
    }

    #[test]
    fn sweep_skips_protected_subtrees() {
        let root = env::temp_dir().join(format!("devclean-sweep-{}", std::process::id()));
        fs::create_dir_all(root.join("free")).unwrap();
        fs::create_dir_all(root.join("mixed/protected")).unwrap();
        fs::create_dir_all(root.join("mixed/other")).unwrap();

        let protected = vec![root.join("mixed/protected")];
        let mut dirs = sweep_dirs(&root, &protected);
        dirs.sort();
        assert_eq!(dirs, vec![root.join("free"), root.join("mixed/other")]);

        assert!(sweep_dirs(&root.join("mixed/protected"), &protected).is_empty());
        assert_eq!(sweep_dirs(&root, &[]), vec![root.clone()]);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn protected_dirs_lock_unless_git() {
        let dir = |dtype: &str, protected: bool| DirInfo {
            path: PathBuf::new(),
            rel_path: String::new(),
            size: 0,
            dtype: dtype.into(),
            protected,
        };

        assert_eq!(dir(".git", true).action(), "gc");
        assert!(dir(".git", true).selectable());
        assert_eq!(dir("node_modules", true).action(), "in use");
        assert!(!dir("node_modules", true).selectable());
        assert_eq!(dir("node_modules", false).action(), "rm");
    }
}

enum ScanMsg {
    Scanning(String),
    Found(DirInfo),
    Tool(String, bool),
    Done,
}

#[derive(Clone, Copy, PartialEq)]
enum GroupMode {
    ByType,
    ByFolder,
}

#[derive(Clone)]
enum ViewRow {
    Header { key: String },
    Item { dir_idx: usize },
}

struct App {
    dirs: Vec<DirInfo>,
    selected: Vec<bool>,
    results: Vec<(String, bool)>,
    total_freed: u64,
    phase: Phase,
    scan_rx: Option<mpsc::Receiver<ScanMsg>>,
    scan_status: String,
    group_mode: GroupMode,
    collapsed: HashSet<String>,
    view_rows: Vec<ViewRow>,
    cursor: usize,
    scroll_offset: usize,
}

#[derive(PartialEq)]
enum Phase {
    Scanning,
    Selecting,
    Confirming,
    Deleting,
    Done,
}

fn dir_size(path: &Path) -> u64 {
    if cfg!(target_os = "macos") {
        if let Ok(output) = Command::new("du").args(["-A", "-s"]).arg(path).output() {
            if output.status.success() {
                let s = String::from_utf8_lossy(&output.stdout);
                if let Some(n) = s
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    return n * 512;
                }
            }
        }
    }
    if cfg!(target_os = "linux") {
        if let Ok(output) = Command::new("du").args(["-sb"]).arg(path).output() {
            if output.status.success() {
                let s = String::from_utf8_lossy(&output.stdout);
                if let Some(n) = s
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    return n;
                }
            }
        }
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_file() {
                if let Ok(m) = entry.metadata() {
                    total += m.len();
                }
            } else if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}

fn run_tool(label: &str, cmd: &mut Command, tx: &mpsc::Sender<ScanMsg>) {
    let _ = tx.send(ScanMsg::Scanning(format!("running {label}...")));
    let msg = match cmd.output() {
        Ok(o) if o.status.success() => (format!("{label}: done"), true),
        Ok(o) => (
            format!(
                "{label}: {}",
                String::from_utf8_lossy(&o.stderr)
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("failed")
            ),
            false,
        ),
        Err(e) => (format!("{label}: {e}"), false),
    };
    let _ = tx.send(ScanMsg::Tool(msg.0, msg.1));
}

fn scan_global_caches(tx: &mpsc::Sender<ScanMsg>) {
    let home = PathBuf::from(env::var("HOME").unwrap_or_default());
    let build_root = configured_build_root(&home);
    let caches = GLOBAL_CACHES
        .iter()
        .map(|rel| (home.join(rel), format!("~/{rel}")))
        .chain(
            (build_root != home.join(".cargo/build"))
                .then(|| (build_root.clone(), build_root.display().to_string())),
        );
    for (path, rel_path) in caches {
        if !path.is_dir() {
            continue;
        }
        let _ = tx.send(ScanMsg::Scanning(path.display().to_string()));
        let size = dir_size(&path);
        if size >= MIN_SIZE_MB * 1024 * 1024 {
            let _ = tx.send(ScanMsg::Found(DirInfo {
                path,
                rel_path,
                size,
                dtype: "cache".into(),
                protected: false,
            }));
        }
    }
}

// cargo-sweep trims by artifact age, so a long-running service's release binary
// looks stale while the service is still using it. Never descend into protected roots.
fn sweep_dirs(root: &Path, protected: &[PathBuf]) -> Vec<PathBuf> {
    if protected.iter().any(|p| p == root) {
        return Vec::new();
    }
    if !protected.iter().any(|p| p.starts_with(root)) {
        return vec![root.to_path_buf()];
    }
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path.is_dir() && !name.to_str().unwrap_or("").starts_with('.') {
                out.extend(sweep_dirs(&path, protected));
            }
        }
    }
    out
}

fn scan_bg(root: PathBuf, protected: Vec<PathBuf>, tx: mpsc::Sender<ScanMsg>) {
    scan_global_caches(&tx);
    for dir in sweep_dirs(&root, &protected) {
        run_tool(
            "cargo-sweep",
            Command::new("cargo-sweep")
                .args(["sweep", "--recursive", "--time", "10"])
                .arg(&dir),
            &tx,
        );
    }
    let targets: HashSet<&str> = TARGET_DIRS.iter().copied().collect();
    let mut stack = vec![root.clone()];

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }

            let name = entry.file_name();
            let name_str = name.to_str().unwrap_or("");

            if targets.contains(name_str) {
                let path = entry.path();
                let _ = tx.send(ScanMsg::Scanning(path.display().to_string()));
                let size = dir_size(&path);
                if size >= MIN_SIZE_MB * 1024 * 1024 {
                    let rel_path = path
                        .strip_prefix(&root)
                        .unwrap_or(&path)
                        .display()
                        .to_string();
                    let is_protected = protected.iter().any(|r| path.starts_with(r));
                    let _ = tx.send(ScanMsg::Found(DirInfo {
                        path,
                        rel_path,
                        size,
                        dtype: name_str.to_string(),
                        protected: is_protected,
                    }));
                }
            } else if !name_str.starts_with('.') {
                stack.push(entry.path());
            }
        }
    }

    let _ = tx.send(ScanMsg::Done);
}

// ponytail: one retry — Finder can drop a .DS_Store into the tree mid-delete
// Finder drops a `.DS_Store` into directories as they empty, which makes
// `remove_dir_all` fail with ENOTEMPTY; retry a few times.
const REMOVE_ATTEMPTS: usize = 5;

fn remove_tree(path: &Path) -> io::Result<()> {
    let mut last = Ok(());
    for _ in 0..REMOVE_ATTEMPTS {
        last = fs::remove_dir_all(path);
        if last.is_ok() || !path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    last
}

fn top_folder(rel_path: &str) -> &str {
    rel_path.split('/').next().unwrap_or(rel_path)
}

fn type_color(dtype: &str) -> Color {
    match dtype {
        "node_modules" => Color::Green,
        ".venv" => Color::Blue,
        ".git" => Color::Magenta,
        "docker" => Color::Cyan,
        "cache" => Color::Yellow,
        _ => Color::White,
    }
}

impl App {
    fn new(scan_rx: mpsc::Receiver<ScanMsg>) -> Self {
        Self {
            dirs: Vec::new(),
            selected: Vec::new(),
            results: Vec::new(),
            total_freed: 0,
            phase: Phase::Scanning,
            scan_rx: Some(scan_rx),
            scan_status: "Starting scan...".into(),
            group_mode: GroupMode::ByType,
            collapsed: HashSet::new(),
            view_rows: Vec::new(),
            cursor: 0,
            scroll_offset: 0,
        }
    }

    fn group_key(&self, dir: &DirInfo) -> String {
        match self.group_mode {
            GroupMode::ByType => dir.dtype.clone(),
            GroupMode::ByFolder => top_folder(&dir.rel_path).to_string(),
        }
    }

    fn rebuild_view(&mut self) {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, dir) in self.dirs.iter().enumerate() {
            let key = self.group_key(dir);
            groups.entry(key).or_default().push(i);
        }

        // Sort groups by total size descending
        let mut group_list: Vec<(String, Vec<usize>)> = groups.into_iter().collect();
        group_list.sort_by(|a, b| {
            let sa: u64 = a.1.iter().map(|&i| self.dirs[i].size).sum();
            let sb: u64 = b.1.iter().map(|&i| self.dirs[i].size).sum();
            sb.cmp(&sa)
        });

        // Sort items within each group by size descending
        for (_, indices) in &mut group_list {
            indices.sort_by(|&a, &b| self.dirs[b].size.cmp(&self.dirs[a].size));
        }

        self.view_rows.clear();
        for (key, indices) in &group_list {
            self.view_rows.push(ViewRow::Header { key: key.clone() });
            if !self.collapsed.contains(key) {
                for &dir_idx in indices {
                    self.view_rows.push(ViewRow::Item { dir_idx });
                }
            }
        }

        // Clamp cursor
        if !self.view_rows.is_empty() && self.cursor >= self.view_rows.len() {
            self.cursor = self.view_rows.len() - 1;
        }
    }

    fn poll_scan(&mut self) {
        if self.scan_rx.is_none() {
            return;
        }
        let mut need_rebuild = false;
        let mut finished = false;

        loop {
            let msg = self.scan_rx.as_ref().unwrap().try_recv();
            match msg {
                Ok(ScanMsg::Scanning(path)) => {
                    self.scan_status = path;
                }
                Ok(ScanMsg::Found(dir)) => {
                    self.dirs.push(dir);
                    self.selected.push(false);
                    need_rebuild = true;
                }
                Ok(ScanMsg::Tool(msg, ok)) => {
                    self.results.push((msg, ok));
                }
                Ok(ScanMsg::Done) => {
                    finished = true;
                    break;
                }
                Err(_) => {
                    if matches!(
                        self.scan_rx.as_ref().unwrap().try_recv(),
                        Err(mpsc::TryRecvError::Disconnected)
                    ) {
                        finished = true;
                    }
                    break;
                }
            }
        }

        if need_rebuild {
            self.rebuild_view();
        }
        if finished {
            self.scan_rx = None;
            if self.dirs.is_empty() {
                self.phase = Phase::Done;
                self.results
                    .push(("No directories found larger than 50MB".into(), false));
            } else {
                self.phase = Phase::Selecting;
            }
        }
    }

    fn selected_count(&self) -> usize {
        self.selected.iter().filter(|&&s| s).count()
    }

    fn selected_size(&self) -> u64 {
        self.dirs
            .iter()
            .zip(&self.selected)
            .filter(|&(_, s)| *s)
            .map(|(d, _)| d.size)
            .sum()
    }

    fn total_size(&self) -> u64 {
        self.dirs.iter().map(|d| d.size).sum()
    }

    fn group_indices(&self, key: &str) -> Vec<usize> {
        self.dirs
            .iter()
            .enumerate()
            .filter(|(_, d)| self.group_key(d) == key)
            .map(|(i, _)| i)
            .collect()
    }

    fn toggle_at_cursor(&mut self) {
        match self.view_rows.get(self.cursor).cloned() {
            Some(ViewRow::Item { dir_idx }) => {
                if self.dirs[dir_idx].selectable() {
                    self.selected[dir_idx] = !self.selected[dir_idx];
                }
            }
            Some(ViewRow::Header { ref key, .. }) => {
                let indices: Vec<usize> = self
                    .group_indices(key)
                    .into_iter()
                    .filter(|&i| self.dirs[i].selectable())
                    .collect();
                let all_sel = !indices.is_empty() && indices.iter().all(|&i| self.selected[i]);
                let new_val = !all_sel;
                for i in indices {
                    self.selected[i] = new_val;
                }
            }
            None => {}
        }
    }

    fn collapse_current(&mut self) {
        match self.view_rows.get(self.cursor).cloned() {
            Some(ViewRow::Header { ref key, .. }) => {
                self.collapsed.insert(key.clone());
                self.rebuild_view();
            }
            Some(ViewRow::Item { dir_idx }) => {
                // Jump to parent header and collapse it
                let key = self.group_key(&self.dirs[dir_idx]);
                self.collapsed.insert(key.clone());
                // Move cursor to the header
                if let Some(pos) = self
                    .view_rows
                    .iter()
                    .position(|r| matches!(r, ViewRow::Header { key: k, .. } if *k == key))
                {
                    self.cursor = pos;
                }
                self.rebuild_view();
            }
            None => {}
        }
    }

    fn expand_current(&mut self) {
        if let Some(ViewRow::Header { ref key, .. }) = self.view_rows.get(self.cursor).cloned() {
            self.collapsed.remove(&*key);
            self.rebuild_view();
        }
    }

    fn cycle_group_mode(&mut self) {
        self.group_mode = match self.group_mode {
            GroupMode::ByType => GroupMode::ByFolder,
            GroupMode::ByFolder => GroupMode::ByType,
        };
        self.collapsed.clear();
        self.cursor = 0;
        self.scroll_offset = 0;
        self.rebuild_view();
    }

    fn move_up(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        }
    }

    fn move_down(&mut self) {
        if self.cursor + 1 < self.view_rows.len() {
            self.cursor += 1;
        }
    }

    fn select_all(&mut self) {
        for (i, dir) in self.dirs.iter().enumerate() {
            self.selected[i] = dir.selectable();
        }
    }

    fn select_none(&mut self) {
        self.selected.fill(false);
    }

    fn delete_selected(&mut self) {
        self.phase = Phase::Deleting;
        let mut deleted: HashSet<String> = HashSet::new();
        for (i, dir) in self.dirs.iter().enumerate() {
            if !self.selected[i] || !dir.selectable() {
                continue;
            }
            if dir.dtype == ".git" {
                match Command::new("git")
                    .args(["gc", "--aggressive", "--prune"])
                    .current_dir(dir.path.parent().unwrap_or(&dir.path))
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        let new_size = dir_size(&dir.path);
                        self.total_freed += dir.size.saturating_sub(new_size);
                        self.results
                            .push((format!("Cleaned {}", dir.rel_path), true));
                    }
                    _ => {
                        self.results
                            .push((format!("Failed to clean {}", dir.rel_path), false));
                    }
                }
            } else {
                match remove_tree(&dir.path) {
                    Ok(_) => {
                        deleted.insert(dir.dtype.clone());
                        self.total_freed += dir.size;
                        self.results
                            .push((format!("Deleted {}", dir.rel_path), true));
                    }
                    Err(e) => {
                        self.results
                            .push((format!("{}: {}", dir.rel_path, e), false));
                    }
                }
            }
        }
        // These prunes only free packages nothing links to, so they have to run after
        // the dirs are gone, not before.
        if deleted.contains("node_modules") {
            self.run_prune(
                "pnpm store prune",
                &mut Command::new("pnpm"),
                &["store", "prune"],
            );
        }
        if deleted.contains(".venv") {
            self.run_prune(
                "uv cache prune",
                &mut Command::new("uv"),
                &["cache", "prune"],
            );
        }
        self.phase = Phase::Done;
    }

    fn run_prune(&mut self, label: &str, cmd: &mut Command, args: &[&str]) {
        let msg = match cmd.args(args).output() {
            Ok(o) if o.status.success() => {
                let out = String::from_utf8_lossy(&o.stdout).into_owned();
                let removed = out.lines().rev().find(|l| l.contains("Removed"));
                (
                    format!("{label}: {}", removed.unwrap_or("done").trim()),
                    true,
                )
            }
            Ok(o) => (
                format!(
                    "{label}: {}",
                    String::from_utf8_lossy(&o.stderr)
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("failed")
                ),
                false,
            ),
            Err(e) => (format!("{label}: {e}"), false),
        };
        self.results.push(msg);
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    match app.phase {
        Phase::Done => draw_done(frame, area, app),
        _ => draw_main(frame, area, app),
    }
}

fn draw_main(frame: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(area);

    let scanning = app.phase == Phase::Scanning;

    // Header
    let sel_text = if app.selected_count() > 0 {
        format!(
            " | Selected: {} ({})",
            app.selected_count(),
            ByteSize(app.selected_size())
        )
    } else {
        String::new()
    };
    let scan_indicator = if scanning { " ◐ scanning" } else { "" };
    let mode_label = match app.group_mode {
        GroupMode::ByType => "by type",
        GroupMode::ByFolder => "by folder",
    };
    let header = Paragraph::new(format!(
        " {} dirs ({}) [{}]{}{}",
        app.dirs.len(),
        ByteSize(app.total_size()),
        mode_label,
        sel_text,
        scan_indicator,
    ))
    .block(
        Block::bordered()
            .title(" devclean ")
            .title_style(Style::default().bold().fg(Color::Cyan)),
    );
    frame.render_widget(header, chunks[0]);

    if app.dirs.is_empty() && scanning {
        let scanning_text = Paragraph::new(format!("\n  {}", app.scan_status))
            .block(Block::bordered())
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(scanning_text, chunks[1]);
    } else {
        let max_size = app.dirs.iter().map(|d| d.size).max().unwrap_or(1);
        let total_size = app.total_size();

        // Scrolling
        let visible_height = chunks[1].height.saturating_sub(2) as usize; // borders
        if app.cursor < app.scroll_offset {
            app.scroll_offset = app.cursor;
        } else if app.cursor >= app.scroll_offset + visible_height {
            app.scroll_offset = app.cursor + 1 - visible_height;
        }

        let mut lines: Vec<Line> = Vec::new();

        for (row_idx, row) in app.view_rows.iter().enumerate() {
            if row_idx < app.scroll_offset {
                continue;
            }
            if lines.len() >= visible_height {
                break;
            }

            let is_cursor = row_idx == app.cursor;

            match row {
                ViewRow::Header { key, .. } => {
                    let indices = app.group_indices(key);
                    let count = indices.len();
                    let group_size: u64 = indices.iter().map(|&i| app.dirs[i].size).sum();
                    let sel_count = indices.iter().filter(|&&i| app.selected[i]).count();
                    let selectable = indices
                        .iter()
                        .filter(|&&i| app.dirs[i].selectable())
                        .count();
                    let expanded = !app.collapsed.contains(key);
                    let arrow = if expanded { "▼" } else { "▶" };

                    let all_sel = selectable > 0 && sel_count == selectable;
                    let check_icon = if all_sel {
                        "✓"
                    } else if sel_count > 0 {
                        "~"
                    } else {
                        " "
                    };
                    let check_color = if all_sel {
                        Color::Green
                    } else if sel_count > 0 {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    };

                    let header_color = match app.group_mode {
                        GroupMode::ByType => type_color(key),
                        GroupMode::ByFolder => Color::White,
                    };

                    let mut spans = vec![
                        Span::styled(
                            format!("[{}]", check_icon),
                            Style::default().fg(check_color),
                        ),
                        Span::raw(" "),
                        Span::styled(format!("{} ", arrow), Style::default().fg(Color::DarkGray)),
                        Span::styled(format!("{}", key), Style::default().fg(header_color).bold()),
                        Span::styled(
                            format!("  ({} dirs, {})", count, ByteSize(group_size)),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ];

                    if sel_count > 0 {
                        spans.push(Span::styled(
                            format!("  [{}/{}]", sel_count, count),
                            Style::default().fg(Color::Yellow),
                        ));
                    }

                    let style = if is_cursor {
                        Style::default().bg(Color::DarkGray)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(spans).style(style));
                }
                ViewRow::Item { dir_idx } => {
                    let dir = &app.dirs[*dir_idx];
                    let sel = app.selected[*dir_idx];
                    let check = if !dir.selectable() {
                        "-"
                    } else if sel {
                        "✓"
                    } else {
                        " "
                    };
                    let check_color = if sel { Color::Green } else { Color::DarkGray };

                    let bar_w = 12;
                    let filled = (dir.size as f64 / max_size as f64 * bar_w as f64) as usize;
                    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled));

                    let pct = if total_size > 0 {
                        dir.size as f64 / total_size as f64 * 100.0
                    } else {
                        0.0
                    };

                    let action = dir.action();

                    let display_path = match app.group_mode {
                        GroupMode::ByType => dir.rel_path.clone(),
                        GroupMode::ByFolder => {
                            // Strip top folder since it's in the header
                            let rest = dir.rel_path.splitn(2, '/').nth(1);
                            rest.unwrap_or(&dir.rel_path).to_string()
                        }
                    };

                    let type_span = match app.group_mode {
                        GroupMode::ByFolder => Span::styled(
                            format!("{:13} ", dir.dtype),
                            Style::default().fg(type_color(&dir.dtype)),
                        ),
                        GroupMode::ByType => Span::raw(""),
                    };

                    let spans = vec![
                        Span::raw("  "),
                        Span::styled(format!("[{}]", check), Style::default().fg(check_color)),
                        Span::raw(" "),
                        type_span,
                        Span::raw(format!("{:<30} ", display_path)),
                        Span::styled(bar, Style::default().fg(Color::Cyan)),
                        Span::raw(format!(" {:>9}", ByteSize(dir.size).to_string())),
                        Span::styled(
                            format!(" {:>5.1}%", pct),
                            Style::default().fg(Color::DarkGray),
                        ),
                        Span::styled(
                            format!(" {}", action),
                            Style::default().fg(if action == "in use" {
                                Color::Red
                            } else {
                                Color::DarkGray
                            }),
                        ),
                    ];

                    let mut style = if is_cursor {
                        Style::default().bg(Color::DarkGray)
                    } else {
                        Style::default()
                    };
                    if !dir.selectable() {
                        style = style.fg(Color::DarkGray);
                    }
                    lines.push(Line::from(spans).style(style));
                }
            }
        }

        let list = Paragraph::new(lines).block(Block::bordered());
        frame.render_widget(list, chunks[1]);
    }

    // Footer
    let footer_text = match app.phase {
        Phase::Scanning => format!(" {}", app.scan_status),
        Phase::Confirming => format!(
            " Delete {} dirs ({})? [y]es / [n]o / [q]uit",
            app.selected_count(),
            ByteSize(app.selected_size())
        ),
        _ => " ↑↓ move | Space sel | ←→ fold | Tab group | a all | n none | Enter go | q quit"
            .to_string(),
    };
    let footer_color = match app.phase {
        Phase::Confirming => Color::Red,
        _ => Color::DarkGray,
    };
    let footer = Paragraph::new(footer_text)
        .block(Block::bordered())
        .style(Style::default().fg(footer_color));
    frame.render_widget(footer, chunks[2]);
}

fn draw_done(frame: &mut Frame, area: Rect, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(area);

    let header = Paragraph::new(format!(" Freed {}", ByteSize(app.total_freed))).block(
        Block::bordered()
            .title(" devclean — Done ")
            .title_style(Style::default().bold().fg(Color::Green)),
    );
    frame.render_widget(header, chunks[0]);

    let items: Vec<ListItem> = app
        .results
        .iter()
        .map(|(msg, ok)| {
            let color = if *ok { Color::Green } else { Color::Red };
            ListItem::new(format!(" {}", msg)).style(Style::default().fg(color))
        })
        .collect();
    let list = List::new(items).block(Block::bordered());
    frame.render_widget(list, chunks[1]);

    let footer = Paragraph::new(" Press q to exit")
        .block(Block::bordered())
        .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(footer, chunks[2]);
}

// A build-dir's own mtime doesn't move when cargo only rewrites files inside debug/,
// so an active workspace can look stale. Take the newest of the dir, its children and
// grandchildren (`release/.fingerprint`, `release/deps`), which cargo touches every build.
fn newest_mtime(path: &Path) -> SystemTime {
    fn mtime(p: &Path) -> Option<SystemTime> {
        fs::metadata(p).and_then(|m| m.modified()).ok()
    }
    let mut newest = mtime(path).unwrap_or(SystemTime::UNIX_EPOCH);
    for child in fs::read_dir(path).into_iter().flatten().flatten() {
        let child = child.path();
        newest = newest.max(mtime(&child).unwrap_or(SystemTime::UNIX_EPOCH));
        if child.is_dir() {
            for grandchild in fs::read_dir(&child).into_iter().flatten().flatten() {
                newest = newest.max(mtime(&grandchild.path()).unwrap_or(SystemTime::UNIX_EPOCH));
            }
        }
    }
    newest
}

// `[build] build-dir` in ~/.cargo/config.toml may redirect build artifacts to another disk.
// Its template ends in `/{workspace-path-hash}`; the part before that is the root holding
// one dir per workspace. Falls back to cargo's default, `~/.cargo/build`.
fn configured_build_root(home: &Path) -> PathBuf {
    let default = home.join(".cargo/build");
    let Ok(text) = fs::read_to_string(home.join(".cargo/config.toml")) else {
        return default;
    };
    let Ok(doc) = text.parse::<toml::Table>() else {
        return default;
    };
    let Some(dir) = doc
        .get("build")
        .and_then(|b| b.get("build-dir"))
        .and_then(|v| v.as_str())
    else {
        return default;
    };
    let dir = dir.replace("{cargo-cache-home}", &home.join(".cargo").to_string_lossy());
    let root = dir.split("/{").next().unwrap_or(&dir);
    PathBuf::from(root)
}

// One dir per workspace, keyed by path hash. cargo nests them as `ab/cdef…/` (two
// levels); older layouts were flat. A workspace dir is one holding a profile dir.
fn workspace_build_dirs(build_root: &Path) -> Vec<PathBuf> {
    fn is_workspace(p: &Path) -> bool {
        p.join("CACHEDIR.TAG").exists() || p.join("debug").is_dir() || p.join("release").is_dir()
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(build_root).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if is_workspace(&path) {
            out.push(path);
            continue;
        }
        for sub in fs::read_dir(&path).into_iter().flatten().flatten() {
            let sub = sub.path();
            if sub.is_dir() && is_workspace(&sub) {
                out.push(sub);
            }
        }
    }
    out
}

// `{workspace-path-hash}` is cargo's `short_hash` of the canonical workspace manifest path:
// StableSipHasher128 over the `Path`, low 64 bits, little-endian hex, split `ab/cdef…`.
// Reproducing it maps every hash-named build dir back to the Cargo.toml it was built for.
fn workspace_hash(manifest: &Path) -> String {
    let real = fs::canonicalize(manifest).unwrap_or_else(|_| manifest.to_path_buf());
    let mut hasher = rustc_stable_hash::StableSipHasher128::new();
    real.hash(&mut hasher);
    let hex: String = Hasher::finish(&hasher)
        .to_le_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{}/{}", &hex[..2], &hex[2..])
}

// Where workspaces live on this machine. A workspace built from anywhere else only costs
// a rebuild when its dir is pruned.
const WORKSPACE_ROOTS: &[&str] = &["dev", ".paseo/worktrees"];
const WORKSPACE_SCAN_DEPTH: usize = 6;
const WORKSPACE_SKIP_DIRS: &[&str] = &["node_modules", "target", ".venv", ".svelte-kit", "build"];

fn live_workspace_hashes(home: &Path, extra_roots: &[PathBuf]) -> HashSet<String> {
    let mut hashes = HashSet::new();
    let roots = WORKSPACE_ROOTS
        .iter()
        .map(|r| home.join(r))
        .chain(extra_roots.iter().cloned());
    for root in roots {
        collect_manifests(&root, WORKSPACE_SCAN_DEPTH, &mut hashes);
    }
    hashes
}

fn collect_manifests(dir: &Path, depth: usize, hashes: &mut HashSet<String>) {
    let manifest = dir.join("Cargo.toml");
    if manifest.is_file() {
        hashes.insert(workspace_hash(&manifest));
    }
    if depth == 0 {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir || name.starts_with('.') || WORKSPACE_SKIP_DIRS.contains(&name.as_ref()) {
            continue;
        }
        collect_manifests(&entry.path(), depth - 1, hashes);
    }
}

// A hash-named dir (`ab/cdef01234567890`) belongs to exactly one manifest path. If no
// manifest on this machine hashes to it, the worktree is gone and nothing will read the
// dir again. Named dirs (a repo-level `build-dir = …/<name>`) and legacy flat layouts
// fall back to the idle rule.
fn build_dir_key(build_root: &Path, dir: &Path) -> Option<String> {
    let key = dir
        .strip_prefix(build_root)
        .ok()?
        .to_string_lossy()
        .into_owned();
    let is_hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    match key.split_once('/') {
        Some((a, b)) if is_hex(a, 2) && is_hex(b, 14) => Some(key),
        _ => None,
    }
}

// Inside a live build dir, artifacts of a deleted worktree's own crates, old dependency
// versions and debug incremental state never get rebuilt, so their mtime stops moving.
// Remove files cargo can regenerate once they are older than `days`; cargo treats a
// missing output as a cache miss and rebuilds that unit (sccache serves most of it).
const SWEEP_DAYS: u64 = 30;
const SWEEP_SUBDIRS: &[&str] = &["deps", "build", "incremental", ".fingerprint", "examples"];

fn sweep_old_artifacts(build_dir: &Path, days: u64) -> u64 {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(days * 86_400)) else {
        return 0;
    };
    let mut freed = 0;
    for profile in fs::read_dir(build_dir).into_iter().flatten().flatten() {
        for sub in SWEEP_SUBDIRS {
            let dir = profile.path().join(sub);
            if dir.is_dir() {
                freed += remove_files_older_than(&dir, cutoff);
            }
        }
    }
    freed
}

fn remove_files_older_than(dir: &Path, cutoff: SystemTime) -> u64 {
    let mut freed = 0;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            freed += remove_files_older_than(&path, cutoff);
            fs::remove_dir(&path).ok();
        } else if meta.modified().is_ok_and(|m| m < cutoff) && fs::remove_file(&path).is_ok() {
            freed += meta.len();
        }
    }
    freed
}

struct Pruned {
    freed: u64,
    gone: usize,
    idle: usize,
}

// Every worktree of a repo gets its own build dir and keeps it after the worktree is
// deleted, so "no live manifest" is the main rule; the idle threshold catches the rest.
// Dropping one costs a rebuild that sccache mostly serves.
fn prune_stale_build_dirs(build_root: &Path, live: &HashSet<String>, days: u64) -> Pruned {
    let mut pruned = Pruned {
        freed: 0,
        gone: 0,
        idle: 0,
    };
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(days * 86_400)) else {
        return pruned;
    };
    for path in workspace_build_dirs(build_root) {
        let gone = build_dir_key(build_root, &path).is_some_and(|k| !live.contains(&k));
        if !gone && newest_mtime(&path) >= cutoff {
            continue;
        }
        let size = dir_size(&path);
        match remove_tree(&path) {
            Ok(()) => {
                pruned.freed += size;
                if gone {
                    pruned.gone += 1;
                } else {
                    pruned.idle += 1;
                }
                if let Some(parent) = path.parent() {
                    if parent != build_root {
                        fs::remove_dir(parent).ok();
                    }
                }
            }
            Err(e) => println!("could not remove {}: {e}", path.display()),
        }
    }
    pruned
}

fn prune(days: u64) -> io::Result<()> {
    let home = PathBuf::from(env::var("HOME").unwrap_or_default());
    let root = configured_build_root(&home);
    let mut extra_roots = protected_roots();
    extra_roots.push(PathBuf::from("/tmp"));
    let live = live_workspace_hashes(&home, &extra_roots);
    let pruned = prune_stale_build_dirs(&root, &live, days);
    let swept: u64 = workspace_build_dirs(&root)
        .iter()
        .map(|dir| sweep_old_artifacts(dir, SWEEP_DAYS))
        .sum();
    println!(
        "cargo build-dir {}: {} live workspaces, {} dirs gone, {} idle >{days}d, {} freed; {} of artifacts older than {SWEEP_DAYS}d swept",
        root.display(),
        live.len(),
        pruned.gone,
        pruned.idle,
        ByteSize(pruned.freed),
        ByteSize(swept)
    );

    for (bin, args) in [("uv", ["cache", "prune"]), ("pnpm", ["store", "prune"])] {
        match Command::new(bin).args(args).output() {
            Ok(o) if o.status.success() => {
                let out = String::from_utf8_lossy(&o.stdout).into_owned();
                let last = out.lines().rev().find(|l| l.contains("Removed"));
                println!(
                    "{bin} {}: {}",
                    args.join(" "),
                    last.unwrap_or("done").trim()
                );
            }
            Ok(o) => println!(
                "{bin}: {}",
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .next()
                    .unwrap_or("failed")
            ),
            Err(e) => println!("{bin}: {e}"),
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--prune") {
        let days = args
            .next()
            .and_then(|d| d.parse().ok())
            .unwrap_or(STALE_DAYS);
        return prune(days);
    }

    let root = first
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap());
    let root = root.canonicalize().unwrap_or(root);
    let protected = protected_roots();

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;

    let (tx, rx) = mpsc::channel();
    let scan_root = root.clone();
    thread::spawn(move || scan_bg(scan_root, protected, tx));

    let mut app = App::new(rx);

    loop {
        app.poll_scan();
        terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match app.phase {
                    Phase::Scanning => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        _ => {}
                    },
                    Phase::Selecting => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
                        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
                        KeyCode::Char(' ') => app.toggle_at_cursor(),
                        KeyCode::Left | KeyCode::Char('h') => app.collapse_current(),
                        KeyCode::Right | KeyCode::Char('l') => app.expand_current(),
                        KeyCode::Tab => app.cycle_group_mode(),
                        KeyCode::Char('a') => app.select_all(),
                        KeyCode::Char('n') => app.select_none(),
                        KeyCode::Enter => {
                            if app.selected_count() > 0 {
                                app.phase = Phase::Confirming;
                            }
                        }
                        _ => {}
                    },
                    Phase::Confirming => match key.code {
                        KeyCode::Char('y') | KeyCode::Enter => app.delete_selected(),
                        KeyCode::Char('n') | KeyCode::Esc => app.phase = Phase::Selecting,
                        KeyCode::Char('q') => break,
                        _ => {}
                    },
                    Phase::Done | Phase::Deleting => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => break,
                        _ => {}
                    },
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(stdout(), LeaveAlternateScreen)?;
    Ok(())
}
