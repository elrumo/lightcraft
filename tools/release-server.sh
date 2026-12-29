#!/bin/sh
# Builds the sync server's release on this Mac, from the committed code (HEAD), instead of in GitHub Actions
# (.github/workflows/server.yml, which stays the way to get the Windows zips). See docs/releasing.md.
#
#   tools/release-server.sh                       # builds the zips in dist/release/server (nothing leaves this Mac)
#   tools/release-server.sh --upload              # and puts them on a DRAFT GitHub release server-v<version>
#   tools/release-server.sh --upload --publish    # and publishes it (the release the macOS installer downloads)
#   tools/release-server.sh --docker              # and builds + pushes the Docker image (amd64 + arm64) to Docker Hub
#   Also builds LightBites-Server.dmg (LightBites Server.app: opening it installs the server, as install.sh does).
#   --generate-notes                             # generate GitHub release notes via LiteLLM (needs --upload)
#   --version 0.14.0   --image user/name (default elrumo/lightbites-server)   --skip-linux   --skip-intel
#
# Builds: macOS arm64 and x86_64 (cargo, here), Linux x86_64 and aarch64 (cross-built in Docker, the image's own
# server stage). No Windows (needs a Windows toolchain: use the workflow). Needs: rust (+ wasm32 target and
# wasm-bindgen-cli, as for `cargo xtask web`), docker (OrbStack/Docker Desktop) for Linux and --docker, gh for --upload.
set -eu

version="" image=elrumo/lightbites-server upload=0 publish=0 docker_push=0 linux=1 intel=1 generate_notes=0
while [ $# -gt 0 ]; do
  case "$1" in
    --version) version=$2; shift ;;
    --image) image=$2; shift ;;
    --upload) upload=1 ;;
    --publish) publish=1 ;;
    --docker) docker_push=1 ;;
    --generate-notes) generate_notes=1 ;;
    --skip-linux) linux=0 ;;
    --skip-intel) intel=0 ;;
    *) echo "unknown option $1 (see the top of this file)" >&2; exit 1 ;;
  esac
  shift
done
[ "$publish" = 0 ] || [ "$upload" = 1 ] || { echo "--publish needs --upload" >&2; exit 1; }
[ "$generate_notes" = 0 ] || [ "$upload" = 1 ] || { echo "--generate-notes needs --upload" >&2; exit 1; }

# this checkout has several remotes (origin, upstream): tell gh which repository the release is on
export GH_REPO=${GH_REPO:-elrumo/lightbites-server}

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[ -n "$version" ] || version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
echo "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$' || { echo "not a version: $version" >&2; exit 1; }
commit=$(git rev-parse --short=10 HEAD)
tag="server-v$version"
out="$root/dist/release/server"

src=$(mktemp -d)
trap 'rm -rf "$src"' EXIT
if [ "$generate_notes" = 1 ]; then
  echo "== generating release notes"
  python3 "$root/tools/server-release-notes.py" --version "$version" > "$src/release-notes.md"
  printf '\nDocker: `docker pull %s:%s`\n\nSetup and troubleshooting: https://lightbites.app/server\n' "$image" "$version" >> "$src/release-notes.md"
fi
git archive HEAD | tar -x -C "$src"
cp .dockerignore "$src"/ 2>/dev/null || true
rm -rf "$out" && mkdir -p "$out" "$src/_pkg"
echo "== LightCraft Server $version from commit $commit"

# the version and commit the admin page shows (there is no .git in the archive)
export LIGHTCRAFT_VERSION=$version LIGHTCRAFT_COMMIT=$commit
# LightBites' name, links, icon and telemetry for the build (apps/lightcraft-server/build.rs reads them)
set -a
. "$root/packaging/lightbites-server/brand.env"
set +a
target_dir=${CARGO_TARGET_DIR:-$src/target}

echo "== web app"
(cd "$src" && cargo xtask web)
web="$src/_pkg/web"
mkdir -p "$web"
find "$target_dir/web-site" -maxdepth 1 -type f -exec cp {} "$web/" \;
test -f "$web/index.html"

# Developer ID signing + notarisation (as macos-dmg.sh): the identity from SERVER_SIGN_IDENTITY, else the first
# "Developer ID Application" in the keychain; notarising needs APPLE_ID, APPLE_PASSWORD and APPLE_TEAM_ID.
# Without an identity the zips are unsigned and --publish is refused.
signed=1
identity="${SERVER_SIGN_IDENTITY:-$(security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Developer ID Application/ {print $2; exit}')}"
if [ -z "$identity" ]; then signed=0; echo "!! no Developer ID Application identity: the zips will be unsigned"; fi
sign() { [ "$signed" = 0 ] || { codesign --force --timestamp --options runtime --sign "$identity" "$1" && codesign --verify --strict "$1"; }; }
notarise() {
  [ "$signed" = 1 ] || return 0
  if [ -z "${APPLE_ID:-}" ] || [ -z "${APPLE_PASSWORD:-}" ] || [ -z "${APPLE_TEAM_ID:-}" ]; then
    signed=0; echo "!! APPLE_ID/APPLE_PASSWORD/APPLE_TEAM_ID missing: $1 is signed but not notarised"; return 0
  fi
  xcrun notarytool submit "$1" --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID" --wait --timeout 30m --output-format json | tee "$src/_pkg/notary.json"
  grep -q '"status" *: *"Accepted"' "$src/_pkg/notary.json" || { echo "release-server.sh: notarisation of $1 was not accepted" >&2; exit 1; }
}

package() { # package <system> <binary> [menu-bar binary]
  name="lightbites-server-$version-$1"
  d="$src/_pkg/$name"
  rm -rf "$d" && mkdir -p "$d"
  cp "$2" "$d/lightbites-server" && chmod 755 "$d/lightbites-server"
  sign "$d/lightbites-server"
  # the Mac zips carry the menu-bar app (status, Start, Stop) beside the server
  if [ -n "${3:-}" ]; then cp "$3" "$d/lightbites-menubar" && chmod 755 "$d/lightbites-menubar" && sign "$d/lightbites-menubar"; fi
  cp -R "$web" "$d/web"
  cp LICENSE-MIT LICENSE-APACHE NOTICE "$d/"
  cp docs/self-hosting.md "$d/README-self-hosting.md"
  (cd "$src/_pkg" && ditto -c -k --keepParent "$name" "$out/$name.zip")
  notarise "$out/$name.zip"
  echo "   $out/$name.zip"
}

mac() { # mac <rust target> <system>
  echo "== $2"
  rustup target add "$1" >/dev/null
  (cd "$src" && cargo build --release --locked -p lightcraft-server -p lightbites-menubar --target "$1")
  package "$2" "$target_dir/$1/release/lightcraft-server" "$target_dir/$1/release/lightbites-menubar"
}
mac aarch64-apple-darwin macos-arm64
[ "$intel" = 0 ] || mac x86_64-apple-darwin macos-x86_64

# what the Mac that builds it can run: it starts, answers /health, serves the web app
if [ "$(uname -m)" = arm64 ]; then
  echo "== smoke test (macos-arm64)"
  exe="$target_dir/aarch64-apple-darwin/release/lightcraft-server"
  "$exe" --version
  data=$(mktemp -d)
  LIGHTCRAFT_DATA="$data" LIGHTCRAFT_LISTEN=127.0.0.1:18081 LIGHTCRAFT_WEB="$web" "$exe" serve >/dev/null 2>&1 &
  pid=$!
  ok=0
  for _ in $(seq 1 40); do "$exe" health --listen 127.0.0.1:18081 >/dev/null 2>&1 && ok=1 && break; sleep 1; done
  curl -fsS http://127.0.0.1:18081/ | grep -qi '<html' || ok=0
  kill $pid 2>/dev/null || true
  rm -rf "$data"
  [ "$ok" = 1 ] || { echo "the smoke test failed" >&2; exit 1; }
fi

# LightBites Server.app on a DMG, for people who don't use Terminal: opening the app installs the server it carries
# as the one-line installer does (apps/lightbites-menubar, `run_app`). Universal unless --skip-intel. The name has no
# version, so https://github.com/<repo>/releases/latest/download/LightBites-Server.dmg is always the newest.
echo "== LightBites Server.app + DMG"
app="$src/_pkg/dmg/LightBites Server.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for bin in lightcraft-server:lightbites-server lightbites-menubar:lightbites-menubar; do
  from=${bin%%:*} to=${bin#*:}
  set -- "$target_dir/aarch64-apple-darwin/release/$from"
  [ "$intel" = 0 ] || set -- "$@" "$target_dir/x86_64-apple-darwin/release/$from"
  lipo -create "$@" -output "$app/Contents/MacOS/$to"
done
cp -R "$web" "$app/Contents/Resources/web"
iconset="$src/_pkg/AppIcon.iconset"
mkdir -p "$iconset"
for px in 16 32 128 256; do
  sips -z $px $px apps/lightbites-menubar/assets/dock-256.png --out "$iconset/icon_${px}x${px}.png" >/dev/null
  [ $px = 256 ] || sips -z $((px * 2)) $((px * 2)) apps/lightbites-menubar/assets/dock-256.png --out "$iconset/icon_${px}x${px}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>LightBites Server</string>
  <key>CFBundleDisplayName</key><string>LightBites Server</string>
  <key>CFBundleIdentifier</key><string>com.elrumo.lightbites.server</string>
  <key>CFBundleExecutable</key><string>lightbites-menubar</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHumanReadableCopyright</key><string>MIT OR Apache-2.0</string>
</dict>
</plist>
PLIST
sign "$app/Contents/MacOS/lightbites-server"
# unsigned: an ad-hoc seal still, so a downloaded copy gets macOS's "Open Anyway" and not "damaged"
# (lipo's universal binaries lose the linker's ad-hoc signature: the nested server needs its own first)
if [ "$signed" = 1 ]; then
  codesign --force --timestamp --options runtime --sign "$identity" "$app"
else
  codesign --force --sign - "$app/Contents/MacOS/lightbites-server" && codesign --force --sign - "$app"
fi
codesign --verify --strict "$app"
ln -s /Applications "$src/_pkg/dmg/Applications"
dmg="$out/LightBites-Server.dmg"
hdiutil create -volname "LightBites Server" -srcfolder "$src/_pkg/dmg" -fs HFS+ -format UDZO -imagekey zlib-level=9 -ov "$dmg" >/dev/null
sign "$dmg"
notarise "$dmg"
[ "$signed" = 0 ] || xcrun stapler staple "$dmg"
echo "   $dmg"

# kfg (Kiri Forge), like BuildKit on Kiri, uses a base image that is in Kiri's local store for every platform (an
# amd64 build on a local arm64 debian gets arm64): refuse to build with one there (measured 2026-11-30)
guard_local_bases() {
  for b in rust:1-bookworm debian:bookworm-slim; do
    if docker image inspect "$b" >/dev/null 2>&1; then echo "$b is in Kiri's local store: docker rmi $b, then run again" >&2; exit 1; fi
  done
}

if [ "$linux" = 1 ]; then
  echo "== linux (in Docker)"
  guard_local_bases
  lin=$(mktemp -d)
  # the lite stage holds just the program: export its files and take it out (with the DSN, as the Docker Hub image:
  # without it the program sends no heartbeat and no Bugsink reports)
  kfg build --platform linux/amd64,linux/arm64 -f apps/lightcraft-server/Dockerfile --target lite \
    --build-arg "LIGHTCRAFT_VERSION=$version" --build-arg "LIGHTCRAFT_COMMIT=$commit" \
    --build-arg SERVER_BRAND=packaging/lightbites-server/brand.env -o "type=local,dest=$lin" "$src"
  package linux-x86_64 "$lin/linux_amd64/usr/local/bin/lightcraft-server"
  package linux-aarch64 "$lin/linux_arm64/usr/local/bin/lightcraft-server"
  rm -rf "$lin"
fi

(cd "$out" && shasum -a 256 ./*.zip ./*.dmg | sed 's| \./| |' > SHA256SUMS-server.txt && cat SHA256SUMS-server.txt)

if [ "$docker_push" = 1 ]; then
  echo "== Docker Hub: $image"
  guard_local_bases
  minor=${version%.*}
  # BuildKit, not Forge: images Forge pushed (0.21.1 to 0.23.0) had every file it wrote owned by this Mac's user, /data
  # too, so the server (uid 10001) couldn't write in a new volume
  common="--platform linux/amd64,linux/arm64 -f apps/lightcraft-server/Dockerfile --build-arg LIGHTCRAFT_VERSION=$version --build-arg LIGHTCRAFT_COMMIT=$commit --label org.opencontainers.image.version=$version --label org.opencontainers.image.source=https://github.com/elrumo/lightcraft"
  # shellcheck disable=SC2086
  docker buildx build $common --build-arg SERVER_BRAND=packaging/lightbites-server/brand.env --target lite -t "$image:$version" --push "$src"
  # tried as a new install before anybody gets it by default (run this again to replace a version that fails)
  "$root/tools/check-server-image.sh" "$image:$version"
  case "$version" in
    *-*) ;; # a prerelease: its own version only
    *) docker buildx imagetools create -t "$image:$minor" -t "$image:latest" "$image:$version" ;;
  esac
fi

if [ "$upload" = 1 ]; then
  echo "== GitHub release $tag"
  git branch -r --contains HEAD | grep -q . || echo "   note: commit $commit is not pushed yet; the release's tag will point at the remote's default branch"
  mergedsums=$(mktemp)
  if gh release view "$tag" --repo "$GH_REPO" >/dev/null 2>&1; then
    # a release that exists (a draft, or Windows zips from the workflow): add to it, keeping the checksums of its other zips
    old=$(mktemp)
    if gh release download "$tag" --repo "$GH_REPO" -p SHA256SUMS-server.txt -O "$old" 2>/dev/null; then
      awk 'NR == FNR { new[$2] = 1; next } !($2 in new)' "$out/SHA256SUMS-server.txt" "$old" > "$mergedsums"
    fi
    rm -f "$old"
    cat "$out/SHA256SUMS-server.txt" >> "$mergedsums"
    sort -k2 "$mergedsums" > "$out/SHA256SUMS-server.txt"
    gh release upload "$tag" "$out"/* --clobber --repo "$GH_REPO"
    if [ "$generate_notes" = 1 ]; then gh release edit "$tag" --notes-file "$src/release-notes.md" --repo "$GH_REPO"; fi
  else
    notes="Self-hosted LightBites sync server. Docker: \`docker pull $image:$version\`. Mac: \`curl -fsSL https://raw.githubusercontent.com/elrumo/lightcraft/main/apps/lightcraft-server/install.sh | sh\`. Setup and troubleshooting: https://lightbites.app/server"
    flags="--draft"
    case "$version" in *-*) flags="$flags --prerelease" ;; esac
    # shellcheck disable=SC2086
    if [ "$generate_notes" = 1 ]; then
      gh release create "$tag" "$out"/* $flags --title "LightBites Server v$version" --notes-file "$src/release-notes.md" --repo "$GH_REPO"
    else
      gh release create "$tag" "$out"/* $flags --title "LightBites Server v$version" --notes "$notes" --repo "$GH_REPO"
    fi
  fi
  rm -f "$mergedsums"
  if [ "$publish" = 1 ] && [ "$signed" = 0 ]; then echo "release-server.sh: the Mac zips are not signed and notarised: not publishing" >&2; exit 1; fi
  if [ "$publish" = 1 ]; then
    gh release edit "$tag" --draft=false
    echo "   published: https://github.com/$GH_REPO/releases/tag/$tag"
  else
    echo "   draft created: https://github.com/$GH_REPO/releases (open it and click Publish, or re-run with --publish)"
  fi
fi
echo "== done: $out"
