#!/usr/bin/env bash
set -euo pipefail
# BUILD_WORKSPACE_DIRECTORY is set by `bazel run` to the workspace root.
BOOK_DIR="$BUILD_WORKSPACE_DIRECTORY/docs"
RUNFILES_ROOT="${RUNFILES_DIR:-$0.runfiles}"
MDBOOK="$(find -L "$RUNFILES_ROOT" -name mdbook -type f -print -quit)"
MDBOOK_ADMONISH="$(find -L "$RUNFILES_ROOT" -name mdbook-admonish -type f -print -quit)"
# Copy binaries to a writable temp dir — the Bazel runfiles tree is read-only.
WORK_BIN="$(mktemp -d)"
trap 'rm -rf -- "$WORK_BIN"' EXIT
cp "$MDBOOK" "$WORK_BIN/mdbook"
cp "$MDBOOK_ADMONISH" "$WORK_BIN/mdbook-admonish"
chmod +x "$WORK_BIN/mdbook" "$WORK_BIN/mdbook-admonish"
PATH="$WORK_BIN:$PATH" mdbook-admonish install "$BOOK_DIR"
PATH="$WORK_BIN:$PATH" "$WORK_BIN/mdbook" serve "$BOOK_DIR" --open
