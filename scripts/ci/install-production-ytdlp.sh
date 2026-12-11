#!/usr/bin/env bash
# Installs the yt-dlp of production into the directory given, for the CI jobs
# that run yt-dlp (media-ffmpeg, the nightly ignored tests): the official
# standalone `yt-dlp_linux`, at the version and SHA-256 pinned in
# deploy/server.Dockerfile, read from it so that CI runs the yt-dlp the server
# runs and both move together. The directory is added to the PATH of the next
# steps when run by GitHub Actions.
set -euo pipefail

readonly dest="${1:?usage: install-production-ytdlp.sh <directory>}"
dockerfile="$(dirname "$0")/../../deploy/server.Dockerfile"

pinned() {
  sed -n "s/^ARG $1=//p" "$dockerfile" | tr -d '\r'
}

version="$(pinned YTDLP_VERSION)"
sha256="$(pinned YTDLP_SHA256)"
if [[ ! "$version" =~ ^[0-9]{4}\.[0-9]{2}\.[0-9]{2}(\.[0-9]+)?$ ]]; then
  echo "no yt-dlp version pinned in $dockerfile: '$version'" >&2
  exit 1
fi
if [[ ! "$sha256" =~ ^[0-9a-f]{64}$ ]]; then
  echo "no yt-dlp SHA-256 pinned in $dockerfile: '$sha256'" >&2
  exit 1
fi

mkdir -p "$dest"
download="$(mktemp)"
trap 'rm -f "$download"' EXIT
curl --fail --silent --show-error --location --retry 3 --output "$download" \
  "https://github.com/yt-dlp/yt-dlp/releases/download/${version}/yt-dlp_linux"
echo "${sha256}  ${download}" | sha256sum --check --status
install -m 0755 "$download" "$dest/yt-dlp"
"$dest/yt-dlp" --version
if [[ -n "${GITHUB_PATH:-}" ]]; then
  echo "$dest" >> "$GITHUB_PATH"
fi
