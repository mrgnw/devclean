use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

pub const ARTIFACT_NAMES: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    ".svelte-kit",
    ".wrangler",
    "build",
    "dist",
];

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub type_name: String,
    pub project: String,
    pub size_bytes: u64,
    pub mtime_secs: f64,
    pub stale: bool,
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

pub fn normalize_type_name(type_name: &str) -> &str {
    match type_name {
        "venv" => ".venv",
        "svelte-kit" => ".svelte-kit",
        "wrangler" => ".wrangler",
        other => other,
    }
}

pub fn find_artifacts(
    root: &Path,
    type_filter: &[String],
    exclude_names: &[String],
) -> Vec<PathBuf> {
    let filter_names: Option<Vec<&str>> = if type_filter.is_empty() {
        None
    } else {
        Some(type_filter.iter().map(|t| normalize_type_name(t)).collect())
    };
    let exclude_names: Vec<&str> = exclude_names.iter().map(String::as_str).collect();

    let mut results = Vec::new();
    let walker = WalkDir::new(root).min_depth(1).into_iter();

    for entry in walker.filter_entry(|e| {
        if !e.file_type().is_dir() {
            return false;
        }
        let name = e.file_name().to_str().unwrap_or("");
        if name == ".git" || exclude_names.contains(&name) {
            return false;
        }
        true
    }) {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_str().unwrap_or("");
        if !ARTIFACT_NAMES.contains(&name) {
            continue;
        }
        let path = entry.path().to_path_buf();
        if let Some(ref names) = filter_names {
            if !names.contains(&name) {
                continue;
            }
        }
        results.push(path);
    }

    results
}

pub fn dir_size(path: &Path) -> u64 {
    WalkDir::new(path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn dir_mtime_secs(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t.duration_since(UNIX_EPOCH).unwrap().as_secs_f64())
        .unwrap_or(0.0)
}

pub fn is_stale(project_root: &Path, days: u64) -> bool {
    let threshold = now_secs() - (days as f64 * 86400.0);

    for entry in WalkDir::new(project_root).into_iter().filter_entry(|e| {
        let name = e.file_name().to_str().unwrap_or("");
        if ARTIFACT_NAMES.contains(&name) || name == ".git" {
            return false;
        }
        true
    }) {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(mtime) = meta.modified() {
                let secs = mtime.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
                if secs > threshold {
                    return false;
                }
            }
        }
    }
    true
}

pub fn gather_entries(artifacts: &[PathBuf], root: &Path, stale_days: u64) -> Vec<Entry> {
    let mut entries: Vec<Entry> = artifacts
        .par_iter()
        .map(|artifact| gather_entry(artifact, root, stale_days))
        .collect();
    entries.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    entries
}

pub fn gather_entry(artifact: &Path, root: &Path, stale_days: u64) -> Entry {
    let project = artifact.parent().unwrap_or(artifact);
    let project_rel = project
        .strip_prefix(root)
        .unwrap_or(project)
        .to_string_lossy()
        .to_string();

    Entry {
        path: artifact.to_path_buf(),
        type_name: format!("{}/", artifact.file_name().unwrap().to_str().unwrap()),
        project: project_rel,
        size_bytes: dir_size(artifact),
        mtime_secs: dir_mtime_secs(artifact),
        stale: is_stale(project, stale_days),
    }
}

pub fn format_size(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    let mb = kb / 1024.0;
    let gb = mb / 1024.0;
    if gb >= 1.0 {
        format!("{:.1} GB", gb)
    } else if mb >= 1.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{:.0} KB", kb)
    }
}

pub fn time_ago(mtime_secs: f64) -> String {
    let delta_days = ((now_secs() - mtime_secs) / 86400.0) as i64;
    match delta_days {
        0 => "today".into(),
        1 => "1 day ago".into(),
        n => format!("{} days ago", n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_cli_aliases() {
        assert_eq!(normalize_type_name("venv"), ".venv");
        assert_eq!(normalize_type_name("svelte-kit"), ".svelte-kit");
        assert_eq!(normalize_type_name("wrangler"), ".wrangler");
        assert_eq!(normalize_type_name("dist"), "dist");
    }

    #[test]
    fn excludes_named_directories_from_scan() {
        let root = tempfile::tempdir().unwrap();
        let skipped = root.path().join(".stversions").join("target");
        let kept = root.path().join("app").join("target");
        std::fs::create_dir_all(&skipped).unwrap();
        std::fs::create_dir_all(&kept).unwrap();

        let entries = find_artifacts(
            root.path(),
            &Vec::<String>::new(),
            &[".stversions".to_string()],
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], kept);
    }
}
