#!/usr/bin/env bash
# Sign a release. Promptly installs an update only when its checksums are
# signed with a key listed in app/lib/features/updates/release_keys.dart.
#
#   tools/sign-release.sh --new-key  # once: make the key and list it there
#   tools/sign-release.sh 1.0.1      # sign the draft release v1.0.1
#
# Run it on your own computer. The key is worth something only as long as
# GitHub never has it: not in the repository, and not in the secrets.
# Needs ssh-keygen, and gh (logged in) for signing. The key is
# ~/.ssh/promptly-release, or what PROMPTLY_RELEASE_KEY names. Keep a copy of
# it somewhere safe: without it, everyone has to install the next version by
# hand.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KEY="${PROMPTLY_RELEASE_KEY:-$HOME/.ssh/promptly-release}"
KEYS="$ROOT/app/lib/features/updates/release_keys.dart"

if [ "${1:-}" = --new-key ]; then
  [ ! -e "$KEY" ] || { echo "$KEY is there already." >&2; exit 1; }
  mkdir -p "$(dirname "$KEY")"
  echo "Choose a passphrase for the key. You type it for each release."
  ssh-keygen -q -t ed25519 -C promptly-release -f "$KEY"
  PUBLIC="$(cat "$KEY.pub")"
  WORK="$(mktemp)"
  awk -v key="$PUBLIC" '{ print } /^const releaseKeys = / { print "  \047" key "\047," }' "$KEYS" > "$WORK"
  cat "$WORK" > "$KEYS"
  rm -f "$WORK"
  echo "The key is $KEY. Keep a copy of it somewhere safe."
  echo "Its public half is now in ${KEYS#"$ROOT"/}. Commit that."
  exit 0
fi

VERSION="${1:-}"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "usage: $0 --new-key | X.Y.Z" >&2; exit 1; }
[ -f "$KEY" ] || { echo "No key at $KEY." >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$ROOT"
gh release download "v$VERSION" --pattern SHA256SUMS --dir "$WORK"
SUMS="$WORK/SHA256SUMS"

# The app looks for the version in the name, so every line has to have it.
if [ ! -s "$SUMS" ] || grep -vE "^[0-9a-f]{64} [ *]promptly[-_]${VERSION//./\\.}[-_][A-Za-z0-9._-]+$" "$SUMS"; then
  echo "SHA256SUMS of v$VERSION is not a list of that version's files." >&2
  exit 1
fi
echo "Signing:"
cat "$SUMS"
ssh-keygen -q -Y sign -n promptly-release -f "$KEY" "$SUMS"

# As the app will check it.
sed -nE "s/^  '(.+)',$/promptly \1/p" "$KEYS" > "$WORK/signers"
if ! ssh-keygen -q -Y verify -f "$WORK/signers" -I promptly -n promptly-release -s "$SUMS.sig" < "$SUMS" > /dev/null; then
  echo "The app does not know this key: it is not in ${KEYS#"$ROOT"/}." >&2
  exit 1
fi
gh release upload "v$VERSION" "$SUMS.sig" --clobber
echo "v$VERSION is signed. Try the builds, then publish the draft."
