# devclean

Terminal UI that finds and removes large dev directories, plus a `--prune` mode for a nightly cache cleanup.

> [!NOTE]
> This project was built with heavy LLM assistance and should be considered proof-of-concept. Contributions are welcome, but I can't guarantee the accuracy of the code or that I will continue to maintain it. If there are any mistakes in attribution or anything else, please let me know.

## TUI

```sh
devclean [ROOT]
```

`ROOT` defaults to the current directory. The scan lists these directories of 50 MB or more, with sizes, grouped by type or folder:

- `node_modules`, `.venv`, `.git`, `docker`
- Build output: `.svelte-kit`, `.local-build`, `.next`, `.turbo`, and `build` / `dist` when verified as ignored outputs of a project with a build manifest.
- Home caches: `~/.cargo/build` (or the `[build] build-dir` from `~/.cargo/config.toml`), `~/.cargo/registry/cache`, `~/.cargo/registry/src`, `~/Library/Caches/Mozilla.sccache`

Before listing, it runs `cargo-sweep sweep --recursive --time 10` over `ROOT`, skipping protected roots.

Selected items are removed after a confirm prompt. `.git` entries are garbage-collected (`git gc --aggressive --prune`) instead of deleted. After deleting `node_modules` it runs `pnpm store prune`; after deleting `.venv` it runs `uv cache prune`.

Each measured directory shows its own modification age in days. This is a useful selection hint, but it does not prove that a project is inactive. `build` and `dist` are checked again before removal; source directories and tracked files are not considered verified build outputs. These additional directories are interactive-only and are not included in the nightly `--prune` job.

OrbStack's Docker storage is inspect-only (`i` or `d`); devclean never deletes it.

## What it protects

- Anything under a root listed as `[namespaces.<name>].dir` in `~/.config/pitchfork/config.toml` (plus the roots in the older `~/.config/kagaya/projects.toml`, still read). Items there show `in use` and cannot be selected. Their `.git` can still be garbage-collected. A root equal to `$HOME` is ignored.
- Those same roots are skipped by `cargo-sweep`.
- Cargo build dirs of workspaces that still exist and were touched within the last 14 days (`--prune`).

## `--prune`

```sh
devclean --prune [DAYS]
```

`DAYS` defaults to 14. No TUI. It:

1. Deletes per-workspace cargo build dirs whose source workspace no longer exists, or whose newest file is older than `DAYS` days. A dir with no readable workspace paths, one shared by several checkouts, or one whose sources sit on an unmounted volume is only removed when idle.
2. Cleans ignored, untracked `node_modules`, `.svelte-kit`, and `target` directories in linked Git worktrees under `~/.paseo/worktrees` and `/Volumes/wd/paseo-worktrees`. The whole checkout must be older than `DAYS`, clean, outside protected roots, and fully pushed to its upstream. If the upstream cannot be checked, the checkout is kept.
3. Runs `uv cache prune`, which waits for uv's cache lock. The nightly job waits up to an hour (`UV_LOCK_TIMEOUT`), then skips until the next run.
4. Runs `pnpm store prune`.

It prints one line per step. It exits 1 if `uv` or `pnpm` fails or is not on `PATH`; the build-dir step never sets the exit code.

## Install

```sh
cargo install --path . --locked
```

This places the binary at `~/.cargo/bin/devclean`. The checkout keeps it current with a `post-merge` git hook (`.git/hooks/post-merge`, not tracked in the repo) that runs the same `cargo install` after every merge or pull while on `main`.

## Nightly job (launchd)

[`com.devclean.prune.plist`](com.devclean.prune.plist) runs `~/.cargo/bin/devclean --prune` daily at 03:00, niced and with low-priority I/O. `RunAtLoad` is false.

The repo copy is the source; launchd reads the installed copy. After editing, copy it and reload:

```sh
PLIST=com.devclean.prune.plist
cp "$PLIST" ~/Library/LaunchAgents/com.devclean.prune.plist
launchctl bootout gui/$(id -u)/com.devclean.prune
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.devclean.prune.plist
```

Logs (the directory must exist, or launchd cannot open them):

- `~/.local/state/devclean/prune.log`: stdout
- `~/.local/state/devclean/prune.err.log`: stderr; `uv`/`pnpm` failures land here

### Why the plist sets `PATH`

launchd gives jobs a minimal `PATH` that cannot find `uv` or `pnpm`. The plist lists:

- `~/.local/bin`: `uv`
- `~/.local/share/fnm/aliases/default/bin`: `node`
- `/opt/homebrew/bin`: `pnpm`

The plist sets the working directory to the home folder so pnpm can write its store-discovery probe. Jobs launched from `/` fail that probe.

If the Node manager or its default alias directory changes, update that `PATH` in the plist and reinstall it as above. Otherwise `--prune` exits 1 every night.

### Test

The worktree safety test uses a temporary repository and remote. Run the test suite with:

```sh
cargo test
```

## License

[MIT](LICENSE)
