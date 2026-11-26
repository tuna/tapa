#!/bin/bash

# Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

set -e

# Creates a new commit with the patch version being the current date, if there
# are changes since the last version change.
function main() {
  repo="$(realpath "${0%/*}"/../..)"
  readonly repo
  cd "${repo}"

  old_version="$(cat VERSION)"
  readonly old_version
  if [[ "${old_version}" != *.*.???????? ]]; then
    echo >&2 "Unexpected version string: ${old_version}"
    return 1
  fi

  old_commit="$(git log --format=%H -1 -- VERSION)"
  readonly old_commit
  if git diff --quiet "${old_commit}" -- . :^docs/ :^tests/ :^README.md; then
    echo >&2 "No change since commit ${old_commit}"
    return 0
  fi

  readonly old_version_patch="${old_version##*.}"
  new_version_patch="$(date +%Y%m%d)"
  readonly new_version_patch
  if ((new_version_patch <= old_version_patch)); then
    echo >&2 "Unexpected date: ${new_version_patch} <= ${old_version_patch}"
    return 1
  fi

  readonly old_version_major_minor="${old_version%"${old_version_patch}"}"
  readonly new_version="${old_version_major_minor}${new_version_patch}"
  echo "${new_version}" >VERSION

  # VERSION only. The version the docs recommend is pinned by hand to a
  # *published* release (the TAPA_VERSION examples in README.md and
  # docs/src/start/installation.md, re-pinned at release time per
  # docs/src/developer/release.md); this file is the next version, bumped
  # nightly and usually never released, so propagating it here pointed
  # `install.sh` at a download that 404s and then aborted this script every
  # night once the propagation started verifying itself.
  git add -- VERSION
  git commit --no-verify --message "build: bump version to ${new_version}" \
    --message "Co-Authored-By: Kimi K3.1 Pro <noreply@moonshot.ai>"
}

main "$@"
