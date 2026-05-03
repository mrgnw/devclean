# devclean

Clean rebuildable development artifacts across project trees.

## Status

Proof of concept. Heavily LLM-assisted.

It works for my setup now. Expect rough edges. Review deletions before you automate anything broad.

## What it cleans

- `target`
- `node_modules`
- `.venv`
- `.svelte-kit`
- `.wrangler`
- `build`
- `dist`

## Install

### Cargo

```sh
cargo install --path .
```

### From source

```sh
REPO_DIR=$HOME/dev/devclean
git clone git@github.com:mrgnw/devclean.git "$REPO_DIR"
cd "$REPO_DIR"
cargo build --release
install -m 755 target/release/devclean "$HOME/.cargo/bin/devclean"
```

## Usage

Preview matches:

```sh
devclean --root "$HOME/dev"
```

Delete stale artifacts only:

```sh
devclean --root "$HOME/dev" --delete --stale
```

Delete only Svelte-related outputs:

```sh
devclean --root "$HOME/dev" --delete --type svelte-kit --type dist --type build
```

Initialize config:

```sh
devclean init --root "$HOME/dev" --exclude-name .stversions --exclude-name _docks
```

Print current config:

```sh
devclean init --print
```

## Config

`devclean` resolves the scan root in this order:

1. `--root DIR`
2. `DEVCLEAN_DEFAULT_SCAN_DIR`
3. `DEFAULT_SCAN_DIR`
4. `default_scan_dir` in the config file

Config file path:

```txt
~/.config/devclean/config.toml
```

Example config:

```toml
default_scan_dir = "~/dev"
exclude_names = [".stversions", "_docks"]
```

If no scan root is configured and the session is interactive, `devclean` will offer to save one. Otherwise it prints instructions and exits.

Use `--exclude-name` to skip large stateful directories during scans, or persist them via `devclean init`.

## Notes

This is aimed at source trees, not service data, databases, logs, or synced history folders. Use `--exclude-name` and config exclusions to keep scans focused.
