# /// script
# requires-python = ">=3.14"
# dependencies = []
# ///

import argparse
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path


def parse_args():
	parser = argparse.ArgumentParser(prog="dev-clean", description="Clean build artifacts in dev projects")
	parser.add_argument("--root", type=Path, default=Path.home() / "dev", help="Root directory to scan")
	parser.add_argument("--delete", action="store_true", help="Actually delete directories")
	parser.add_argument("--stale", action="store_true", help="Only target dirs in projects inactive > N days")
	parser.add_argument("--days", type=int, default=14, help="Stale threshold in days")
	parser.add_argument("--type", dest="types", action="append", choices=["target", "node_modules", "venv"], help="Filter by type (can repeat)")
	return parser.parse_args()


def find_artifacts(root: Path, type_filter: list[str] | None) -> list[Path]:
	result = subprocess.run(
		["fd", "-t", "d", r"^(target|node_modules|\.venv)$", str(root), "--hidden", "--prune"],
		capture_output=True, text=True,
	)
	paths = [Path(line) for line in result.stdout.strip().splitlines() if line]

	if type_filter:
		mapped = set()
		for t in type_filter:
			mapped.add(".venv" if t == "venv" else t)
		paths = [p for p in paths if p.name in mapped]

	return paths


def get_size_kb(path: Path) -> int:
	result = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True)
	try:
		return int(result.stdout.split()[0])
	except (IndexError, ValueError):
		return 0


def is_stale(project_root: Path, days: int) -> bool:
	result = subprocess.run(
		["fd", "-t", "f", "--changed-within", f"{days}d", ".", str(project_root), "--max-results", "1"],
		capture_output=True, text=True,
	)
	return result.stdout.strip() == ""


def format_size(kb: int) -> str:
	if kb >= 1_000_000:
		return f"{kb / 1_000_000:.1f} GB"
	if kb >= 1_000:
		return f"{kb / 1_000:.0f} MB"
	return f"{kb:.0f} KB"


def time_ago(path: Path) -> str:
	try:
		result = subprocess.run(
			["fd", "-t", "f", ".", str(path), "--max-results", "1", "-x", "stat", "-f", "%m"],
			capture_output=True, text=True,
		)
		timestamps = [int(line) for line in result.stdout.strip().splitlines() if line]
		if not timestamps:
			return "unknown"
	except (ValueError, subprocess.SubprocessError):
		return "unknown"

	mtime = path.stat().st_mtime
	for child in path.rglob("*"):
		try:
			t = child.stat().st_mtime
			if t > mtime:
				mtime = t
		except OSError:
			continue

	now = datetime.now(timezone.utc).timestamp()
	delta_days = int((now - mtime) / 86400)

	if delta_days == 0:
		return "today"
	if delta_days == 1:
		return "1 day ago"
	return f"{delta_days} days ago"


def last_modified_days(path: Path) -> int:
	mtime = path.stat().st_mtime
	for child in path.rglob("*"):
		try:
			t = child.stat().st_mtime
			if t > mtime:
				mtime = t
		except OSError:
			continue
	now = datetime.now(timezone.utc).timestamp()
	return int((now - mtime) / 86400)


def main():
	args = parse_args()
	root = args.root.expanduser().resolve()

	if not root.is_dir():
		print(f"Error: {root} is not a directory", file=sys.stderr)
		sys.exit(1)

	artifacts = find_artifacts(root, args.types)
	if not artifacts:
		print("No build artifacts found.")
		return

	entries = []
	for artifact in artifacts:
		project = artifact.parent
		project_name = str(project.relative_to(root))
		size_kb = get_size_kb(artifact)
		stale = is_stale(project, args.days)
		entries.append({
			"path": artifact,
			"type": artifact.name + "/",
			"project": project_name,
			"size_kb": size_kb,
			"stale": stale,
		})

	entries.sort(key=lambda e: e["size_kb"], reverse=True)

	if args.stale:
		entries = [e for e in entries if e["stale"]]

	if not entries:
		print("No matching artifacts found.")
		return

	if args.delete:
		total_freed = 0
		for e in entries:
			print(f"Removing {e['type']:<16} {e['project']:<30} {format_size(e['size_kb']):>10}")
			shutil.rmtree(e["path"])
			total_freed += e["size_kb"]
		print(f"\nFreed {format_size(total_freed)} across {len(entries)} directories")
	else:
		display_root = f"~/{root.relative_to(Path.home())}" if root != Path.home() else "~"
		header = f"Build artifacts in {display_root}"
		print(f"\n{header}")
		print("=" * len(header))
		print()
		print(f"  {'TYPE':<16}{'PROJECT':<30}{'SIZE':>10}    {'LAST ACTIVE'}")

		stale_count = 0
		for e in entries:
			ago = time_ago(e["path"])
			stale_marker = "  *stale" if e["stale"] else ""
			if e["stale"]:
				stale_count += 1
			print(f"  {e['type']:<16}{e['project']:<30}{format_size(e['size_kb']):>10}    {ago}{stale_marker}")

		total_kb = sum(e["size_kb"] for e in entries)
		print()
		stale_info = f" ({stale_count} stale)" if stale_count else ""
		print(f"  Total: {format_size(total_kb)} across {len(entries)} directories{stale_info}")
		print()
		if stale_count:
			print(f"  To delete stale only:  dev-clean --delete --stale")
		print(f"  To delete all:         dev-clean --delete")
		print()


if __name__ == "__main__":
	main()
