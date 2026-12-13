#!/usr/bin/env bash
# Build and upload the macOS arm64 release assets locally.
#
# GitHub's macOS runner is not reliable for this repository. Linux assets come
# from .github/workflows/release-rust-binaries.yml; this script fills the macOS
# gap and refreshes the combined SHA256SUMS after the release exists.
set -euo pipefail

TAG="${1:-}"
if [[ -z "${TAG}" || "${TAG}" != rust-v* ]]; then
  echo "usage: $0 rust-v<version>" >&2
  exit 2
fi
VERSION="${TAG#rust-v}"
PLATFORM=macos-arm64
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUST_DIR="${ROOT}/rust"

if [[ "$(uname -m)" != arm64 ]]; then
  echo "this script requires an arm64 Mac (uname -m=$(uname -m))" >&2
  exit 1
fi
for command in cargo gh jq shasum; do
  command -v "${command}" >/dev/null || {
    echo "missing required command: ${command}" >&2
    exit 1
  }
done

workspace_version="$(cd "${RUST_DIR}" && cargo metadata --locked --no-deps --format-version 1 |
  jq -r '.packages[] | select(.name == "engram-mcp") | .version')"
if [[ "${VERSION}" != "${workspace_version}" ]]; then
  echo "tag ${TAG} does not match workspace version ${workspace_version}" >&2
  exit 1
fi

head_commit="$(git -C "${ROOT}" rev-parse HEAD)"
tag_commit="$(git -C "${ROOT}" rev-parse "${TAG}^{commit}")"
if [[ "${head_commit}" != "${tag_commit}" ]]; then
  echo "check out ${TAG} before building (HEAD ${head_commit}, tag ${tag_commit})" >&2
  exit 1
fi
if [[ -n "$(git -C "${ROOT}" status --porcelain)" ]]; then
  echo "working tree is dirty; commit or stash changes before building release assets" >&2
  exit 1
fi
gh release view "${TAG}" >/dev/null || {
  echo "release ${TAG} does not exist yet; wait for the Linux workflow to publish it" >&2
  exit 1
}

cd "${RUST_DIR}"
cargo build --release --locked -p engram-mcp -p engram-ingest -p engram-proxy

for binary in engram-mcp engram-ingest engram-proxy; do
  output="$("./target/release/${binary}" --version)"
  echo "${binary}: ${output}"
  grep -F "${VERSION}" <<<"${output}" >/dev/null
  "./target/release/${binary}" --help >/dev/null
done

dist="${RUST_DIR}/target/release-dist/${PLATFORM}"
stage="engram-${VERSION}-${PLATFORM}"
rm -rf "${dist}"
mkdir -p "${dist}/${stage}"
for binary in engram-mcp engram-ingest engram-proxy; do
  cp "target/release/${binary}" "${dist}/${stage}/${binary}"
  cp "target/release/${binary}" "${dist}/${binary}-${PLATFORM}"
done
tar -C "${dist}" -czf "${dist}/${stage}.tar.gz" "${stage}"
(
  cd "${dist}"
  shasum -a 256 "${stage}.tar.gz" "engram-mcp-${PLATFORM}" \
    "engram-ingest-${PLATFORM}" "engram-proxy-${PLATFORM}" > SHA256SUMS
  shasum -a 256 -c SHA256SUMS
)

# Refresh the release's combined checksums so they cover Linux and macOS.
upload="${RUST_DIR}/target/release-dist/upload-${PLATFORM}"
rm -rf "${upload}"
mkdir -p "${upload}"
gh release download "${TAG}" --dir "${upload}" --pattern 'engram-*' --clobber
cp "${dist}/${stage}.tar.gz" "${dist}/engram-mcp-${PLATFORM}" \
  "${dist}/engram-ingest-${PLATFORM}" "${dist}/engram-proxy-${PLATFORM}" "${upload}/"
(
  cd "${upload}"
  shasum -a 256 engram-* > SHA256SUMS
  shasum -a 256 -c SHA256SUMS
)
gh release upload "${TAG}" \
  "${upload}/${stage}.tar.gz" \
  "${upload}/engram-mcp-${PLATFORM}" \
  "${upload}/engram-ingest-${PLATFORM}" \
  "${upload}/engram-proxy-${PLATFORM}" \
  "${upload}/SHA256SUMS" --clobber

echo "uploaded ${PLATFORM} assets for ${TAG}"
echo "local artifacts: ${dist}"
