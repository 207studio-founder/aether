#!/bin/sh
set -eu

identity_file="${IDENTITY_FILE:-crates/aether-cli/src/identity.blood}"
version="$(sed -n 's/^pub const AETHER_VERSION: str = "\(.*\)"$/\1/p' crates/aether-cli/src/main.blood)"
if [ -z "$version" ]; then
  echo "AETHER_VERSION not found in crates/aether-cli/src/main.blood" >&2
  exit 1
fi

case "${1:-}" in
  version)
    printf '%s\n' "$version"
    ;;
  stamp)
    git_hash="$(git rev-parse --short=7 HEAD)"
    commit="$(git rev-parse HEAD)"
    commit_epoch="$(git show -s --format=%ct HEAD)"
    printf 'namespace aether_cli\n\npub const AETHER_GIT_HASH: str = "%s"\npub const AETHER_GIT_COMMIT_EPOCH: u64 = %s\n' \
      "$git_hash" "$commit_epoch" > "$identity_file"
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
      printf 'version=%s\ngit_hash=%s\ncommit=%s\ncommit_epoch=%s\n' \
        "$version" "$git_hash" "$commit" "$commit_epoch" >> "$GITHUB_OUTPUT"
    fi
    ;;
  verify)
    expected="aether $version ($(git rev-parse --short=7 HEAD))"
    actual="$("$2" --version)"
    if [ "$actual" != "$expected" ]; then
      echo "$2 reports '$actual', expected '$expected'" >&2
      exit 1
    fi
    ;;
  *)
    echo "usage: identity.sh version | stamp | verify <binary>" >&2
    exit 2
    ;;
esac
