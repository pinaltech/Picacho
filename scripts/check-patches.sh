#!/bin/sh
# Fails when Cargo.toml takes a crate from a folder outside this repository
# (`path = "../…"`, or an absolute path). CI checks out this repository
# alone, so such a build can't be reproduced there, and a release built
# from it would come from an unpublished local tree. Patched crates come
# from git, pinned (see [patch] in Cargo.toml).
set -eu
cd "$(dirname "$0")/.."
found=$(grep -nE 'path[[:space:]]*=[[:space:]]*"(\.\./|/|~)' Cargo.toml || true)
if [ -n "$found" ]; then
    echo "Cargo.toml takes crates from outside the repository:" >&2
    echo "$found" >&2
    echo "Point them at a published git commit instead." >&2
    exit 1
fi
# Every git dependency is pinned to a commit: a branch or a repository's
# default branch moves under the build.
unpinned=$(grep -nE 'git[[:space:]]*=' Cargo.toml | grep -vE 'rev[[:space:]]*=[[:space:]]*"[0-9a-f]{40}"' || true)
if [ -n "$unpinned" ]; then
    echo "Cargo.toml has git dependencies without a pinned rev:" >&2
    echo "$unpinned" >&2
    echo "Use rev = \"<full commit hash>\" instead of a branch." >&2
    exit 1
fi
# And the lockfile names no crate without a source but this one and the
# browser build's own small crates, which live in this repository (web/crates).
inside=$(for f in web/crates/*/Cargo.toml; do sed -n 's/^name = "\(.*\)"/\1/p' "$f" | head -1; done)
outside=$(awk '
    /^\[\[package\]\]/ { if (name != "" && !source) print name; name = ""; source = 0 }
    /^name = / { name = $3 }
    /^source = / { source = 1 }
    END { if (name != "" && !source) print name }
' Cargo.lock | tr -d '"' | grep -vx 'picacho' | grep -vxF "$inside" || true)
if [ -n "$outside" ]; then
    echo "Cargo.lock has crates with no source (local folders):" >&2
    echo "$outside" >&2
    exit 1
fi
