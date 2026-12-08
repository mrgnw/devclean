use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const ARTIFACTS: [&str; 3] = ["node_modules", ".svelte-kit", "target"];
const MAX_ROOT_ENTRIES: usize = 512;
const MAX_SCAN_ENTRIES: usize = 1_000_000;
const MAX_DEPTH: usize = 64;
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn prune(home: &Path, cutoff: SystemTime, protected: &[PathBuf]) -> usize {
	let mut removed = 0;
	for root in [
		home.join(".paseo/worktrees"),
		PathBuf::from("/Volumes/wd/paseo-worktrees"),
	] {
		for path in directories(&root) {
			if linked(&path) {
				removed += prune_checkout(&path, cutoff, protected);
			} else {
				for checkout in directories(&path) {
					removed += prune_checkout(&checkout, cutoff, protected);
				}
			}
		}
	}
	removed
}

fn directories(path: &Path) -> impl Iterator<Item = PathBuf> {
	let is_dir = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
	is_dir
		.then(|| fs::read_dir(path).ok())
		.flatten()
		.into_iter()
		.flatten()
		.take(MAX_ROOT_ENTRIES)
		.filter_map(Result::ok)
		.filter(|entry| {
			entry.file_name() != "Mobile Documents"
				&& entry.file_type().is_ok_and(|kind| kind.is_dir())
		})
		.map(|entry| entry.path())
}

fn linked(path: &Path) -> bool {
	fs::symlink_metadata(path.join(".git")).is_ok_and(|metadata| metadata.is_file())
}

fn git(path: &Path) -> Command {
	let mut command = Command::new("git");
	command
		.current_dir(path)
		.env("GIT_OPTIONAL_LOCKS", "0")
		.env("GIT_TERMINAL_PROMPT", "0")
		.env_remove("GIT_DIR")
		.env_remove("GIT_COMMON_DIR")
		.env_remove("GIT_WORK_TREE")
		.env_remove("GIT_INDEX_FILE")
		.env_remove("GIT_NAMESPACE")
		.stdin(Stdio::null())
		.stderr(Stdio::null());
	command
}

fn git_output(path: &Path, args: &[&str]) -> Option<Vec<u8>> {
	let output = git(path).args(args).output().ok()?;
	output.status.success().then_some(output.stdout)
}

fn clean_head(path: &Path) -> Option<String> {
	let status = git_output(
		path,
		&[
			"status",
			"--porcelain",
			"-z",
			"--untracked-files=normal",
			"--ignore-submodules=none",
		],
	)?;
	if !status.is_empty() {
		return None;
	}
	Some(
		String::from_utf8(git_output(path, &["rev-parse", "--verify", "HEAD"])?)
			.ok()?
			.trim_end()
			.to_owned(),
	)
}

fn remote_tip(path: &Path, remote: &str, branch: &str) -> Option<String> {
	let mut child = git(path)
		.args(["ls-remote", "--exit-code", "--refs", "--", remote, branch])
		.stdout(Stdio::piped())
		.spawn()
		.ok()?;
	let deadline = Instant::now() + REMOTE_TIMEOUT;
	loop {
		match child.try_wait() {
			Ok(Some(status)) if status.success() => break,
			Ok(Some(_)) => return None,
			Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
			_ => {
				let _ = child.kill();
				let _ = child.wait();
				return None;
			}
		}
	}
	let mut output = String::new();
	child
		.stdout
		.take()?
		.take(4096)
		.read_to_string(&mut output)
		.ok()?;
	let (tip, name) = output.trim_end().split_once('\t')?;
	(name == branch
		&& matches!(tip.len(), 40 | 64)
		&& tip.bytes().all(|byte| byte.is_ascii_hexdigit()))
	.then(|| tip.to_owned())
}

fn pushed(path: &Path, head: &str) -> Option<()> {
	let branch = String::from_utf8(git_output(path, &["symbolic-ref", "--quiet", "HEAD"])?).ok()?;
	let info = String::from_utf8(git_output(
		path,
		&[
			"for-each-ref",
			"--format=%(upstream:remotename)%00%(upstream:remoteref)",
			"--",
			branch.trim_end(),
		],
	)?)
	.ok()?;
	let (remote, remote_branch) = info.trim_end().split_once('\0')?;
	if remote.is_empty() || remote == "." || !remote_branch.starts_with("refs/heads/") {
		return None;
	}
	let tip = remote_tip(path, remote, remote_branch)?;
	git_output(path, &["merge-base", "--is-ancestor", head, &tip])?;
	Some(())
}

fn ignored_and_untracked(checkout: &Path, relative: &Path) -> bool {
	let Some(relative) = relative.to_str() else {
		return false;
	};
	git(checkout)
		.args(["check-ignore", "-q", "--", &format!("./{relative}")])
		.status()
		.is_ok_and(|status| status.success())
		&& git_output(
			checkout,
			&["--literal-pathspecs", "ls-files", "-z", "--", relative],
		)
		.is_some_and(|tracked| tracked.is_empty())
}

fn stale_artifacts(path: &Path, cutoff: SystemTime) -> Option<Vec<PathBuf>> {
	let root = fs::symlink_metadata(path).ok()?;
	if !root.is_dir() || root.modified().ok()? >= cutoff {
		return None;
	}
	let mut dirs = vec![(fs::read_dir(path).ok()?, false)];
	let mut candidates = Vec::new();
	let mut remaining = MAX_SCAN_ENTRIES;
	while let Some((entries, inside_artifact)) = dirs.last_mut() {
		let Some(entry) = entries.next() else {
			dirs.pop();
			continue;
		};
		remaining = remaining.checked_sub(1)?;
		let entry = entry.ok()?;
		let name = entry.file_name();
		let inside_artifact = *inside_artifact;
		if name == ".git" && dirs.len() == 1 {
			continue;
		}
		if name == ".git" || name == "Mobile Documents" {
			return None;
		}
		let metadata = entry.metadata().ok()?;
		if metadata.dev() != root.dev() || metadata.modified().ok()? >= cutoff {
			return None;
		}
		if metadata.is_dir() {
			let is_artifact =
				!inside_artifact && name.to_str().is_some_and(|name| ARTIFACTS.contains(&name));
			let inside = inside_artifact || is_artifact;
			if is_artifact {
				candidates.push(entry.path());
			}
			if dirs.len() == MAX_DEPTH {
				return None;
			}
			dirs.push((fs::read_dir(entry.path()).ok()?, inside));
		}
	}
	Some(candidates)
}

fn prune_checkout(path: &Path, cutoff: SystemTime, protected: &[PathBuf]) -> usize {
	if !linked(path)
		|| protected
			.iter()
			.any(|root| path.starts_with(root) || root.starts_with(path))
	{
		return 0;
	}
	let Some(head) = clean_head(path) else {
		return 0;
	};
	let Some(candidates) = stale_artifacts(path, cutoff) else {
		return 0;
	};
	if candidates.is_empty() || pushed(path, &head).is_none() {
		return 0;
	}

	let mut removed = 0;
	for candidate in candidates {
		let relative = candidate
			.strip_prefix(path)
			.expect("candidate belongs to checkout");
		if !ignored_and_untracked(path, relative) || clean_head(path).as_deref() != Some(&head) {
			continue;
		}
		match fs::remove_dir_all(&candidate) {
			Ok(()) => removed += 1,
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => eprintln!("Paseo worktree prune: {}: {error}", candidate.display()),
		}
	}
	removed
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn prunes_only_stale_ignored_artifacts_in_clean_pushed_worktrees() {
		let fixture =
			std::env::temp_dir().join(format!("devclean-worktrees-{}", std::process::id()));
		fs::create_dir(&fixture).unwrap();
		let repo = fixture.join("repo");
		let remote = fixture.join("remote");
		let checkout = fixture.join("checkout");
		let remote_arg = remote.to_str().unwrap();
		let checkout_arg = checkout.to_str().unwrap();

		let run = |path: &Path, args: &[&str]| {
			assert!(git_output(path, args).is_some(), "{args:?}");
		};
		run(&fixture, &["init", "-b", "main", "repo"]);
		run(&fixture, &["init", "--bare", "remote"]);
		run(&repo, &["config", "user.name", "Devclean Test"]);
		run(
			&repo,
			&["config", "user.email", "devclean-test@example.invalid"],
		);
		run(&repo, &["config", "commit.gpgsign", "false"]);
		fs::write(
			repo.join(".gitignore"),
			"node_modules/\n.svelte-kit/\ntarget/\n",
		)
		.unwrap();
		fs::create_dir(repo.join("target")).unwrap();
		fs::write(repo.join("target/tracked"), "tracked").unwrap();
		run(&repo, &["add", ".gitignore"]);
		run(&repo, &["add", "-f", "target/tracked"]);
		run(&repo, &["commit", "-m", "initial"]);
		run(&repo, &["remote", "add", "origin", remote_arg]);
		run(&repo, &["worktree", "add", "-b", "feature", checkout_arg]);
		let artifacts = checkout.join("packages/app/node_modules");
		fs::create_dir_all(&artifacts).unwrap();
		fs::write(artifacts.join("asset"), "generated").unwrap();
		let cutoff = SystemTime::now() + Duration::from_secs(60);

		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 0);
		run(&checkout, &["push", "-u", "origin", "feature"]);
		assert_eq!(prune_checkout(&checkout, SystemTime::UNIX_EPOCH, &[]), 0);

		fs::write(checkout.join("untracked"), "dirty").unwrap();
		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 0);
		fs::remove_file(checkout.join("untracked")).unwrap();
		fs::write(checkout.join("target/tracked"), "dirty").unwrap();
		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 0);
		run(&checkout, &["restore", "target/tracked"]);
		run(&checkout, &["commit", "--allow-empty", "-m", "unpushed"]);
		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 0);
		assert!(artifacts.is_dir());

		run(&checkout, &["push"]);
		run(&remote, &["update-ref", "-d", "refs/heads/feature"]);
		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 0);
		run(&checkout, &["push"]);
		assert_eq!(
			prune_checkout(&checkout, cutoff, std::slice::from_ref(&checkout)),
			0
		);
		assert_eq!(prune_checkout(&checkout, cutoff, &[]), 1);
		assert!(!artifacts.exists());
		assert!(checkout.join("target/tracked").is_file());

		fs::remove_dir_all(&fixture).unwrap();
	}
}
