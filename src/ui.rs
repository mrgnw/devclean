use crate::config::{
    Config, ENV_DEFAULT_SCAN_DIR, default_scan_dir_suggestion, expand_home, home_dir, save_config,
};
use crate::scan::{Entry, format_size, time_ago};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub fn prompt(message: &str) -> Result<String, String> {
    print!("{}", message);
    io::stdout()
        .flush()
        .map_err(|err| format!("Failed to flush stdout: {}", err))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|err| format!("Failed to read input: {}", err))?;
    Ok(input.trim().to_string())
}

pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn display_path(path: &Path) -> String {
    if let Some(home) = home_dir() {
        if let Ok(rel) = path.strip_prefix(&home) {
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

pub fn print_root_help(config_path: &Path) {
    eprintln!("No scan directory configured.");
    eprintln!("Pass --root DIR for this run.");
    eprintln!("Set {} to a default directory.", ENV_DEFAULT_SCAN_DIR);
    eprintln!("Or set default_scan_dir in {}.", display_path(config_path));
}

pub fn prompt_to_configure_root(config_path: &Path) -> Result<Option<PathBuf>, String> {
    if !is_interactive() {
        print_root_help(config_path);
        return Ok(None);
    }

    println!("No default scan directory configured.");
    println!("You can pass --root DIR for this run.");
    println!("You can set {} in your environment.", ENV_DEFAULT_SCAN_DIR);
    println!(
        "You can also set default_scan_dir in {}.",
        display_path(config_path)
    );

    let reply = prompt("Save a default scan directory now? [y/N] ")?;
    let wants_save = matches!(reply.to_lowercase().as_str(), "y" | "yes");
    if !wants_save {
        println!("No changes made.");
        return Ok(None);
    }

    let suggestion = default_scan_dir_suggestion();
    let entered = prompt(&format!("Directory to scan [{}]: ", suggestion))?;
    let chosen = if entered.is_empty() {
        suggestion
    } else {
        entered
    };
    let chosen_path = expand_home(&chosen);

    if !chosen_path.is_dir() {
        return Err(format!("{} is not a directory", display_path(&chosen_path)));
    }

    let config = Config {
        default_scan_dir: Some(chosen_path.display().to_string()),
        exclude_names: Vec::new(),
    };

    match save_config(config_path, &config) {
        Ok(()) => println!("Saved default_scan_dir to {}.", display_path(config_path)),
        Err(err) => eprintln!("{}", err),
    }

    Ok(Some(chosen_path))
}

pub fn run_init(
    config_path: &Path,
    root: Option<String>,
    exclude_names: Vec<String>,
    force: bool,
    print: bool,
) -> Result<(), String> {
    let current = crate::config::load_config(config_path)?;

    if print {
        println!("config: {}", display_path(config_path));
        match current.default_scan_dir {
            Some(path) => println!("default_scan_dir: {}", path),
            None => println!("default_scan_dir: <not set>"),
        }
        if current.exclude_names.is_empty() {
            println!("exclude_names: <none>");
        } else {
            println!("exclude_names: {}", current.exclude_names.join(", "));
        }
        return Ok(());
    }

    let chosen = if let Some(root) = root {
        root
    } else if is_interactive() {
        let suggestion = current
            .default_scan_dir
            .clone()
            .unwrap_or_else(default_scan_dir_suggestion);
        let entered = prompt(&format!("Default scan directory [{}]: ", suggestion))?;
        if entered.is_empty() {
            suggestion
        } else {
            entered
        }
    } else {
        return Err("Pass --root DIR or run interactively".into());
    };

    if current.default_scan_dir.is_some() && !force {
        return Err(format!(
            "A default scan directory is already set in {}. Re-run with --force to replace it.",
            display_path(config_path)
        ));
    }

    let path = expand_home(&chosen);
    if !path.is_dir() {
        return Err(format!("{} is not a directory", display_path(&path)));
    }

    let resolved_excludes = if exclude_names.is_empty() {
        current.exclude_names.clone()
    } else {
        exclude_names
    };

    let config = Config {
        default_scan_dir: Some(path.display().to_string()),
        exclude_names: resolved_excludes,
    };
    save_config(config_path, &config)?;
    println!("Saved default_scan_dir to {}.", display_path(config_path));
    Ok(())
}

pub fn print_scan_report(root: &Path, entries: &[Entry], stale_mode: bool) {
    let header = format!("Build artifacts in {}", display_path(root));
    println!("\n{}", header);
    println!("{}", "=".repeat(header.len()));
    println!();
    println!(
        "  {:<16}{:<30}{:>10}    {}",
        "TYPE", "PROJECT", "SIZE", "LAST MODIFIED"
    );

    let now = crate::scan::now_secs();
    let mut stale_count = 0usize;
    let mut recent_count = 0usize;

    for e in entries {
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
            e.type_name,
            e.project,
            format_size(e.size_bytes),
            time_ago(e.mtime_secs),
            marker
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
    if stale_mode && stale_count > 0 {
        println!("  devclean --delete --stale");
    } else if stale_count > 0 {
        println!("  devclean --delete --stale");
    }
    println!("  devclean --delete");
    if recent_count > 0 {
        println!("  devclean --delete --force");
    }
    println!();
}

pub fn delete_entries(entries: &[Entry], force: bool) {
    let now = crate::scan::now_secs();
    let mut total_freed: u64 = 0;
    let mut skipped = 0usize;
    let total = entries.len();

    for e in entries {
        let age_hours = (now - e.mtime_secs) / 3600.0;
        if age_hours < 24.0 && !force {
            println!(
                "  Skipping {:<16} {:<30} {:>10}    (modified {:.0}h ago)",
                e.type_name,
                e.project,
                format_size(e.size_bytes),
                age_hours
            );
            skipped += 1;
            continue;
        }
        println!(
            "  Removing {:<16} {:<30} {:>10}",
            e.type_name,
            e.project,
            format_size(e.size_bytes)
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
}
