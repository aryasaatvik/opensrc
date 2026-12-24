# opensrc

Give coding agents access to any package's source code. Resolves packages from registry APIs, shallow-clones exactly the version you asked for, and caches globally at `~/.opensrc/`.

## Install

> This is a hard fork of [vercel-labs/opensrc](https://github.com/vercel-labs/opensrc). The npm package `opensrc` is the original, so install this one from source.

```bash
cargo install --path packages/opensrc/cli
```

## Usage

`opensrc path` prints the absolute path to a package's source, fetching on cache miss. Compose it with any tool:

```bash
rg "parse" $(opensrc path zod)
cat $(opensrc path zod)/src/types.ts
find $(opensrc path pypi:requests) -name "*.py"
ls $(opensrc path crates:serde)/src/
grep -r "Router" $(opensrc path vercel/next.js)/packages/next/src/
```

Multiple packages at once:

```bash
rg "parse" $(opensrc path zod react next)
```

Specific versions:

```bash
rg "ZodError" $(opensrc path zod@3.22.0)
cat $(opensrc path pypi:flask@3.0.0)/src/flask/app.py
```

Options:
- `--cwd <path>` — working directory for lockfile version resolution
- `--verbose` — show progress during fetch

### Fetch source code

Pre-fetch one or more packages or repos into the cache without printing paths:

```bash
opensrc fetch zod
opensrc fetch pypi:requests crates:serde vercel/next.js
```

Options:
- `--cwd <path>` — working directory for lockfile version resolution
- `--quiet` / `-q` — suppress progress output

### Your own clones

Before downloading anything, `opensrc` looks for a clone in `~/Developer` (and one folder deeper) whose `origin` is the repository you asked for.

- With no ref, or the branch it is on, your clone is used as it is. A note on stderr says which branch and commit that is, and whether it has local changes.
- For a package version, tag or commit, your clone is used only if it is at exactly that commit and unmodified. Otherwise a separate clone goes into the cache.

Your clones are only read. `opensrc` never updates, records or removes them. Set `OPENSRC_LOCAL_DIR` to look somewhere else, or to an empty value to turn this off.

### List cached sources

```bash
opensrc list          # human-readable
opensrc list --json   # JSON output
```

### Automatic cleanup

A cached clone is removed after 30 days without a request. Every `opensrc fetch` or `opensrc path` for it restarts the 30 days, and `opensrc list` shows the date.

The cleanup runs along with `fetch`, `path`, `keep` and `list`. There is no background job. It only touches the cache, and it leaves alone any clone with edits, new files, local commits, stashes or linked worktrees. Files ignored by the repository don't count.

### Keep a clone

```bash
opensrc keep vercel/next.js              # moves it to ~/Developer/next.js
opensrc keep zod@4.0.0 --name zod-4      # with another folder name
```

A kept clone is an ordinary clone in your own directory. `opensrc` still finds it there but never removes it. Keep `owner/repo` to get a branch you can update. A package version stays on the commit it was released from.

### Remove cached sources

```bash
opensrc remove zod          # every cached version
opensrc remove zod@3.22.0   # just this one
opensrc remove vercel/next.js
opensrc rm pypi:requests
```

`remove` and `clean` also leave clones with local changes alone unless you pass `--force`.

### Clean cache

```bash
opensrc clean            # remove everything
opensrc clean --packages # only packages
opensrc clean --repos    # only repos
opensrc clean --npm      # only npm packages
opensrc clean --pypi     # only PyPI packages
opensrc clean --crates   # only crates.io packages
```

## Supported Registries

| Registry | Prefix | Example |
|----------|--------|---------|
| npm | _(default)_ or `npm:` | `opensrc path zod` |
| PyPI | `pypi:`, `pip:`, `python:` | `opensrc path pypi:requests` |
| crates.io | `crates:`, `cargo:`, `rust:` | `opensrc path crates:serde` |
| GitHub | `owner/repo` or URL | `opensrc path vercel/next.js` |
| GitLab | `gitlab:` or URL | `opensrc path gitlab:owner/repo` |
| Bitbucket | `bitbucket:` or URL | `opensrc path bitbucket:owner/repo` |

## How It Works

1. Resolves the package to a git repository URL via registry APIs
2. Detects the installed version from `node_modules` or lockfiles, including `bun.lock` (npm only), or uses latest
3. Shallow-clones the repo at the commit the registry recorded for that release, or at a tag that names it
4. Caches in `~/.opensrc/repos/<host>/<owner>/<repo>/<commit or branch>/`, keeping the Git data
5. Tracks metadata in `~/.opensrc/sources.json`

If neither the recorded commit nor a matching tag exists, `opensrc` stops with an error. It never substitutes another version or the default branch. The same goes for `owner/repo@ref`.

Versions are kept side by side, and packages released from the same commit share one clone. A fetch only appears in the cache once it is complete, so it is safe to interrupt one or to run several at once.

The `OPENSRC_HOME` environment variable overrides the default cache location.

## Development

Requires [Rust](https://rustup.rs) and [Node.js](https://nodejs.org) 24+.

```bash
# Build
cargo build --manifest-path cli/Cargo.toml

# Run tests
cargo test --manifest-path cli/Cargo.toml

# Build release + copy to bin/
npm run build:native

# Format
cargo fmt --manifest-path cli/Cargo.toml

# Lint
cargo clippy --manifest-path cli/Cargo.toml -- -D warnings
```

## License

Apache-2.0
