#!/usr/bin/env bash
# Publishes the workspace's crates whose `publish` names the registry "cellar", and whose
# version is not there yet. The registry is set in CARGO_REGISTRIES_CELLAR_*.
#
# GitHub's token for the job is exchanged at Bastion for one which may publish, so no secret is
# stored. It can also read this repository's own crates in the index, but no others.
set -euo pipefail

audience=$(curl --fail -sS --retry 3 "$BASTION_URL/api/trusted-publishing/audience" | jq -er .audience)
job_token=$(curl --fail -sS --retry 3 --get "$ACTIONS_ID_TOKEN_REQUEST_URL" \
    -H "Authorization: Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
    --data-urlencode "audience=$audience" | jq -er .value)
echo "::add-mask::$job_token"

# Not retried: Bastion accepts each token once.
answer=$(curl -sS --fail-with-body "$BASTION_URL/api/oauth/token" \
    --data-urlencode "grant_type=urn:ietf:params:oauth:grant-type:token-exchange" \
    --data-urlencode "subject_token_type=urn:ietf:params:oauth:token-type:jwt" \
    --data-urlencode "subject_token=$job_token" \
    --data-urlencode "resource=prd.cellar" \
    --data-urlencode "scope=crates:publish") || {
    echo "::error::Bastion did not accept this job's token: $answer"
    exit 1
}
token=$(jq -er .access_token <<<"$answer")
echo "::add-mask::$token"
export CARGO_REGISTRIES_CELLAR_TOKEN="Bearer $token"

# Succeeds if version $2 of the crate $1 is in the registry. This reads the index itself, as
# `cargo info` also downloads the crate, which a token for publishing may not.
published() {
    local name=${1,,} path status
    case ${#name} in
    1 | 2) path=${#name}/$name ;;
    3) path=3/${name:0:1}/$name ;;
    *) path=${name:0:2}/${name:2:2}/$name ;;
    esac
    status=$(curl -sS --retry 3 -o "$entry" -w '%{http_code}' \
        -H "Authorization: $CARGO_REGISTRIES_CELLAR_TOKEN" \
        "${CARGO_REGISTRIES_CELLAR_INDEX#sparse+}$path")
    case $status in
    200) jq -se --arg version "$2" 'any(.[]; .vers == $version)' "$entry" >/dev/null ;;
    404) return 1 ;;
    *)
        echo "::error::The registry answered $status about $1: $(cat "$entry")"
        exit 1
        ;;
    esac
}

entry=$(mktemp)
crates=$(cargo metadata --no-deps --format-version 1 --locked |
    jq -r '.packages[] | select(.publish == ["cellar"]) | "\(.name) \(.version)"')

packages=()
while read -r name version; do
    [ -n "$name" ] || continue
    if published "$name" "$version"; then
        echo "$name $version is already published"
    else
        packages+=(--package "$name")
    fi
done <<<"$crates"

if [ "${#packages[@]}" -eq 0 ]; then
    echo "Nothing to publish"
    exit 0
fi
# Cargo publishes them in the order that they depend on each other. The tests have built them
# already, and building them again here would run their dependencies' build scripts.
cargo publish --locked --no-verify --registry cellar "${packages[@]}"
