---
name: opensrc
description: Fetch dependency source code to give AI agents deeper implementation context. Use when the agent needs to understand how a library works internally, read source code for a package, fetch implementation details for a dependency, or explore how an npm/PyPI/crates.io package is built. Triggers include "fetch source for", "read the source of", "how does X work internally", "get the implementation of", "opensrc path", or any task requiring access to dependency source code beyond types and docs.
allowed-tools: Bash(opensrc:*)
---

# Source Code Fetching with opensrc

Fetches dependency source code so agents can read implementations, not just types. Clones repositories at the exact version and caches them globally at `~/.opensrc/`.

## Core Pattern

```bash
rg "parse" $(opensrc path zod)
cat $(opensrc path zod)/src/types.ts
find $(opensrc path zod) -name "*.test.ts"
```

`opensrc path <pkg>` prints the absolute path to cached source. If not cached, it fetches automatically. Progress goes to stderr, path to stdout, so `$(opensrc path ...)` works in subshells.

## Fetching Source Code

```bash
opensrc path zod
opensrc path pypi:requests
opensrc path crates:serde
opensrc path facebook/react

# Multiple packages at once
opensrc path zod react next
opensrc path pypi:requests pypi:flask
opensrc path crates:serde crates:tokio

# Specific versions
opensrc path zod@3.22.0
opensrc path pypi:flask@3.0.0
opensrc path owner/repo@v1.0.0
opensrc path owner/repo#main
```

### Version Resolution

For npm packages, opensrc auto-detects the installed version from lockfiles (`package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lock`). It searches up to the repository root, so it works from inside a workspace. Use `--cwd` to resolve from a different project:

```bash
opensrc path zod --cwd /path/to/project
```

For PyPI and crates.io, explicit versions or latest are used. For repos, use `@ref` or `#ref` to pin a branch, tag, or full 40-character commit.

The source is always the version you asked for. If it can't be found, the command fails and says why. Pass the right ref yourself (`opensrc path owner/repo@<ref>`) if you know it.

## Clones Already on This Machine

If `~/Developer` holds a clone of the repository, `opensrc path` prints that instead of downloading a copy, and a note on stderr gives its branch, commit and date. Read the note: the clone can be old or have local changes. For upstream's current state, compare with `git -C <path> fetch`, or ask for an exact version.

These clones belong to the user. Read them, but don't edit, switch branches or clean up there.

## Using Git

Clones are shallow but keep their Git data. `opensrc path` can print a directory inside the repo, and Git commands work from there too.

```bash
git -C $(opensrc path zod) log -1                    # which commit is this?
git -C $(opensrc path zod) fetch --deepen 100        # get more history
git -C $(opensrc path owner/repo) pull --ff-only     # update a branch
```

A cached branch is not updated automatically. For the default branch, `opensrc path owner/repo` prints a note when the copy is behind.

## Managing the Cache

Source is cached globally at `~/.opensrc/` (override with `OPENSRC_HOME`). Clones in `~/Developer` are looked up there directly and never appear in the cache (override with `OPENSRC_LOCAL_DIR`).

Clones are removed after 30 days without a request. Asking for one again restarts the 30 days. Clones with local changes are never removed automatically, so leave no stray edits behind.

When the user wants a clone for good, move it to `~/Developer` with `opensrc keep owner/repo`. Only do this when they ask.

`remove` and `clean` skip clones with local changes. Don't add `--force` unless the user agrees to lose those changes.

```bash
opensrc list                     # show all cached sources
opensrc list --json              # JSON output

opensrc remove zod               # remove every cached version
opensrc remove zod@3.22.0        # remove one version
opensrc remove facebook/react    # remove a repo

opensrc clean                    # remove everything
opensrc clean --npm              # only npm packages
opensrc clean --pypi             # only PyPI packages
opensrc clean --crates           # only crates.io packages
opensrc clean --packages         # all packages, keep repos
opensrc clean --repos            # all repos, keep packages
```

## When to Fetch Source

Fetch source when you need to:
- Understand internal behavior that types don't reveal
- Debug unexpected library behavior
- Learn patterns from well-known implementations
- Verify how a function handles edge cases

Don't fetch source for simple API usage questions that docs or types can answer.
