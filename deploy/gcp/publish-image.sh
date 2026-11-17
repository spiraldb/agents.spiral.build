#!/usr/bin/env bash
# Push a local image as REPOSITORY:RELEASE_SHA and print it pinned to the digest this push
# reported, before another writer can move the tag. Usage: publish-image.sh IMAGE REPOSITORY SHA
set -euo pipefail
local_image=$1 repository=$2 release_sha=$3
tag="$repository:$release_sha"
docker tag "$local_image" "$tag"
log=$(docker push "$tag")
printf '%s\n' "$log" >&2
digest=$(sed -nE "s/^${release_sha}: digest: (sha256:[0-9a-f]{64}) size: [0-9]+$/\1/p" <<< "$log")
if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo '::error::docker push reported no image digest.' >&2
  exit 1
fi
printf '%s@%s\n' "$repository" "$digest"
