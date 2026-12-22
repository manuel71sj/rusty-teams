#!/usr/bin/env bash
# Resolve the release and build versions from the checked-out workflow revision.
set -euo pipefail

repository=""
if [[ "$GITHUB_REPOSITORY" != danieldaeschle/rusty-teams ]]; then
  repository="$GITHUB_REPOSITORY"
fi

tag=""
compile_tag=""
is_main_release=false
case "$GITHUB_REF" in
  refs/tags/*)
    tag="${GITHUB_REF#refs/tags/}"
    if [[ "$tag" =~ ^v.*-main\.[0-9]+$ ]]; then
      echo "error: the -main.<run number> release channel is reserved for builds of main" >&2
      exit 1
    fi
    ;;
  refs/heads/main)
    is_main_release=true
    ver="$(awk '
      /^\[/ { in_pkg = ($0 == "[workspace.package]"); next }
      in_pkg && $1 == "version" { gsub(/[" ]/, "", $3); print $3; exit }
    ' Cargo.toml)"
    [[ -n "$ver" ]] || { echo "could not read version from Cargo.toml" >&2; exit 1; }
    if [[ -n "$repository" ]]; then
      # GitHub keeps the run number (and checkout SHA) on reruns.
      tag="v${ver}-main.${GITHUB_RUN_NUMBER}"
      compile_tag="$tag"
    else
      date_utc="$(date -u +%Y%m%d)"
      short_sha="$(git rev-parse --short=7 HEAD)"
      tag="v${ver}-${date_utc}-${short_sha}"
    fi
    ;;
esac

printf 'tag=%s\ncompile_tag=%s\nrepository=%s\nis_main_release=%s\n' \
  "$tag" "$compile_tag" "$repository" "$is_main_release" >> "$GITHUB_OUTPUT"
