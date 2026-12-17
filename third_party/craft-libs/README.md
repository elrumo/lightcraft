# third_party/craft-libs

Five crates from [storytold/craft-libs](https://github.com/storytold/craft-libs) based on `c7a872e2f24b2c0d9aa78f25c83f342be26fcad3`, refreshed with upstream craft-libs through `f589ff485707007e814671229d0f4e77bc06968a` (MIT OR Apache-2.0; see
`LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`), merged with LightCraft fork changes:
`craft-raw`, `craft-tiff`, `craft-heif`, `craft-metadata`, and `craft-jpeg` (copied unchanged from craft-libs
`23acc704933a9a5619a5cd1cddc9bb1fb5a9b2d3`, the rev the root `Cargo.toml` pins, then given a faster baseline encoder:
a DCT on eight lanes at once, a symbol walk over the non-zero coefficients only, a bit writer that writes 32 bits at a
time and row-wise colour conversion; the output is byte-identical, pinned by `encoded_bytes_are_pinned` and checked
against the code it replaced by the `the_*_matches_*` tests in `src/encode.rs`).

Upstream LightCraft moved its raw decoders, TIFF, HEIF and metadata code into these crates (2026-11). This fork had
its own work in that code (Olympus ORF, Sony lens corrections, HEIC gain maps, the GPX writer, binned linear-raw
decode, partial big-TIFF reads, `craft_metadata::embedded_parts` and more), so the crates live here with that work preserved, and the root
`Cargo.toml` replaces the git dependencies with them through `[patch."https://github.com/storytold/craft-libs"]`.

This is its own Cargo workspace (excluded from LightCraft's), so it keeps craft-libs' lints and conventions.

When upstream LightCraft moves its craft-libs pins: diff craft-libs between the old and new commits for these five
crates and apply upstream changes while retaining the fork-owned changes.
