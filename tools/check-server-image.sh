#!/bin/sh
# Does a pushed server image work for somebody who installs it today? Run before `latest` moves to it
# (tools/release-server.sh, `make push-server`):
#
#   tools/check-server-image.sh elrumo/lightbites-server:0.23.0                # linux/amd64 and linux/arm64
#   tools/check-server-image.sh elrumo/lightbites-server:0.23.0 linux/arm64    # that platform only
#
# A new volume takes the owner of the image's /data, so the first `user add`, as the image's own user, tells whether the
# server can write there. The images from 0.21.1 to 0.23.0 couldn't: the builder had given their files the uid of the Mac
# they were built on. It runs as a build step on top of the image, which works for the platforms the image was built for,
# whatever this machine can run itself, and leaves nothing behind.
set -eu

image=${1:?usage: tools/check-server-image.sh IMAGE [PLATFORM...]}
shift
[ $# -gt 0 ] || set -- linux/amd64 linux/arm64
# (by digest: what the registry has now, not a copy of that name on this machine)
digest=$(docker buildx imagetools inspect "$image" --format '{{.Manifest.Digest}}')
bad=0
for platform; do
  if out=$(docker buildx build --no-cache --progress plain --platform "$platform" - 2>&1 <<STEP
FROM $image@$digest
RUN bad=0; \\
  [ "\$(id -u)" != 0 ] || { echo "the server runs as root"; bad=1; }; \\
  for p in /usr/local/bin/*-server; do break; done; \\
  why=\$(echo "a password to check with" | "\$p" user add check --admin 2>&1) \\
    || { echo "a new install can't add its first user: \$(echo "\$why" | tail -1)"; bad=1; }; \\
  for f in /etc/passwd /etc/shadow /usr/local/bin/*; do \\
    o=\$(stat -c %u "\$f"); [ "\$o" = 0 ] || { echo "\$f belongs to user \$o, not to root"; bad=1; }; \\
  done; \\
  exit \$bad
STEP
  ); then
    echo "$platform: $image works as a new install"
  else
    bad=1
    # what the step said (`#5 0.123 text`), or the whole build when it didn't get that far
    said=$(echo "$out" | sed -n 's/^#[0-9]* [0-9][0-9]*\.[0-9]* //p')
    echo "${said:-$out}" | sed "s|^|$platform: |" >&2
  fi
done
[ "$bad" = 0 ] || { echo "$image is not fit to be released" >&2; exit 1; }
