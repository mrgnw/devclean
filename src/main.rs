use clap::Parser;
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

const ARTIFACT_NAMES: &[&str] = &["target", "node_modules", ".venv"];

#[derive(Parser)]
#[command(name = "devclean", about = "Clean build artifacts in dev projects")]
struct Cli {
	#[arg(long, default_value_t = default_root())]
	root: String,

	#[arg(long, help = "Actually delete (skips dirs modified <24h)")]
	delete: bool,

	#[arg(long, help = "Delete even recently modified dirs")]
	force: bool,

	#[arg(long, help = "Only target projects inactive > N days")]
	stale: bool,

	#[arg(long, default_value_t = 14, help = "Stale threshold in days")]
	days: u64,

	#[arg(long = "type", value_name = "TYPE", help = "Filter: target, node_modules, venv (can repeat)")]
	types: Vec<String>,
}

fn default_root() -> String {
	let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
	format!("{}/dev", home)
}

struct Entry {
	path: PathBuf,
	type_name: String,
	project: String,
	size_bytes: u64,
	mtime_secs: f64,
	stale: bool,
}

fn now_secs() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap()
		.as_secs_f64()
}

fn find_artifacts(root: &Path, type_filter: &[String]) -> Vec<PathBuf> {
	let filter_names: Option<Vec<&str>> = if type_filter.is_empty() {
		None
	} else {
		Some(
			type_filter
				.iter()
				.map(|t| match t.as_str() {
					"venv" => ".venv",
					other => other,
				})
				.collect(),
		)
	};

	let mut results = Vec::new();
	let walker = WalkDir::new(root).min_depth(1).into_iter();

	for entry in walker.filter_entry(|e| {
		if !e.file_type().is_dir() {
			return false;
		}
		let name = e.file_name().to_str().unwrap_or("");
		if name == ".git" {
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

fn dir_size(path: &Path) -> u64 {
	WalkDir::new(path)
		.into_iter()
		.filter_map(|e| e.ok())
		.filter(|e| e.file_type().is_file())
		.filter_map(|e| e.metadata().ok())
		.map(|m| m.len())
		.sum()
}

fn dir_mtime_secs(path: &Path) -> f64 {
	fs::metadata(path)
		.and_then(|m| m.modified())
		.map(|t| t.duration_since(UNIX_EPOCH).unwrap().as_secs_f64())
		.unwrap_or(0.0)
}

fn is_stale(project_root: &Path, days: u64) -> bool {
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

fn format_size(bytes: u64) -> String {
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

fn time_ago(mtime_secs: f64) -> String {
	let delta_days = ((now_secs() - mtime_secs) / 86400.0) as i64;
	match delta_days {
		0 => "today".into(),
		1 => "1 day ago".into(),
		n => format!("{} days ago", n),
	}
}

fn gather_entry(artifact: &Path, root: &Path, stale_days: u64) -> Entry {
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

fn display_root_str(root: &Path) -> String {
	if let Ok(home) = std::env::var("HOME") {
		let home_path = Path::new(&home);
		if let Ok(rel) = root.strip_prefix(home_path) {
			return format!("~/{}", rel.display());
		}
	}
	root.display().to_string()
}

fn main() {
	let cli = Cli::parse();
	let root = PathBuf::from(&cli.root).canonicalize().unwrap_or_else(|_| {
		eprintln!("Error: {} is not a directory", cli.root);
		std::process::exit(1);
	});

	if !root.is_dir() {
		eprintln!("Error: {} is not a directory", root.display());
		std::process::exit(1);
	}

	let artifacts = find_artifacts(&root, &cli.types);
	if artifacts.is_empty() {
		println!("No build artifacts found.");
		return;
	}

	let mut entries: Vec<Entry> = artifacts
		.par_iter()
		.map(|a| gather_entry(a, &root, cli.days))
		.collect();

	entries.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));

	if cli.stale {
		entries.retain(|e| e.stale);
	}

	if entries.is_empty() {
		println!("No matching artifacts found.");
		return;
	}

	let now = now_secs();

	if cli.delete {
		let mut total_freed: u64 = 0;
		let mut skipped = 0usize;
		let total = entries.len();

		for e in &entries {
			let age_hours = (now - e.mtime_secs) / 3600.0;
			if age_hours < 24.0 && !cli.force {
				println!(
					"  Skipping {:<16} {:<30} {:>10}    (modified {:.0}h ago)",
					e.type_name, e.project, format_size(e.size_bytes), age_hours
				);
				skipped += 1;
				continue;
			}
			println!(
				"  Removing {:<16} {:<30} {:>10}",
				e.type_name, e.project, format_size(e.size_bytes)
			);
			if let Err(err) = fs::remove_dir_all(&e.path) {
				eprintln!("  Error removing {}: {}", e.path.display(), err);
				continue;
			}
			total_freed += e.size_bytes;
		}
		println!(
			"\nFreed {} across {} directories",
			format_size(total_freed),
			total - skipped
		);
		if skipped > 0 {
			println!(
				"Skipped {} directories modified in the last 24h (use --force to override)",
				skipped
			);
		}
	} else {
		let header = format!("Build artifacts in {}", display_root_str(&root));
		println!("\n{}", header);
		println!("{}", "=".repeat(header.len()));
		println!();
		println!("  {:<16}{:<30}{:>10}    {}", "TYPE", "PROJECT", "SIZE", "LAST MODIFIED");

		let mut stale_count = 0usize;
		let mut recent_count = 0usize;

		for e in &entries {
			let age_hours = (now - e.mtime_secs) / 3600.0;
			let marker = if e.stale {
				stale_count += 1;
				"  *stale"
			} else if age_hours < 24.0 {
				recent_count += 1;
				"  *recent"
			} else {
				""
			};
			println!(
				"  {:<16}{:<30}{:>10}    {}{}",
				e.type_name, e.project, format_size(e.size_bytes), time_ago(e.mtime_secs), marker
			);
		}

		let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
		println!();

		let mut info_parts = Vec::new();
		if recent_count > 0 {
			info_parts.push(format!("{} recent", recent_count));
		}
		if stale_count > 0 {
			info_parts.push(format!("{} stale", stale_count));
		}
		let info = if info_parts.is_empty() {
			String::new()
		} else {
			format!(" ({})", info_parts.join(", "))
		};

		println!(
			"  Total: {} across {} directories{}",
			format_size(total_bytes),
			entries.len(),
			info
		);
		println!();
		if stale_count > 0 {
			println!("  devclean --delete --stale");
		}
		println!("  devclean --delete");
		if recent_count > 0 {
			println!("  devclean --delete --force");
		}
		println!();
	}
}
