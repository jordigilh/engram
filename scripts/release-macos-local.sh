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
local_lock_dir="${RUST_DIR}/target/release-dist/.release-macos.lock"
remote_lock_ref="refs/tags/release-lock-${TAG}"
local_lock_acquired=0
remote_lock_acquired=0

release_remote_lock() {
  if [[ "${remote_lock_acquired}" -eq 1 ]]; then
    gh api -X DELETE "repos/{owner}/{repo}/git/refs/tags/release-lock-${TAG}" \
      >/dev/null 2>&1 || true
  fi
}
release_local_lock() {
  if [[ "${local_lock_acquired}" -eq 1 ]]; then
    rmdir "${local_lock_dir}" 2>/dev/null || true
  fi
}
release_locks() {
  release_remote_lock
  release_local_lock
}
trap release_locks EXIT
mkdir -p "$(dirname "${local_lock_dir}")"
if ! mkdir "${local_lock_dir}" 2>/dev/null; then
  echo "another local macOS release run holds ${local_lock_dir}; wait for it or remove a stale lock" >&2
  exit 1
fi
local_lock_acquired=1

if [[ "$(uname -m)" != arm64 ]]; then
  echo "this script requires an arm64 Mac (uname -m=$(uname -m))" >&2
  exit 1
fi
for command in cargo file gh jq shasum; do
  command -v "${command}" >/dev/null || {
    echo "missing required command: ${command}" >&2
    exit 1
  }
done

if ! git -C "${ROOT}" fetch --force origin "refs/tags/${TAG}:refs/tags/${TAG}" >/dev/null 2>&1; then
  echo "tag ${TAG} is not published on origin" >&2
  exit 1
fi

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
if [[ -n "$(git -C "${ROOT}" status --porcelain --untracked-files=all)" ]]; then
  echo "working tree is dirty; commit or stash changes before building release assets" >&2
  exit 1
fi
assert_release_workflow_complete() {
  local state
  state="$(gh run list --workflow release-rust-binaries.yml --event push --limit 20 \
    --json status,conclusion,headBranch,headSha |
    jq -r --arg tag "${TAG}" --arg sha "${tag_commit}" \
      '[.[] | select(.headBranch == $tag and .headSha == $sha)][0] | "\(.status // "") \(.conclusion // "")"')"
  if [[ "${state}" != "completed success" ]]; then
    echo "release workflow for ${TAG} is not complete and successful (${state:-no run}); wait for Linux assets" >&2
    exit 1
  fi
}

assert_linux_assets_present() {
  local release_assets asset platform
  release_assets="$(gh release view "${TAG}" --json assets --jq '.assets[].name')" || {
    echo "release ${TAG} does not exist yet; wait for the Linux workflow to publish it" >&2
    exit 1
  }
  for platform in linux-amd64 linux-arm64; do
    for asset in \
      "engram-${VERSION}-${platform}.tar.gz" \
      "engram-mcp-${platform}" \
      "engram-ingest-${platform}" \
      "engram-proxy-${platform}"; do
      if ! grep -Fxq "${asset}" <<<"${release_assets}"; then
        echo "release ${TAG} is missing ${asset}; wait for the Linux workflow" >&2
        exit 1
      fi
    done
  done
}

assert_release_workflow_complete
assert_linux_assets_present

cd "${RUST_DIR}"
env -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET \
  cargo build --release --locked -p engram-mcp -p engram-ingest -p engram-proxy

for binary in engram-mcp engram-ingest engram-proxy; do
  file "target/release/${binary}" | grep -q 'arm64' || {
    echo "${binary} is not an arm64 binary; check cargo target settings" >&2
    exit 1
  }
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
assert_release_workflow_complete
if ! gh api -X POST "repos/{owner}/{repo}/git/refs" \
  -f ref="${remote_lock_ref}" -f sha="${tag_commit}" >/dev/null 2>&1; then
  echo "release publication lock for ${TAG} is held; wait for other release work and retry" >&2
  exit 1
fi
remote_lock_acquired=1
assert_linux_assets_present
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
assert_linux_assets_present
gh release upload "${TAG}" \
  "${upload}/${stage}.tar.gz" \
  "${upload}/engram-mcp-${PLATFORM}" \
  "${upload}/engram-ingest-${PLATFORM}" \
  "${upload}/engram-proxy-${PLATFORM}" \
  "${upload}/SHA256SUMS" --clobber

echo "uploaded ${PLATFORM} assets for ${TAG}"
echo "local artifacts: ${dist}"
