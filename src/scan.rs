use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::{
    DirInfo, GLOBAL_CACHES, MIN_SIZE_MB, ScanMsg, TARGET_DIRS, configured_build_root, run_tool,
    sweep_dirs,
};

const WORKERS: usize = 4;
const PER_DEVICE: usize = 2;
const QUEUE_CAPACITY: usize = 64;

struct Job<T> {
    device: u64,
    value: T,
}

struct Queue<T> {
    pending: VecDeque<Job<T>>,
    active: HashMap<u64, usize>,
    finished: bool,
}

// Skip over jobs on saturated devices so a large queue on one disk does not
// prevent another disk from making progress. Discovery overlaps measurement;
// the bounded queue keeps memory and the number of du subprocesses predictable.
fn parallel_jobs<T: Send>(
    workers: usize,
    per_device: usize,
    produce: impl FnOnce(&mut dyn FnMut(u64, T)),
    consume: impl Fn(T) + Sync,
) {
    let state = Mutex::new(Queue {
        pending: VecDeque::new(),
        active: HashMap::new(),
        finished: false,
    });
    let ready = Condvar::new();
    thread::scope(|scope| {
        for _ in 0..workers {
            let (state, ready, consume) = (&state, &ready, &consume);
            scope.spawn(move || {
                loop {
                    let job = {
                        let mut queue = state.lock().unwrap();
                        loop {
                            let available = queue.pending.iter().position(|job| {
                                queue.active.get(&job.device).copied().unwrap_or(0) < per_device
                            });
                            if let Some(index) = available {
                                let job = queue.pending.remove(index).unwrap();
                                *queue.active.entry(job.device).or_default() += 1;
                                ready.notify_all();
                                break job;
                            }
                            if queue.finished && queue.pending.is_empty() {
                                return;
                            }
                            queue = ready.wait(queue).unwrap();
                        }
                    };
                    consume(job.value);
                    let mut queue = state.lock().unwrap();
                    *queue.active.get_mut(&job.device).unwrap() -= 1;
                    ready.notify_all();
                }
            });
        }
        produce(&mut |device, value| {
            let mut queue = state.lock().unwrap();
            while queue.pending.len() >= QUEUE_CAPACITY {
                queue = ready.wait(queue).unwrap();
            }
            queue.pending.push_back(Job { device, value });
            ready.notify_all();
        });
        state.lock().unwrap().finished = true;
        ready.notify_all();
    });
}

fn device_id(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).map(|m| m.dev()).unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

fn measure(dir: &mut DirInfo, tx: &mpsc::Sender<ScanMsg>) {
    if crate::docker::managed_store(&dir.path) {
        // Mounted image/container views share data and are expensive to walk.
        // Zero means unknown here; the UI offers the engine's read-only report.
        let _ = tx.send(ScanMsg::Found(dir.clone()));
        return;
    }
    let _ = tx.send(ScanMsg::Scanning(format!(
        "measuring {}",
        dir.path.display()
    )));
    // du normally counts a symlink itself. Resolve only the candidate root;
    // symlinks inside its tree remain unfollowed.
    let path = dir.path.canonicalize().unwrap_or_else(|_| dir.path.clone());
    dir.age_days = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            SystemTime::now()
                .duration_since(t)
                .unwrap_or_default()
                .as_secs()
                / 86_400
        });
    dir.size = dir_size(&path);
    if dir.size >= MIN_SIZE_MB * 1024 * 1024 {
        let _ = tx.send(ScanMsg::Found(dir.clone()));
    }
}

fn cache_candidates(home: &Path, seen: &mut HashSet<PathBuf>) -> Vec<DirInfo> {
    let build_root = configured_build_root(home);
    let caches = GLOBAL_CACHES
        .iter()
        .map(|rel| (home.join(rel), format!("~/{rel}")))
        .chain(std::iter::once((
            build_root.clone(),
            build_root.display().to_string(),
        )));
    caches
        .filter_map(|(path, rel_path)| {
            if !path.is_dir() {
                return None;
            }
            // Cleanup must act on the same directory we measured, retaining the
            // familiar alias only as a display label.
            let path = path.canonicalize().unwrap_or(path);
            if !seen.insert(path.clone()) {
                return None;
            }
            Some(DirInfo {
                path,
                rel_path,
                size: 0,
                dtype: "cache".into(),
                protected: false,
                age_days: None,
            })
        })
        .collect()
}

#[cfg(test)]
fn scan_global_caches(home: &Path, seen: &mut HashSet<PathBuf>, tx: &mpsc::Sender<ScanMsg>) {
    parallel_jobs(
        WORKERS,
        PER_DEVICE,
        |submit| {
            for dir in cache_candidates(home, seen) {
                submit(device_id(&dir.path), dir);
            }
        },
        |mut dir| measure(&mut dir, tx),
    );
}

pub(crate) fn is_generated_output(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if ![
        "package.json",
        "pyproject.toml",
        "setup.py",
        "Cargo.toml",
        "CMakeLists.txt",
        "meson.build",
        "build.gradle",
        "build.gradle.kts",
        "Makefile",
    ]
    .iter()
    .any(|manifest| parent.join(manifest).is_file())
    {
        return false;
    }
    if parent.ancestors().any(|p| p.join(".git").exists()) {
        let ignored = Command::new("git")
            .args(["--no-optional-locks", "check-ignore", "-q", "--", name])
            .current_dir(parent)
            .status()
            .is_ok_and(|s| s.success());
        return ignored
            && Command::new("git")
                .args(["--no-optional-locks", "ls-files", "--", name])
                .current_dir(parent)
                .output()
                .is_ok_and(|o| o.status.success() && o.stdout.is_empty());
    }
    let Ok(rules) = fs::read_to_string(parent.join(".gitignore")) else {
        return false;
    };
    let mut ignored = false;
    for rule in rules.lines().map(str::trim) {
        if rule.starts_with('!') {
            ignored = false;
        } else if rule.trim_start_matches('/').trim_end_matches('/') == name {
            ignored = true;
        }
    }
    ignored
}

fn discover(
    root: &Path,
    protected: &[PathBuf],
    seen: &mut HashSet<PathBuf>,
    submit: &mut dyn FnMut(u64, DirInfo),
    managed_store: impl Fn(&Path) -> bool,
) {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root = canonical_root.as_path();
    let protected: Vec<_> = protected
        .iter()
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()))
        .collect();
    if seen.contains(root) {
        return;
    }
    if managed_store(root) {
        seen.insert(root.to_path_buf());
        submit(
            device_id(root),
            DirInfo {
                path: root.to_path_buf(),
                rel_path: root.display().to_string(),
                size: 0,
                dtype: "docker".into(),
                protected: true,
                age_days: None,
            },
        );
        return;
    }
    let mut stack = vec![root.to_path_buf()];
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
            let name = name.to_str().unwrap_or("");
            let path = entry.path();
            // Cache candidates are already queued, including ordinary visible
            // trees such as Library/Caches/Mozilla.sccache. Do not walk them again.
            if seen.contains(&path) {
                continue;
            }
            let managed = managed_store(&path);
            let candidate = TARGET_DIRS.contains(&name)
                && (!matches!(name, "build" | "dist") || is_generated_output(&path));
            if managed || candidate {
                if !seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
                    continue;
                }
                let rel_path = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .display()
                    .to_string();
                let is_protected = protected
                    .iter()
                    .any(|r| path.starts_with(r) || r.starts_with(&path));
                submit(
                    device_id(&path),
                    DirInfo {
                        path,
                        rel_path,
                        size: 0,
                        dtype: if managed {
                            "docker".into()
                        } else {
                            name.to_owned()
                        },
                        protected: is_protected || managed,
                        age_days: None,
                    },
                );
            } else if !name.starts_with('.') && name != "target" {
                // cargo-sweep owns Rust build artifacts; walking them to find
                // nested project dependencies is both expensive and misleading.
                stack.push(path);
            }
        }
    }
}

fn canonical_home(home: PathBuf) -> PathBuf {
    home.canonicalize().unwrap_or(home)
}

fn sweep(root: &Path, protected: &[PathBuf], tx: &mpsc::Sender<ScanMsg>) {
    if crate::docker::managed_store(root) {
        return;
    }
    let mut exclusions = protected.to_vec();
    exclusions.extend_from_slice(crate::docker::managed_roots());
    for dir in sweep_dirs(root, &exclusions) {
        run_tool(
            "cargo-sweep",
            Command::new("cargo-sweep")
                .args(["sweep", "--recursive", "--time", "10"])
                .arg(&dir),
            tx,
        );
    }
}

pub(crate) fn scan_bg(root: PathBuf, protected: Vec<PathBuf>, tx: mpsc::Sender<ScanMsg>) {
    let start = Instant::now();
    let home = PathBuf::from(env::var("HOME").unwrap_or_default());
    let home = canonical_home(home);
    let protected: Vec<_> = protected.into_iter().map(canonical_home).collect();
    let cloud = crate::cloud_roots(&home);
    if cloud.iter().any(|c| root.starts_with(c)) {
        let _ = tx.send(ScanMsg::Tool(
            format!("Refusing to scan cloud storage: {}", root.display()),
            false,
        ));
        let _ = tx.send(ScanMsg::Done);
        return;
    }
    // Discovery never walks into a tree already in `seen`.
    let mut seen: HashSet<PathBuf> = cloud.iter().cloned().collect();
    let sweep_exclusions = [protected.as_slice(), cloud.as_slice()].concat();
    let build_roots = [configured_build_root(&home), home.join(".cargo/build")]
        .map(|p| p.canonicalize().unwrap_or(p));
    // cargo-sweep runs beside discovery so results appear immediately. Only the
    // build trees it mutates wait for it, so they are measured after the sweep.
    let mut sweep_elapsed = Duration::ZERO;
    thread::scope(|scope| {
        let sweeper = scope.spawn(|| {
            sweep(&root, &sweep_exclusions, &tx);
            start.elapsed()
        });
        parallel_jobs(
            WORKERS,
            PER_DEVICE,
            |submit| {
                let (swept, unswept): (Vec<_>, Vec<_>) = cache_candidates(&home, &mut seen)
                    .into_iter()
                    .map(|mut dir| {
                        dir.protected = protected
                            .iter()
                            .any(|r| dir.path.starts_with(r) || r.starts_with(&dir.path));
                        dir
                    })
                    .partition(|dir| build_roots.iter().any(|b| dir.path.starts_with(b)));
                for dir in unswept {
                    submit(device_id(&dir.path), dir);
                }
                discover(
                    &root,
                    &protected,
                    &mut seen,
                    submit,
                    crate::docker::managed_store,
                );
                sweep_elapsed = sweeper.join().unwrap();
                for dir in swept {
                    submit(device_id(&dir.path), dir);
                }
            },
            |mut dir| measure(&mut dir, &tx),
        );
    });
    let summary = format!(
        "Scanned in {:.1}s (sweep {:.1}s alongside discovery/sizing; {WORKERS} workers, {PER_DEVICE}/filesystem)",
        start.elapsed().as_secs_f64(),
        sweep_elapsed.as_secs_f64(),
    );
    let _ = tx.send(ScanMsg::Scanning(summary.clone()));
    let _ = tx.send(ScanMsg::Tool(summary, true));
    let _ = tx.send(ScanMsg::Done);
}
pub(crate) fn dir_size(path: &Path) -> u64 {
    let (args, unit): (&[&str], u64) = if cfg!(target_os = "macos") {
        (&["-A", "-k", "-s"], 1024)
    } else if cfg!(target_os = "linux") {
        (&["-sb"], 1)
    } else {
        (&[], 1)
    };
    if !args.is_empty()
        && let Ok(output) = Command::new("du").args(args).arg(path).output()
        && output.status.success()
        && let Some(n) = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
    {
        return n.saturating_mul(unit);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = env::temp_dir().join(format!(
                "devclean-scan-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn cloud_exclusions_match_a_canonical_scan_root() {
        let fixture = Fixture::new("home-alias");
        let home = fixture.0.join("home");
        fs::create_dir_all(home.join("Library")).unwrap();
        fs::create_dir_all(home.join("dev")).unwrap();
        fs::create_dir_all(home.join("dev/service")).unwrap();
        let alias = fixture.0.join("alias");
        std::os::unix::fs::symlink(&home, &alias).unwrap();

        let normalized = canonical_home(alias);
        let targets = sweep_dirs(&home.canonicalize().unwrap(), &crate::cloud_roots(&normalized));
        assert_eq!(targets, vec![normalized.join("dev")]);
        let protected_service = canonical_home(fixture.0.join("alias/dev/service"));
        assert!(sweep_dirs(&normalized.join("dev"), &[protected_service]).is_empty());
    }

    #[test]
    fn global_caches_use_injected_home_and_only_emit_large_candidates() {
        let fixture = Fixture::new("caches");
        let home = &fixture.0;
        let cache = home.join(GLOBAL_CACHES[0]);
        fs::create_dir_all(&cache).unwrap();
        // Sparse file: large apparent size without allocating a real cache.
        fs::File::create(cache.join("artifact"))
            .unwrap()
            .set_len(MIN_SIZE_MB * 1024 * 1024)
            .unwrap();
        fs::create_dir_all(home.join(GLOBAL_CACHES[1])).unwrap();
        let (tx, rx) = mpsc::channel();
        scan_global_caches(home, &mut HashSet::new(), &tx);
        drop(tx);
        let dirs: Vec<_> = rx
            .into_iter()
            .filter_map(|msg| match msg {
                ScanMsg::Found(dir) => Some(dir),
                _ => None,
            })
            .collect();
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, cache.canonicalize().unwrap());
        assert_eq!(dirs[0].dtype, "cache");
        assert!(dirs[0].selectable());
        assert_eq!(dirs[0].action(), "rm");
    }

    #[cfg(unix)]
    #[test]
    fn cache_aliases_are_measured_once_using_the_target_size() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new("aliases");
        let home = &fixture.0;
        let actual = home.join("external/build");
        fs::create_dir_all(&actual).unwrap();
        fs::create_dir_all(home.join(".cargo")).unwrap();
        symlink(&actual, home.join(".cargo/build")).unwrap();
        fs::write(
            home.join(".cargo/config.toml"),
            format!(
                "[build]\nbuild-dir = {:?}\n",
                actual.join("{workspace-path-hash}").to_str().unwrap(),
            ),
        )
        .unwrap();
        fs::File::create(actual.join("artifact"))
            .unwrap()
            .set_len(MIN_SIZE_MB * 1024 * 1024)
            .unwrap();
        let mut candidates = cache_candidates(home, &mut HashSet::new());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, actual.canonicalize().unwrap());
        assert_eq!(candidates[0].rel_path, "~/.cargo/build");
        let (tx, rx) = mpsc::channel();
        measure(&mut candidates[0], &tx);
        assert!(candidates[0].size >= MIN_SIZE_MB * 1024 * 1024);
        assert!(rx.try_iter().any(|msg| matches!(msg, ScanMsg::Found(_))));
    }

    #[test]
    fn discovery_skips_build_trees_and_retains_protection() {
        let fixture = Fixture::new("discovery");
        let root = &fixture.0;
        for path in [
            "target/debug/node_modules",
            ".hidden/node_modules",
            "service/node_modules/nested/.git",
            "service/.git",
            "other/.venv",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut dirs = Vec::new();
        discover(
            root,
            &[root.join("service")],
            &mut HashSet::new(),
            &mut |_, dir| dirs.push(dir),
            |_| false,
        );
        dirs.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(dirs.len(), 3);
        assert_eq!(dirs[0].rel_path, "other/.venv");
        assert!(!dirs[0].protected);
        assert_eq!(dirs[1].rel_path, "service/.git");
        assert!(dirs[1].protected && dirs[1].selectable());
        assert_eq!(dirs[2].rel_path, "service/node_modules");
        assert!(dirs[2].protected && !dirs[2].selectable());
    }

    #[test]
    fn discovery_finds_generated_outputs_but_keeps_unverified_sources() {
        let fixture = Fixture::new("outputs");
        let root = &fixture.0;
        for path in [
            "project/.svelte-kit/node_modules",
            "project/.local-build",
            "project/.next",
            "project/.turbo",
            "project/build",
            "project/dist",
            "source/build",
            "source/dist",
            ".stversions/project/.local-build",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        fs::write(root.join("project/package.json"), "{}").unwrap();
        fs::write(root.join("project/.gitignore"), "/build/\n/dist\n").unwrap();
        fs::write(root.join("source/package.json"), "{}").unwrap();
        let mut dirs = Vec::new();
        discover(
            root,
            &[],
            &mut HashSet::new(),
            &mut |_, dir| dirs.push(dir),
            |_| false,
        );
        let mut names: Vec<_> = dirs.into_iter().map(|d| d.rel_path).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "project/.local-build",
                "project/.next",
                "project/.svelte-kit",
                "project/.turbo",
                "project/build",
                "project/dist"
            ]
        );
        fs::write(root.join("project/.gitignore"), "build\n!build\n").unwrap();
        assert!(!is_generated_output(&root.join("project/build")));
    }

    #[test]
    fn generated_output_with_tracked_files_is_not_selectable() {
        let fixture = Fixture::new("tracked");
        let root = &fixture.0;
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("build/source.txt"), "source").unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(git(&["add", "build/source.txt"]).status.success());
        fs::write(root.join(".gitignore"), "/build/\n").unwrap();
        assert!(!is_generated_output(&root.join("build")));
        assert!(
            git(&["rm", "--cached", "-f", "build/source.txt"])
                .status
                .success()
        );
        assert!(is_generated_output(&root.join("build")));
    }

    #[test]
    fn discovery_does_not_revisit_measured_cache_trees() {
        let fixture = Fixture::new("visited");
        let root = fixture.0.canonicalize().unwrap();
        let cache = root.join("Library/Caches/Mozilla.sccache");
        fs::create_dir_all(cache.join("nested/node_modules")).unwrap();
        fs::create_dir_all(root.join("project/node_modules")).unwrap();
        let mut seen = HashSet::from([cache]);
        let mut dirs = Vec::new();
        discover(&root, &[], &mut seen, &mut |_, dir| dirs.push(dir), |_| {
            false
        });
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].rel_path, "project/node_modules");
        // A scan rooted directly at an already measured cache also stops.
        let cache = root.join("Library/Caches/Mozilla.sccache");
        discover(&cache, &[], &mut seen, &mut |_, dir| dirs.push(dir), |_| {
            false
        });
        assert_eq!(dirs.len(), 1);
    }

    #[test]
    fn managed_stores_are_terminal_even_when_they_are_the_scan_root() {
        let fixture = Fixture::new("managed");
        let root = fixture.0.canonicalize().unwrap();
        let managed = root.join("managed");
        fs::create_dir_all(managed.join("volumes/database/node_modules")).unwrap();
        let mut dirs = Vec::new();
        discover(
            &root,
            &[],
            &mut HashSet::new(),
            &mut |_, dir| dirs.push(dir),
            |path| path.starts_with(&managed),
        );
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, managed);
        assert_eq!(dirs[0].dtype, "docker");
        assert!(dirs[0].protected);
        dirs.clear();
        discover(
            &managed,
            &[],
            &mut HashSet::new(),
            &mut |_, dir| dirs.push(dir),
            |path| path.starts_with(&managed),
        );
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, managed);
    }

    #[test]
    fn workers_run_across_devices_without_exceeding_limits() {
        #[derive(Default)]
        struct State {
            active: HashMap<u64, usize>,
            peak: usize,
            peak_per_device: usize,
            completed: usize,
        }
        let state = Mutex::new(State::default());
        let started = Condvar::new();
        parallel_jobs(
            4,
            2,
            |submit| {
                // The first device's queued work must not block the second device.
                for device in [1, 1, 1, 1, 2, 2, 2, 2] {
                    submit(device, device);
                }
            },
            |device| {
                let mut s = state.lock().unwrap();
                let active = s.active.entry(device).or_default();
                *active += 1;
                let count = *active;
                s.peak_per_device = s.peak_per_device.max(count);
                s.peak = s.peak.max(s.active.values().sum());
                started.notify_all();
                let (mut s, _) = started
                    .wait_timeout_while(s, Duration::from_secs(2), |s| s.peak < 4)
                    .unwrap();
                *s.active.get_mut(&device).unwrap() -= 1;
                s.completed += 1;
            },
        );
        let s = state.lock().unwrap();
        assert_eq!(s.completed, 8);
        assert_eq!(s.peak, 4, "independent devices should use all four workers");
        assert_eq!(s.peak_per_device, 2);
    }

    #[test]
    fn bounded_queue_drains_every_job() {
        let count = AtomicUsize::new(0);
        parallel_jobs(
            4,
            2,
            |submit| {
                for index in 0..QUEUE_CAPACITY * 4 {
                    submit((index % 3) as u64, index);
                }
            },
            |_| {
                count.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(count.load(Ordering::Relaxed), QUEUE_CAPACITY * 4);
    }

    #[test]
    fn concurrent_sizing_matches_serial_on_disk_fixture() {
        let fixture = Fixture::new("sizes");
        let mut dirs = Vec::new();
        for index in 0..8 {
            let path = fixture.0.join(index.to_string());
            fs::create_dir_all(path.join("nested")).unwrap();
            for file in 0..64 {
                fs::write(path.join("nested").join(file.to_string()), [0u8; 1024]).unwrap();
            }
            dirs.push(path);
        }
        let start = Instant::now();
        let expected: Vec<_> = dirs.iter().map(|path| dir_size(path)).collect();
        let serial_elapsed = start.elapsed();
        let actual = Mutex::new(vec![0; dirs.len()]);
        let start = Instant::now();
        parallel_jobs(
            WORKERS,
            PER_DEVICE,
            |submit| {
                for (index, path) in dirs.iter().enumerate() {
                    submit(device_id(path), (index, path));
                }
            },
            |(index, path)| {
                let size = dir_size(path);
                actual.lock().unwrap()[index] = size;
            },
        );
        let parallel_elapsed = start.elapsed();
        assert_eq!(*actual.lock().unwrap(), expected);
        eprintln!(
            "512-file fixture, identical sizes: serial {serial_elapsed:?}, parallel {parallel_elapsed:?}"
        );
    }
}
