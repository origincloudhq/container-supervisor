#!/usr/bin/env bash
#
# Publishes the GitHub release <tag> at <commit>, with every file of
# <assets-dir> attached, as a prerelease when <prerelease> is true. Run by
# release.yml once the assets are built.
#
#   GH_TOKEN=<token> GH_REPO=<owner/name> \
#     release/github-release.sh <tag> <commit> <prerelease> <assets-dir>
#
# The package archive downloads the release by its tag, which a draft doesn't
# have, so the release is made a draft first, gets its assets, and is
# published last: a published release always has all of them.
#
# A rerun resumes rather than adding a second release:
#   - a draft of the tag, left by an interrupted run, is deleted and made again;
#   - a published release of the tag with the same SHA256SUMS is left as it
#     is, and the run succeeds;
#   - one with other assets fails the run: a published version is immutable.
#
# Needs gh and jq, which GitHub's hosted runners have.
set -euo pipefail

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }
log()  { printf '%s\n' "$*"; }

[[ $# -eq 4 ]] || fail "usage: $0 <tag> <commit> <prerelease> <assets-dir>"
readonly TAG="$1" COMMIT="$2" PRERELEASE="$3" ASSETS="$4"
[[ -n "${GH_REPO:-}" ]] || fail "GH_REPO is unset or empty"
[[ "${TAG}" =~ ^v[0-9A-Za-z.-]+$ ]] || fail "'${TAG}' isn't a release tag"
[[ "${COMMIT}" =~ ^[0-9a-f]{40}$ ]] || fail "'${COMMIT}' isn't a full commit hash"
[[ "${PRERELEASE}" == true || "${PRERELEASE}" == false ]] || fail "<prerelease> is true or false, not '${PRERELEASE}'"
[[ -f "${ASSETS}/SHA256SUMS" ]] || fail "${ASSETS} has no SHA256SUMS"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

# Every release of the tag, drafts included, as `<id> <draft>` lines. The
# releases/tags endpoint doesn't return drafts.
releases="$(gh api --paginate "repos/${GH_REPO}/releases?per_page=100" \
  --jq ".[] | select(.tag_name == \"${TAG}\") | \"\(.id) \(.draft)\"")"
while read -r id draft; do
  [[ -n "${id}" ]] || continue
  if [[ "${draft}" == true ]]; then
    log "deleting the draft release ${id} of ${TAG}, left by an earlier run"
    gh api -X DELETE "repos/${GH_REPO}/releases/${id}" >/dev/null
    continue
  fi
  asset="$(gh api "repos/${GH_REPO}/releases/${id}" --jq '[.assets[] | select(.name == "SHA256SUMS")][0].id // empty')"
  [[ -n "${asset}" ]] || fail "${TAG} is released already, without a SHA256SUMS: release a new version"
  gh api -H 'Accept: application/octet-stream' "repos/${GH_REPO}/releases/assets/${asset}" > "${work}/SHA256SUMS"
  if cmp -s "${work}/SHA256SUMS" "${ASSETS}/SHA256SUMS"; then
    log "${TAG} is released already with exactly these assets"
    exit 0
  fi
  fail "${TAG} is released already, with other assets. A published version is immutable: release a new version."
done <<< "${releases}"

flags=(--draft --target "${COMMIT}" --title "${TAG}" --generate-notes)
[[ "${PRERELEASE}" == true ]] && flags+=(--prerelease)
assets=()
for file in "${ASSETS}"/*; do assets+=("${file}"); done
log "creating the draft release ${TAG} at ${COMMIT} with ${#assets[@]} assets"
gh release create "${TAG}" "${flags[@]}" "${assets[@]}" >/dev/null

id="$(gh api --paginate "repos/${GH_REPO}/releases?per_page=100" \
  --jq ".[] | select(.tag_name == \"${TAG}\" and .draft) | .id" | head -1)"
[[ -n "${id}" ]] || fail "the draft release of ${TAG} that was just created can't be found"

# A prerelease is never the latest. For a release, `legacy` lets GitHub weigh
# the version as well as the date.
if [[ "${PRERELEASE}" == true ]]; then latest=false; else latest=legacy; fi
gh api -X PATCH "repos/${GH_REPO}/releases/${id}" -F draft=false -f make_latest="${latest}" >/dev/null
gh api "repos/${GH_REPO}/releases/${id}" --jq '"released: \(.html_url)"'
