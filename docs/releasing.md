# Releasing LightCraft

The release pipeline is [`.github/workflows/release.yml`](../.github/workflows/release.yml).
It runs on every push to the `release` branch. A maintainer can also dispatch it manually, with
an optional version override such as `1.2.0-rc.1`; the release environment's branch restrictions
still apply.

## Prepare and start a release

1. Merge the release-ready changes into `release`.
2. Set the workspace version in `Cargo.toml` (for example, with `cargo xtask version set 1.2.0`).
   For a manual workflow run, the version input can override the workspace version for that run.
   Use a semantic version such as `1.2.0` or `1.2.0-rc.1`; versions containing a hyphen are
   marked as prereleases.
3. Push to `release`, or dispatch the workflow on `release` (a dispatch on another branch is a dry run; see below).
4. Check the workflow run and its artifacts. On success, the workflow creates or updates a **draft**
   GitHub Release named `LightCraft v<version>`, targeted at the commit that triggered the run.
   Review the draft and its `SHA256SUMS.txt`, then publish it in GitHub Releases when ready.

The workflow replaces assets when it updates an existing draft. It stops rather than overwriting a
release that has already been published, so bump the version before producing another release.

## Releasing the server

The sync server has its own pipeline, [`.github/workflows/server.yml`](../.github/workflows/server.yml): push a tag
`server-v<version>` (for example `git tag server-v0.14.0 && git push origin server-v0.14.0`) or run it by hand with a
version. It builds the web app once, then:

- a zip per system (`macos-arm64`, `macos-x86_64`, `linux-x86_64`, `linux-aarch64`, `windows-x86_64`,
  `windows-arm64`) holding `lightbites-server`, its `web` folder and the licences, each smoke-tested (starts, answers
  `/health`, serves the web app);
- the multi-platform lite image (`linux/amd64`, `linux/arm64`) on Docker Hub as
  `elrumo/lightbites-server:<version>`, `:<major.minor>` and `:latest` (prereleases get only their exact version);
- a draft GitHub release `LightBites Server v<version>` in `elrumo/lightbites-server`, with the zips and
  `SHA256SUMS-server.txt`.

### From your own Mac instead

[`tools/release-server.sh`](../tools/release-server.sh) builds the same release on a Mac, from the committed code
(`HEAD`), with no GitHub Actions minutes and no secrets:

```sh
make push                                    # build and publish to Docker Hub and GitHub
make push VERSION=0.14.0                     # select a version (default: workspace version)
make push RELEASE_NOTES=1                    # generate release notes with LiteLLM before publishing
tools/release-server.sh                      # builds the zips in dist/release/server (nothing leaves the Mac)
tools/release-server.sh --upload             # also puts them on a draft release server-v<version>
tools/release-server.sh --upload --publish   # also publishes it: the Mac installer downloads published releases
tools/release-server.sh --docker             # also builds and pushes the Docker image (log in with `docker login` first)
```

`--docker` pushes through [`tools/push-server-image.sh`](../tools/push-server-image.sh), as `make push-server` does. It
builds the image with BuildKit, checks on every platform that `/data` belongs to uid 10001 and the system's files to root
([`tools/check-server-image.py`](../tools/check-server-image.py)) and pushes those same files; a wrong image is neither
pushed nor tagged. To look at a published image:

```sh
docker run --rm --entrypoint stat elrumo/lightbites-server:latest -c %u:%g /data      # 10001:0
```

`release-server.sh` builds macOS arm64 and x86_64 with cargo, and Linux x86_64 and aarch64 inside Docker (the image's own cross-build),
checks that the Mac build starts and serves, and writes `SHA256SUMS-server.txt`. It has no Windows build: run the
workflow by hand (Actions > Server > Run workflow, "publish") afterwards to add the Windows zips; the workflow
merges its checksums with the ones already on the release (and replaces the zips it also builds). A tag push for a
release that is already published from a Mac does nothing, so publishing from the Mac does not start a second build.
Options: `--version`, `--image`, `--skip-linux`, `--skip-intel`.

`--generate-notes` (or `make push RELEASE_NOTES=1`) sends commit subjects since the previous reachable
`server-v*` tag for the server, apphost, catalog and self-hosting guide to the `mimo-v2.6-pro` model through LiteLLM, using `LITELLM_API_BASE_URL` and
`LITELLM_API_KEY` from `apps/lightbites-web/.env` or the environment. It updates existing release notes too;
without the flag, existing notes are preserved and new releases receive the generic description. Set
`RELEASE_NOTES_BASE` to a local Git ref to select a different starting point. Generation fails before building or
publishing if no baseline or usable response is available. Review generated notes for accuracy before publishing;
use `tools/release-server.sh --upload --generate-notes` to leave the release as a draft.

Set repository secret `DOCKERHUB_TOKEN` (write access to `elrumo/lightbites-server`) and
`LIGHTBITES_SERVER_RELEASE_TOKEN` (contents write access to `elrumo/lightbites-server`). The workflow embeds the
public Bugsink ingest DSN, overridable with the `LIGHTBITES_BUGSINK_DSN` repository variable. A manual run without
"publish" only builds (the dry run). The Mac programs are signed with the Developer ID
certificate (hardened runtime) and the zip is notarised, using the same `APPLE_*` and `KEYCHAIN_PASSWORD` secrets as
`release.yml`; `tools/release-server.sh` does the same from a Mac (identity from `SERVER_SIGN_IDENTITY` or the keychain,
`APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID` to notarise) and refuses `--publish` for unsigned zips. A zip can't be
stapled, so Gatekeeper checks the ticket online. Without the secrets the workflow warns and the Mac zips are unsigned
(the `xattr` step in [self-hosting.md](self-hosting.md) is then needed). Keep the
version at or above the app's in `Cargo.toml`: the apps and the server are updated together.

## Builds and artifacts

Release jobs build macOS universal, Windows x86/x64/ARM64, Linux x86_64/aarch64/riscv64, FreeBSD x86_64/aarch64,
and the WASM web app. The platform scripts in [`packaging/`](../packaging/) write their outputs to
`dist/release/` (the full list of files is the README's Downloads section):

- macOS: app DMG and CLI ZIP.
- Windows: MSI installer and portable ZIP for each architecture.
- Linux: AppImage (with its `.AppImage.zsync`), `.deb`, `.rpm`, and `.tar.gz` for each
  architecture (`packaging/linux/package.sh`). Each AppImage embeds
  `gh-releases-zsync|storytold|lightcraft|latest|lightcraft-*-linux-<arch>.AppImage.zsync`, so
  AppImageUpdate fetches only the changed blocks from the latest published (non-pre-) release.
- Linux riscv64: `.tar.gz` only, cross-compiled on Ubuntu 24.04 against its riscv64 ports
  libraries (so glibc 2.39 or newer), with the CLI smoke-tested under QEMU (`CROSS_*` variables
  of `packaging/linux/package.sh`).
- Flatpak: a single-file `.flatpak` bundle for each architecture, repackaged from that
  architecture's Linux tarball (`packaging/linux/flatpak-bundle.sh` with
  `packaging/linux/flatpak/ai.storyteller.lightcraft.bundle.yml`; no Rust build). The from-source
  manifest `ai.storyteller.lightcraft.yml` is for Flathub; packaging-lint keeps their runtime and
  `finish-args` identical.
- FreeBSD: `lightcraft-<version>-freebsd-<arch>.tar.gz` (x86_64 or aarch64), a `/usr/local`-style tree
  built for the shared FreeBSD 15.1-STABLE release target (`packaging/freebsd/package.sh`). Install
  with `tar -xzf <file> --strip-components 1 -C /usr/local`.
- Web: `lightcraft-web-<version>.zip`.

Only the macOS, Windows and draft-release jobs use the `release` environment. The others sign
nothing, so dispatching the workflow on a branch (`gh workflow run release.yml --ref <branch>`)
dry-runs them: the signing jobs are refused by the environment's branch rule, and the release job,
which needs them, is skipped.

The Linux builds run on Ubuntu 22.04 and target glibc 2.35 or newer. AppImages and binaries may
also require system libraries for the windowing stack; the `.deb` and `.rpm` packages declare
their runtime dependencies.

Release builds fetch the pinned [`storytold/craft-fonts`](https://github.com/storytold/craft-fonts)
revision and require it (`CRAFT_FONTS_REQUIRED=1`). Keep that pin deliberate when updating the
workflow, and bump it (in `release.yml`, five jobs, and `freebsd.yml`) whenever craft-fonts adds a face a
shipped language needs: a stale pin still builds, it just ships tofu (issue #319: v0.4.0 pinned a revision
from before Noto Sans CJK SC, so Simplified Chinese had no glyphs). Before a release, check the pin against
craft-fonts' `fonts/manifest.txt` and run `CRAFT_FONTS_DIR=../craft-fonts cargo test -p lightcraft-ui-egui i18n`,
whose glyph-coverage test checks the characters in available faces. `CRAFT_FONTS_REQUIRED=1` now also makes
the native build fail if the pinned manifest lacks Noto Sans CJK SC Regular (`Hans`), BIZ UDPGothic Regular,
Noto Sans Thai Regular (`Thai`) or Noto Sans Hebrew Regular (`Hebr`); the web build requires all but the
Chinese face and packages Noto Sans CJK SC as a separate asset.

Local macOS, Linux and Windows packaging scripts automatically use the sibling `../craft-fonts`
checkout. If it is absent, they clone it at revision
`b076417b5880bd4154bd22f00695b1d28c6bea83` (keep the pins in `packaging/fonts.sh` and
`packaging/windows/fonts.ps1` in sync with the release workflow). Existing checkouts are left untouched.
Set `CRAFT_FONTS_DIR` to use another
checkout; relative paths resolve from the workspace root. The script requires the Chinese and Japanese
UI faces and includes their OFL licences in the package. Download failures or incomplete checkouts
stop packaging with an error. `--skip-build` (`-SkipBuild` on Windows) packages existing binaries without downloading fonts or
changing what they embed; pass the same `CRAFT_FONTS_DIR` used to compile them so their licences ship.

## Signing credentials

All credentials are stored as secrets in the GitHub `release` environment. Signing is optional:
without platform signing credentials, packaging continues with unsigned artifacts and warnings.
macOS notarization is a separate optional step; when its credentials are absent, a build with a
signing identity is signed but not notarized. Configure only the platform credentials you need:

- **macOS signing:** `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, and `KEYCHAIN_PASSWORD`.
  **Notarization** additionally needs all of `APPLE_ID`, `APPLE_PASSWORD` (an app-specific
  password), and `APPLE_TEAM_ID`.
- **Windows signing:** either `WINDOWS_CERTIFICATE` and `WINDOWS_CERTIFICATE_PASSWORD`, or Azure
  Trusted Signing credentials: `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`,
  `AZURE_SIGNING_ENDPOINT`, `AZURE_SIGNING_ACCOUNT`, and `AZURE_CERT_PROFILE`.

Linux and web artifacts are not code-signed by this workflow. The release job computes SHA-256
checksums for the complete artifact set and attaches the checksum file to the draft release.

## Flatpak OCI images

The release run builds and signs the Flatpak OCI images but pushes no registry tag
(`stage-flatpak-oci: true`, storytold/craft-common-actions#536). Publishing the draft starts the
Release workflow's `flatpak-oci` job, which pushes the staged images to
`ghcr.io/storytold/lightcraft` (`<version>-<arch>` and, for a stable version, `stable-<arch>`), so
nothing reaches Flatpak users while the release is a draft. Publish in the GitHub UI or with `gh`
as yourself: a release published with the workflow's `GITHUB_TOKEN` fires no `release` event. If
the job fails, rerun it, or run the Release workflow by hand on `release` with `flatpak-oci-tag`
set to the tag (`v1.2.3`). The staged images expire with the run's artifacts (90 days by default),
so publish before then, or push to `release` again to rebuild the draft.
