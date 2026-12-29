#!/bin/sh
# Builds the sync server's image, checks who owns its files (tools/check-server-image.py) and only then pushes and tags
# it: an image whose /data isn't the server's own can't save anything in a new volume, and never leaves this machine.
# `make push-server`, `make push-server-lite` and tools/release-server.sh push through this.
#
#   tools/push-server-image.sh --platform linux/amd64,linux/arm64 -t user/name:1.2.3 -t user/name:latest \
#       -- -f apps/lightcraft-server/Dockerfile [any other `docker buildx build` option] CONTEXT
#   --check-only   builds and checks, pushes nothing
#
# BuildKit (`docker buildx`), not Kiri Forge: Forge gives every file a build step makes to the account that runs it
# (501:20 on a Mac) whatever `RUN chown` or `COPY` say, and its `--push` leaves nothing to check before the tags are
# public (images 0.21.1 to 0.23.0, found 2026-12-29).
set -eu

platforms=linux/amd64,linux/arm64 tags="" push=1
while [ $# -gt 0 ]; do
  case "$1" in
    --platform) platforms=$2; shift ;;
    -t) tags="$tags -t $2"; shift ;;
    --check-only) push=0 ;;
    --) shift; break ;;
    *) echo "unknown option $1 (see the top of this file)" >&2; exit 1 ;;
  esac
  shift
done
[ $# -gt 0 ] || { echo "no build context (see the top of this file)" >&2; exit 1; }
[ "$push" = 0 ] || [ -n "$tags" ] || { echo "nothing to push to: give a -t name:tag" >&2; exit 1; }

# a base image in Kiri's local store is used for every platform (an amd64 build on a local arm64 debian gets arm64)
for b in rust:1-bookworm debian:bookworm-slim; do
  if docker image inspect "$b" >/dev/null 2>&1; then
    echo "$b is in the local image store: a multi-platform build would use it for every platform. Run: docker rmi $b" >&2; exit 1
  fi
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

docker buildx build --platform "$platforms" --provenance=false --metadata-file "$tmp/built.json" -o "type=oci,dest=$tmp/image,tar=false" "$@"
python3 "$(dirname "$0")/check-server-image.py" "$tmp/image" --platform "$platforms" || {
  echo "push-server-image.sh: the image is wrong: nothing was pushed or tagged" >&2; exit 1
}
[ "$push" = 1 ] || { echo "checked, not pushed"; exit 0; }

# push the files that were checked, not another build of them: an image that is nothing but the checked one
digest=$(sed -n 's/.*"containerimage.digest": *"\(sha256:[0-9a-f]*\)".*/\1/p' "$tmp/built.json" | head -1)
[ -n "$digest" ] || { echo "push-server-image.sh: buildx didn't say what it built: nothing was pushed or tagged" >&2; exit 1; }
mkdir "$tmp/empty"
# shellcheck disable=SC2086 # (a list of -t options)
echo "FROM checked" | docker buildx build --platform "$platforms" --provenance=false --build-context "checked=oci-layout://$tmp/image@$digest" \
  $tags --push -f - "$tmp/empty"
echo "pushed$(echo "$tags" | sed 's/ -t / /g')"
