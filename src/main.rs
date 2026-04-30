mod cli;
mod config;
mod scan;
mod ui;

use clap::Parser;
use cli::{Cli, Command};
use config::{
    ENV_DEFAULT_SCAN_DIR, ENV_DEFAULT_SCAN_DIR_COMPAT, config_path, expand_home, load_config,
};
use scan::{find_artifacts, gather_entries};
use std::env;
use std::path::{Path, PathBuf};
use ui::{display_path, prompt_to_configure_root};

fn canonicalize_root(path: &Path) -> Result<PathBuf, String> {
    let root = path
        .canonicalize()
        .map_err(|_| format!("{} is not a directory", display_path(path)))?;

    if !root.is_dir() {
        return Err(format!("{} is not a directory", display_path(&root)));
    }

    Ok(root)
}

fn resolve_root(
    scan: &cli::ScanArgs,
    config: &config::Config,
    config_path: &Path,
) -> Result<PathBuf, String> {
    let raw_root = if let Some(root) = &scan.root {
        root.clone()
    } else if let Ok(root) = env::var(ENV_DEFAULT_SCAN_DIR) {
        root
    } else if let Ok(root) = env::var(ENV_DEFAULT_SCAN_DIR_COMPAT) {
        root
    } else if let Some(root) = &config.default_scan_dir {
        root.clone()
    } else {
        return match prompt_to_configure_root(config_path)? {
            Some(root) => canonicalize_root(&root),
            None => Err("No scan directory configured".into()),
        };
    };

    canonicalize_root(&expand_home(&raw_root))
}

fn main() {
    let cli = Cli::parse();
    let config_path = match config_path() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
    };

    if let Some(Command::Init(args)) = &cli.command {
        if let Err(err) = ui::run_init(
            &config_path,
            args.root.clone(),
            args.exclude_names.clone(),
            args.force,
            args.print,
        ) {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
        return;
    }

    let config = match load_config(&config_path) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
    };
    let root = match resolve_root(&cli.scan, &config, &config_path) {
        Ok(root) => root,
        Err(err) => {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
    };

    let mut exclude_names = config.exclude_names.clone();
    exclude_names.extend(cli.scan.exclude_names.clone());

    let artifacts = find_artifacts(&root, &cli.scan.types, &exclude_names);
    if artifacts.is_empty() {
        println!("No build artifacts found.");
        return;
    }

    let mut entries = gather_entries(&artifacts, &root, cli.scan.days);
    if cli.scan.stale {
        entries.retain(|e| e.stale);
    }

    if entries.is_empty() {
        println!("No matching artifacts found.");
        return;
    }

    if cli.scan.delete {
        ui::delete_entries(&entries, cli.scan.force);
    } else {
        ui::print_scan_report(&root, &entries, cli.scan.stale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ScanArgs;
    use crate::config::Config;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("devclean-{}-{}", name, nanos));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn resolve_root_prefers_cli_over_config() {
        let config_dir = temp_dir("config");
        let cli_dir = temp_dir("cli");
        let config_path = temp_dir("cfg").join("config.toml");
        let scan = ScanArgs {
            root: Some(cli_dir.display().to_string()),
            ..Default::default()
        };
        let config = Config {
            default_scan_dir: Some(config_dir.display().to_string()),
            exclude_names: Vec::new(),
        };

        let resolved = resolve_root(&scan, &config, &config_path).unwrap();
        assert_eq!(resolved, cli_dir.canonicalize().unwrap());
        let _ = fs::remove_dir_all(config_dir);
        let _ = fs::remove_dir_all(cli_dir);
        let _ = fs::remove_dir_all(config_path.parent().unwrap());
    }
}
