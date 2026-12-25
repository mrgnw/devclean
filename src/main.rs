mod docker;
mod scan;
#[cfg(unix)]
mod worktree_prune;
use scan::{dir_size, scan_bg};

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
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

const TARGET_DIRS: &[&str] = &[
    "node_modules",
    ".venv",
    ".git",
    "docker",
    ".svelte-kit",
    ".local-build",
    ".next",
    ".turbo",
    "build",
    "dist",
];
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
    age_days: Option<u64>,
}

impl DirInfo {
    fn selectable(&self) -> bool {
        !docker::managed_store(&self.path) && (!self.protected || self.dtype == ".git")
    }

    fn action(&self) -> &'static str {
        if docker::managed_store(&self.path) {
            "inspect [i]"
        } else if self.dtype == ".git" {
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

// Reading an evicted iCloud or File Provider file downloads it onto the main disk,
// so neither cargo-sweep nor discovery may ever enter these trees. ~/Library holds
// iCloud Drive and CloudStorage plus app-owned data; its caches are listed separately.
// iCloud "Desktop & Documents" marks ~/Desktop and ~/Documents as File Provider domains.
fn cloud_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![home.join("Library")];
    if let Ok(entries) = fs::read_dir(home) {
        roots.extend(
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && is_file_provider(p)),
        );
    }
    roots
}

fn is_file_provider(path: &Path) -> bool {
    Command::new("xattr").arg(path).output().is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout).contains("com.apple.file-provider-domain-id")
    })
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
    fn managed_store_is_inspect_only_even_if_marked_deletable() {
        let Some(root) = docker::managed_roots().first() else {
            return;
        };
        let dir = DirInfo {
            path: root.join(format!(".devclean-test-absent-{}", std::process::id())),
            rel_path: "OrbStack/docker".into(),
            size: 0,
            dtype: "docker".into(),
            protected: false,
            age_days: None,
        };
        assert!(!dir.selectable());
        assert_eq!(dir.action(), "inspect [i]");
        // Never point a removal regression test at existing user data.
        assert!(
            fs::symlink_metadata(&dir.path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        );
        assert_eq!(
            remove_tree(&dir.path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let (tx, rx) = mpsc::channel();
        tx.send(ScanMsg::Found(dir)).unwrap();
        tx.send(ScanMsg::Done).unwrap();
        let mut app = App::new(rx);
        app.poll_scan();
        app.select_all();
        assert_eq!(app.selected_count(), 0);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("inspect [i]"));
        assert!(rendered.contains("Docker usage: inspect"));
    }

    #[test]
    fn polling_keeps_channel_open_between_scan_batches() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(rx);
        app.poll_scan();
        assert!(app.phase == Phase::Selecting);
        assert!(app.scanning());

        for i in 0..3 {
            tx.send(ScanMsg::Found(DirInfo {
                path: PathBuf::from(format!("project-{i}/node_modules")),
                rel_path: format!("project-{i}/node_modules"),
                size: 100_000_000 * (i as u64 + 1),
                dtype: "node_modules".into(),
                protected: false,
                age_days: None,
            }))
            .unwrap();
            app.poll_scan();
            assert_eq!(app.dirs.len(), i + 1);
            assert!(app.scanning());
            if i == 0 {
                app.move_down();
                app.toggle_at_cursor();
            }
        }
        assert!(app.view_rows[app.cursor] == ViewRow::Item { dir_idx: 0 });
        assert!(app.selected[0]);
        tx.send(ScanMsg::Done).unwrap();
        app.poll_scan();
        assert!(app.phase == Phase::Selecting);
        assert!(app.scan_rx.is_none());
        assert_eq!(app.selected.len(), 3);
    }

    #[test]
    fn polling_finishes_when_scan_sender_disconnects() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(rx);
        tx.send(ScanMsg::Tool("scan warning".into(), false))
            .unwrap();
        drop(tx);
        app.poll_scan();
        assert!(app.phase == Phase::Done);
        assert!(app.scan_rx.is_none());
        assert_eq!(app.results[0], ("scan warning".into(), false));
    }

    #[test]
    fn cleanup_reports_success_missing_binary_and_nonzero_exit() {
        assert!(run_cleanup("true", &[]).is_ok());
        assert!(
            run_cleanup("devclean-no-such-binary", &[])
                .unwrap_err()
                .contains("No such file")
        );
        assert!(
            run_cleanup("false", &[])
                .unwrap_err()
                .contains("exit status: 1")
        );
    }

	#[test]
	#[cfg(unix)]
	fn uv_prune_runs_and_relies_on_uv_lock() {
		use std::os::unix::fs::PermissionsExt;

		let root = env::temp_dir().join(format!("devclean-uv-{}", std::process::id()));
		fs::create_dir_all(&root).unwrap();
		let uv = root.join("uv");
		fs::write(
			&uv,
			"#!/bin/sh\ncase $1 in\nfree) echo 'Removed 3 files';;\n*) echo \"$1\" >&2; exit 2;;\nesac\n",
		)
		.unwrap();
		fs::set_permissions(&uv, fs::Permissions::from_mode(0o755)).unwrap();
		let uv = uv.to_str().unwrap();

		assert!(run_cleanup(uv, &["free"]).unwrap().ends_with("Removed 3 files"));
		assert_eq!(
			run_cleanup(uv, &["Cache is currently in-use"]).unwrap(),
			"uv cache prune: skipped (cache in use)"
		);
		assert!(run_cleanup(uv, &["corrupt cache"]).is_err());

		fs::remove_dir_all(&root).ok();
	}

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
        let p = prune_stale_build_dirs(&root, &root, 1);
        assert_eq!((p.freed, p.gone, p.idle), (0, 0, 0));
        assert!(stale.is_dir() && active.is_dir());

        // A zero-day threshold makes everything idle — proves removal actually fires.
        let p = prune_stale_build_dirs(&root, &root, 0);
        assert_eq!((p.gone, p.idle), (0, 2));
        assert!(
            p.freed >= 8192,
            "expected both trees counted, got {}",
            p.freed
        );
        assert!(!stale.exists() && !active.exists());

        fs::remove_dir_all(&root).ok();
    }

    // Layout: `<root>/ab/<hash>/<profile>/.fingerprint/<crate>/dep-lib-<crate>` listing the
    // crate's source files. A dir whose sources are all gone is pruned at any threshold;
    // one whose sources exist is kept while active.
    fn fake_build_dir(root: &Path, hash: &str, source: &Path) -> PathBuf {
        let dir = root.join("ab").join(hash);
        let fp = dir.join("release/.fingerprint/app-0123");
        fs::create_dir_all(&fp).unwrap();
        fs::write(
            dir.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
		let mut dep = Vec::new();
		for file in ["src/main.rs", "src/lib.rs"] {
			let path = source.join(file).display().to_string();
			dep.push(1);
			dep.extend((path.len() as u32).to_le_bytes());
			dep.extend(path.as_bytes());
			dep.push(0);
		}
        fs::write(fp.join("dep-lib-app"), dep).unwrap();
        fs::write(dir.join("release/lib.rlib"), vec![0u8; 4096]).unwrap();
        dir
    }

    #[test]
    fn prune_drops_build_dirs_of_deleted_workspaces() {
        let home = env::temp_dir().join(format!("devclean-gone-{}", std::process::id()));
        let root = home.join("cache/cargo-build");
        let live_ws = home.join("dev/live");
        fs::create_dir_all(live_ws.join("src")).unwrap();
        fs::write(live_ws.join("src/main.rs"), b"fn main() {}").unwrap();
        let live = fake_build_dir(&root, "1111", &live_ws);
        let gone = fake_build_dir(&root, "2222", &home.join("dev/deleted-worktree"));
        let registry_only = fake_build_dir(&root, "3333", &home.join(".cargo/registry/src/x"));

        assert_eq!(workspace_build_dirs(&root).len(), 3);
        assert!(!workspace_gone(&live, &home));
        assert!(workspace_gone(&gone, &home));
        assert!(
            !workspace_gone(&registry_only, &home),
            "no workspace paths found means unknown, not gone"
        );

        let p = prune_stale_build_dirs(&root, &home, 1000);
        assert_eq!((p.gone, p.idle), (1, 0));
        assert!(!gone.exists() && live.exists() && registry_only.exists());

        fs::remove_dir_all(&home).ok();
    }

	fn assert_deleted_workspace_is_gone(label: &str, source_root: &str) {
		let base = env::temp_dir().join(format!("devclean-{label}-{}", std::process::id()));
		let absent = Path::new(source_root).join(format!("devclean-absent-{}", std::process::id()));
		let gone = fake_build_dir(&base, "1111", &absent);

		assert!(workspace_gone(&gone, &base.join("home")));

		fs::remove_dir_all(&base).ok();
	}

	#[test]
	fn deleted_paseo_worktree_is_gone() {
		assert_deleted_workspace_is_gone("wd", "/Volumes/wd/paseo-worktrees");
	}

	#[test]
	#[cfg(target_os = "macos")]
	fn private_tmp_workspace_is_gone_only_once_deleted() {
		assert_deleted_workspace_is_gone("tmp", "/private/tmp");

		let live_ws = PathBuf::from(format!("/private/tmp/devclean-live-{}", std::process::id()));
		fs::create_dir_all(live_ws.join("src")).unwrap();
		fs::write(live_ws.join("src/main.rs"), b"fn main() {}").unwrap();
		let base = env::temp_dir().join(format!("devclean-tmp-live-{}", std::process::id()));
		let live = fake_build_dir(&base, "2222", &live_ws);

		assert!(!workspace_gone(&live, &base.join("home")));

		fs::remove_dir_all(&live_ws).ok();
		fs::remove_dir_all(&base).ok();
	}

	#[test]
	#[cfg(unix)]
	fn missing_sources_of_a_live_or_unreachable_workspace_are_not_gone() {
		let base = env::temp_dir().join(format!("devclean-keep-{}", std::process::id()));
		let home = base.join("home");
		let build = base.join("build");
		let refactored = home.join("dev/refactored");
		fs::create_dir_all(refactored.join(".git")).unwrap();
		std::os::unix::fs::symlink("/Volumes/devclean-unmounted/app", home.join("dev/offline")).unwrap();
		let spaced = home.join("dev/my app");
		fs::create_dir_all(spaced.join("src")).unwrap();
		fs::write(spaced.join("src/main.rs"), b"").unwrap();
		let elsewhere = PathBuf::from(format!("/Volumes/old{}/dev/app", home.display()));

		for (hash, source) in [
			("1111", &refactored),
			("2222", &home.join("dev/offline")),
			("3333", &spaced),
			("4444", &elsewhere),
		] {
			let dir = fake_build_dir(&build, hash, source);
			assert!(!workspace_gone(&dir, &home), "{}", source.display());
		}
		assert!(!checkout_deleted(Path::new("/Volumes/devclean-unmounted/app/src/main.rs")));

		fs::remove_dir_all(&base).ok();
	}

	#[test]
	fn shared_build_dir_survives_its_last_worktree() {
		let home = env::temp_dir().join(format!("devclean-shared-{}", std::process::id()));
		let root = home.join("cache");
		let hashed = fake_build_dir(&root, "1111", &home.join("dev/deleted"));
		let shared = root.join("enframe");
		fs::rename(&hashed, &shared).unwrap();

		let p = prune_stale_build_dirs(&root, &home, 1000);
		assert_eq!((p.gone, p.idle), (0, 0));
		assert!(shared.is_dir());

		fs::remove_dir_all(&home).ok();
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
        assert!(sweep_dirs(&root.join("mixed/protected/inner"), &protected).is_empty());
        assert_eq!(sweep_dirs(&root, &[]), vec![root.clone()]);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn sweep_from_home_never_enters_cloud_storage() {
        let home = env::temp_dir().join(format!("devclean-cloud-{}", std::process::id()));
        for rel in [
            "dev",
            "Library/Caches",
            "Library/Mobile Documents/com~apple~CloudDocs",
            "Library/CloudStorage/Dropbox",
        ] {
            fs::create_dir_all(home.join(rel)).unwrap();
        }

        let cloud = cloud_roots(&home);
        assert_eq!(cloud, vec![home.join("Library")]);
        assert_eq!(sweep_dirs(&home, &cloud), vec![home.join("dev")]);
        let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
        assert!(sweep_dirs(&icloud, &cloud).is_empty());

        fs::remove_dir_all(&home).ok();
    }

    #[test]
    #[cfg(unix)]
    fn sweep_does_not_follow_a_symlink_to_cloud_storage() {
        let home = env::temp_dir().join(format!("devclean-cloud-link-{}", std::process::id()));
        fs::create_dir_all(home.join("Library")).unwrap();
        fs::create_dir_all(home.join("dev")).unwrap();
        std::os::unix::fs::symlink(home.join("Library"), home.join("cloud-link")).unwrap();

        assert_eq!(sweep_dirs(&home, &[home.join("Library")]), vec![home.join("dev")]);

        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn protected_dirs_lock_unless_git() {
        let dir = |dtype: &str, protected: bool| DirInfo {
            path: PathBuf::new(),
            rel_path: String::new(),
            size: 0,
            dtype: dtype.into(),
            protected,
            age_days: None,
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

#[derive(Clone, PartialEq)]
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
    docker: Option<docker::Inspector>,
}

#[derive(PartialEq)]
enum Phase {
    Selecting,
    Confirming,
    Deleting,
    Done,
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

// cargo-sweep trims by artifact age, so a long-running service's release binary
// looks stale while the service is still using it. Never descend into protected roots.
fn sweep_dirs(root: &Path, protected: &[PathBuf]) -> Vec<PathBuf> {
    if protected.iter().any(|p| root.starts_with(p)) {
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
            if entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !name.to_str().unwrap_or("").starts_with('.')
            {
                out.extend(sweep_dirs(&path, protected));
            }
        }
    }
    out
}

// ponytail: one retry — Finder can drop a .DS_Store into the tree mid-delete
fn remove_tree(path: &Path) -> io::Result<()> {
    if docker::is_managed_path(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "OrbStack storage is managed by Docker; inspect and manage its objects instead",
        ));
    }
    fs::remove_dir_all(path).or_else(|e| {
        if path.exists() {
            fs::remove_dir_all(path)
        } else {
            Err(e)
        }
    })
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
            phase: Phase::Selecting,
            scan_rx: Some(scan_rx),
            scan_status: "Starting scan...".into(),
            group_mode: GroupMode::ByType,
            collapsed: HashSet::new(),
            view_rows: Vec::new(),
            cursor: 0,
            scroll_offset: 0,
            docker: None,
        }
    }

    fn group_key(&self, dir: &DirInfo) -> String {
        match self.group_mode {
            GroupMode::ByType => dir.dtype.clone(),
            GroupMode::ByFolder => top_folder(&dir.rel_path).to_string(),
        }
    }

    fn scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    fn rebuild_view(&mut self) {
        let row_at_cursor = self.view_rows.get(self.cursor).cloned();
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

        // New scan results reorder rows; keep the cursor on the row it was on
        if let Some(i) = row_at_cursor.and_then(|row| self.view_rows.iter().position(|r| *r == row))
        {
            self.cursor = i;
        } else if !self.view_rows.is_empty() && self.cursor >= self.view_rows.len() {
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
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }

        if need_rebuild {
            self.rebuild_view();
        }
        if finished {
            self.scan_rx = None;
            if self.dirs.is_empty() && self.phase == Phase::Selecting {
                self.phase = Phase::Done;
                self.results
                    .push(("No directories found larger than 50MB".into(), false));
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

    fn inspect_at_cursor(&mut self) -> bool {
        if let Some(ViewRow::Item { dir_idx }) = self.view_rows.get(self.cursor) {
            if docker::is_managed_path(&self.dirs[*dir_idx].path) {
                self.docker = Some(docker::Inspector::new(docker::Target::OrbStack));
                return true;
            }
        }
        false
    }

    fn expand_current(&mut self) {
        if self.inspect_at_cursor() {
            return;
        }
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
            } else if matches!(dir.dtype.as_str(), "build" | "dist")
                && !scan::is_generated_output(&dir.path)
            {
                self.results.push((
                    format!("Skipped {}: output no longer verified", dir.rel_path),
                    false,
                ));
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
    if let Some(inspector) = &app.docker {
        inspector.draw(frame);
        return;
    }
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

    let scanning = app.scanning();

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
    let scan_indicator = if scanning {
        format!(" ◐ {}", app.scan_status)
    } else if app.scan_status.starts_with("Scanned in ") {
        format!(" | {}", app.scan_status)
    } else {
        String::new()
    };
    let mode_label = match app.group_mode {
        GroupMode::ByType => "by type",
        GroupMode::ByFolder => "by folder",
    };
    let docker_note = if app.dirs.iter().any(|d| docker::managed_store(&d.path)) {
        " + Docker usage: inspect"
    } else {
        ""
    };
    let header = Paragraph::new(format!(
        " {} dirs ({}{}) [{}]{}{}",
        app.dirs.len(),
        ByteSize(app.total_size()),
        docker_note,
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
                    let engine_note = if indices
                        .iter()
                        .any(|&i| docker::managed_store(&app.dirs[i].path))
                    {
                        " + engine"
                    } else {
                        ""
                    };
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
                            format!(
                                "  ({} dirs, {}{})",
                                count,
                                ByteSize(group_size),
                                engine_note
                            ),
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
                    let managed = docker::managed_store(&dir.path);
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
                    let bar = if managed {
                        " ".repeat(bar_w)
                    } else {
                        format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled))
                    };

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
                        Span::raw(format!(
                            " {:>9}",
                            if managed {
                                "engine".into()
                            } else {
                                ByteSize(dir.size).to_string()
                            }
                        )),
                        Span::styled(
                            if managed {
                                "      ".into()
                            } else {
                                format!(" {:>5.1}%", pct)
                            },
                            Style::default().fg(Color::DarkGray),
                        ),
                        Span::styled(
                            format!(
                                " {:>5}",
                                dir.age_days
                                    .map(|d| format!("{d}d"))
                                    .unwrap_or_else(|| "-".into())
                            ),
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
                    if !dir.selectable() && !docker::managed_store(&dir.path) {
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
        Phase::Confirming => format!(
            " Delete {} dirs ({})? [y]es / [n]o / [q]uit",
            app.selected_count(),
            ByteSize(app.selected_size())
        ),
        _ => " ↑↓ move | Space sel | ←→ fold/inspect | i inspect | d Docker | Tab group | a/n all/none | Enter go | q quit"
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

// cargo's dep-info files (`<profile>/.fingerprint/*/dep-*`) store each source path as a
// little-endian u32 length followed by the bytes. Absolute paths under `home` or a worktree
// root, but outside the registry and toolchain, belong to the workspace itself. If every one
// was deleted along with its checkout, nothing will ever read this build dir again.
const SOURCE_PATH_SAMPLES: usize = 32;
// Workspaces also live outside home: Paseo worktrees and throwaway review copies.
const SOURCE_ROOTS: [&str; 2] = ["/Volumes/wd/paseo-worktrees", "/private/tmp"];

fn workspace_gone(build_dir: &Path, home: &Path) -> bool {
	let roots: Vec<&Path> = std::iter::once(home)
		.chain(SOURCE_ROOTS.map(Path::new))
		.collect();
	let skip = [home.join(".cargo"), home.join(".rustup")];
	let mut seen = HashSet::new();
	for file in dep_info_files(build_dir) {
		let Ok(bytes) = fs::read(&file) else { return false };
		for root in &roots {
			for source in recorded_paths(&bytes, root) {
				if skip.iter().any(|s| source.starts_with(s)) || !seen.insert(source.clone()) {
					continue;
				}
				if seen.len() >= SOURCE_PATH_SAMPLES || !checkout_deleted(&source) {
					return false;
				}
			}
		}
	}
	!seen.is_empty()
}

fn dep_info_files(build_dir: &Path) -> impl Iterator<Item = PathBuf> {
	fn children(dir: PathBuf) -> impl Iterator<Item = PathBuf> {
		fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
	}
	children(build_dir.to_path_buf())
		.flat_map(|profile| children(profile.join(".fingerprint")))
		.flat_map(children)
		.filter(|p| {
			p.file_name()
				.and_then(|n| n.to_str())
				.is_some_and(|n| n.starts_with("dep-"))
		})
}

// The length prefix rejects a root found in the middle of a longer path
// (`/Volumes/old/Users/m/...`) and keeps paths containing spaces whole.
fn recorded_paths(bytes: &[u8], root: &Path) -> Vec<PathBuf> {
	let needle = root.as_os_str().as_encoded_bytes();
	let mut paths = Vec::new();
	let mut at = 0;
	while let Some(i) = find(&bytes[at..], needle) {
		let start = at + i;
		at = start + needle.len();
		let Some(prefix) = start.checked_sub(4).map(|p| &bytes[p..start]) else { continue };
		let len = u32::from_le_bytes(prefix.try_into().expect("four bytes")) as usize;
		let Some(path) = start.checked_add(len).and_then(|end| bytes.get(start..end)) else {
			continue;
		};
		let path = PathBuf::from(String::from_utf8_lossy(path).into_owned());
		if path.starts_with(root) {
			paths.push(path);
		}
	}
	paths
}

// A missing file proves nothing alone: it may have been renamed in a live checkout, or sit on
// an unmounted volume. Only true when the deepest surviving ancestor is outside any project.
fn checkout_deleted(source: &Path) -> bool {
	for dir in source.ancestors() {
		match fs::symlink_metadata(dir) {
			Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
			Err(_) => return false,
			Ok(_) => {}
		}
		return dir != source
			&& dir != Path::new("/Volumes")
			&& dir.is_dir()
			&& !dir
				.ancestors()
				.any(|d| d.join(".git").exists() || d.join("Cargo.toml").exists());
	}
	false
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

struct Pruned {
    freed: u64,
    gone: usize,
    idle: usize,
}

// Every worktree of a repo gets its own build dir and keeps it after the worktree is
// deleted, so "workspace gone" is the main rule; the idle threshold catches the rest.
// Dropping one costs a rebuild that sccache mostly serves.
fn prune_stale_build_dirs(build_root: &Path, home: &Path, days: u64) -> Pruned {
    let mut pruned = Pruned {
        freed: 0,
        gone: 0,
        idle: 0,
    };
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(days.saturating_mul(86_400))) else {
        return pruned;
    };
    for path in workspace_build_dirs(build_root) {
		// A dir directly under the root is shared by every checkout of a repo (`build/enframe`).
		// Its dep-info names only the last checkout that built, so only the idle rule applies.
		let gone = path.parent() != Some(build_root) && workspace_gone(&path, home);
        if !gone && newest_mtime(&path) >= cutoff {
            continue;
        }
        let size = dir_size(&path);
        if remove_tree(&path).is_ok() {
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
    }
    pruned
}

fn run_cleanup(bin: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("{bin}: {e}"))?;
    if output.status.success() {
        let out = String::from_utf8_lossy(&output.stdout);
        let last = out.lines().rev().find(|l| l.contains("Removed"));
        return Ok(format!(
            "{bin} {}: {}",
            args.join(" "),
            last.unwrap_or("done").trim()
        ));
    }
    let err = String::from_utf8_lossy(&output.stderr);
	if Path::new(bin).ends_with("uv") && output.status.code() == Some(2) && err.contains("Cache is currently in-use") {
		return Ok("uv cache prune: skipped (cache in use)".into());
	}
	let out = String::from_utf8_lossy(&output.stdout);
	let first = err
		.lines()
		.chain(out.lines())
		.find(|line| !line.trim().is_empty())
		.unwrap_or("failed");
    Err(format!(
        "{bin} {}: {} ({})",
        args.join(" "),
        first,
        output.status
    ))
}

fn prune(days: u64) -> bool {
    let home = PathBuf::from(env::var("HOME").unwrap_or_default());
    let root = configured_build_root(&home);
    let pruned = prune_stale_build_dirs(&root, &home, days);
    println!(
        "cargo build-dir {}: {} workspaces gone, {} idle >{days}d, {} freed",
        root.display(),
        pruned.gone,
        pruned.idle,
        ByteSize(pruned.freed)
    );

	#[cfg(unix)]
	if !home.as_os_str().is_empty()
		&& let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
	{
		let removed = worktree_prune::prune(&home, cutoff, &protected_roots());
		println!("Paseo worktree prune: {removed} directories removed");
	}

    let mut ok = true;
    for (bin, args) in [("uv", ["cache", "prune"]), ("pnpm", ["store", "prune"])] {
        match run_cleanup(bin, &args) {
            Ok(line) => println!("{line}"),
            Err(line) => {
                eprintln!("{line}");
                ok = false;
            }
        }
    }
    ok
}

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--prune") {
        let days = args
            .next()
            .and_then(|d| d.parse().ok())
            .unwrap_or(STALE_DAYS);
        if !prune(days) {
            std::process::exit(1);
        }
        return Ok(());
    }

    if first.as_deref() == Some("--version") {
        println!("devclean {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Some(flag) = first.as_deref().filter(|a| a.starts_with('-')) {
        eprintln!(
            "devclean: unknown option {flag}\nusage: devclean [DIR] | --prune [DAYS] | --version"
        );
        std::process::exit(2);
    }

    let root = first
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap());
    let root = match root.canonicalize() {
        Ok(root) if root.is_dir() => root,
        _ => {
            eprintln!("devclean: not a directory: {}", root.display());
            std::process::exit(2);
        }
    };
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
        if let Some(inspector) = &mut app.docker {
            inspector.poll();
        }
        terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if let Some(inspector) = &mut app.docker {
                    if inspector.key(key.code) {
                        app.docker = None;
                    }
                    continue;
                }
                if key.code == KeyCode::Char('d') && app.phase != Phase::Confirming {
                    app.docker = Some(docker::Inspector::new(docker::Target::Current));
                    continue;
                }
                match app.phase {
                    Phase::Selecting => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
                        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
                        KeyCode::Char(' ') => app.toggle_at_cursor(),
                        KeyCode::Char('i') => {
                            app.inspect_at_cursor();
                        }
                        KeyCode::Left | KeyCode::Char('h') => app.collapse_current(),
                        KeyCode::Right | KeyCode::Char('l') => app.expand_current(),
                        KeyCode::Tab => app.cycle_group_mode(),
                        KeyCode::Char('a') => app.select_all(),
                        KeyCode::Char('n') => app.select_none(),
                        KeyCode::Enter => {
                            if app.inspect_at_cursor() {
                                continue;
                            }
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
    // Quitting mid-scan must not leave cargo-sweep or du running without us.
    let _ = Command::new("pkill")
        .args(["-P", &std::process::id().to_string()])
        .status();
    Ok(())
}
