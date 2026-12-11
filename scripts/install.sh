#!/bin/sh
# MutinyDB installer.
#
#   curl --proto '=https' --tlsv1.2 -fsSL \
#     https://raw.githubusercontent.com/Bobcatsfan33/MutinyDB/main/scripts/install.sh | sh
#
# Environment overrides:
#   MUTINYDB_VERSION      exact version (e.g. 0.1.1). Default: the latest GitHub Release.
#   MUTINYDB_INSTALL_DIR  target directory. Default: /usr/local/bin if writable, else ~/.local/bin.
#   MUTINYDB_REPOSITORY   owner/repo to download from. Default: Bobcatsfan33/MutinyDB.
#
# Every archive is verified against the release's SHA256SUMS. If `cosign` is on PATH the
# SHA256SUMS file itself is verified against its keyless Sigstore bundle, which binds it to
# this repository's release workflow. The script never calls sudo.
set -eu

repo="${MUTINYDB_REPOSITORY:-Bobcatsfan33/MutinyDB}"
version="${MUTINYDB_VERSION:-}"

say() { printf 'mutinydb-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar >/dev/null 2>&1 || die "tar is required"

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *) die "no prebuilt binary for $os; use the container: docker run ghcr.io/bobcatsfan33/mutinydb" ;;
esac
case "$arch" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) if [ "$os" = darwin ]; then arch=arm64; else arch=aarch64; fi ;;
  *) die "no prebuilt binary for $os-$arch; use the container or build from source" ;;
esac
platform="${os}-${arch}"

if [ -n "$version" ]; then
  base="https://github.com/${repo}/releases/download/mutinydb-v${version}"
else
  # GitHub serves the newest non-prerelease release's assets at this stable path: no API
  # call, no token, no rate limit, no JSON parser.
  version=latest
  base="https://github.com/${repo}/releases/latest/download"
fi

if [ -n "${MUTINYDB_INSTALL_DIR:-}" ]; then
  install_dir="$MUTINYDB_INSTALL_DIR"
elif [ -w /usr/local/bin ]; then
  install_dir=/usr/local/bin
else
  install_dir="${HOME}/.local/bin"
fi

archive="mutinydb-${platform}.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

fetch() { curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2" || die "download failed: $1"; }

say "installing MutinyDB ${version} for ${platform}"
fetch "$base/$archive" "$tmp/$archive"
# Releases cut by the signed pipeline publish SHA256SUMS (+ a Sigstore bundle); older ones
# publish one <archive>.sha256 per platform. Accept either, never neither.
if curl --proto '=https' --tlsv1.2 -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS" 2>/dev/null; then
  :
else
  fetch "$base/$archive.sha256" "$tmp/SHA256SUMS"
fi

if command -v cosign >/dev/null 2>&1 &&
  curl --proto '=https' --tlsv1.2 -fsSL "$base/SHA256SUMS.sigstore.json" -o "$tmp/SHA256SUMS.sigstore.json" 2>/dev/null; then
  cosign verify-blob \
    --bundle "$tmp/SHA256SUMS.sigstore.json" \
    --certificate-identity-regexp "^https://github.com/${repo}/\.github/workflows/release\.yml@refs/tags/" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    "$tmp/SHA256SUMS" >/dev/null 2>&1 || die "Sigstore verification of SHA256SUMS failed"
  say "SHA256SUMS signature verified (Sigstore, keyless)"
fi

(
  cd "$tmp"
  grep " ${archive}\$" SHA256SUMS > "${archive}.sha256" || die "${archive} is not listed in SHA256SUMS"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "${archive}.sha256" >/dev/null
  else
    shasum -a 256 -c "${archive}.sha256" >/dev/null
  fi || die "checksum mismatch for ${archive}"
  tar -xzf "$archive"
)

mkdir -p "$install_dir"
install -m 0755 "$tmp/mutinyd" "$install_dir/mutinyd"
say "installed mutinyd ${version} to ${install_dir}/mutinyd"

case ":${PATH}:" in
  *":${install_dir}:"*) ;;
  *) say "add ${install_dir} to PATH:  export PATH=\"${install_dir}:\$PATH\"" ;;
esac
say "next: mutinyd init && mutinyd mutinydb.json"
