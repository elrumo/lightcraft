//! The frontend runtime every LightCraft UI shares (L4, above the engine).
//!
//! The engine is the document and its commands; this crate is what a frontend runs around it so
//! that two UIs (egui on desktop, web and iOS; a native frontend through the engine host) behave the
//! same without writing anything twice:
//!
//! - [`region`]: sharp zoomed views: the whole-frame render's size, and the window of the frame on
//!   screen rendered at the zoom scale.
//! - [`render`]: the render queue: per-slot requests, de-duplication and priorities, stand-ins,
//!   stage caches for slider drags, draft sizing, and what each slot shows (in the frontend's own
//!   form, through [`render::Present`]).
//! - [`export`]: Export Now with the desktop app's parameters, for frontends without an export
//!   dialog of their own (the MCP server's headless backend, native frontends).
//! - [`startup`]: how a mobile app opens its library, sizes its memory budget and keeps its
//!   staging folders (both iOS apps).
//! - [`libraries`]: switching libraries, making a new one, the recent list, and a library
//!   described without opening it (egui's File menu, a native frontend's library list).
//! - [`import`]: importing in the background: the scan the review shows, files readied on a
//!   worker in batches, each added to the catalog between frames or ticks.
//! - [`faces`]: how fast face recognition's background scan may work, from what the user is doing.
//! - [`similar`]: Find Similar Photos on a worker thread, with its activity row.
//! - [`superres`]: AI Super Resolution on a worker thread, with its activity row.
//! - [`sync`]: self-hosted sync driven from the frontend's loop (requests on worker threads, answers
//!   applied between frames or ticks).
//! - `host` (native only): the engine on a thread of its own, driven by JSON requests and
//!   answering with events and leased pictures, for a frontend that isn't Rust (`docs/engine-host.md`).
//!
//! The rule (`CLAUDE.md`, *Non-negotiables*): when a second UI first needs logic that sits in
//! `ui-egui`, it moves here (threads, scheduling, background pumps, post-command policy), to the
//! engine (session behaviour, as a command) or to `geom` / `develop` / `color` (geometry and edit
//! math), and egui switches to it in the same change. No UI toolkit below L5: nothing here knows egui.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod browse;
pub mod clock;
pub mod export;
#[cfg(not(target_arch = "wasm32"))]
pub mod external_edit;
pub mod faces;
#[cfg(not(target_arch = "wasm32"))]
pub mod host;
pub mod import;
pub mod keys;
pub mod libraries;
pub mod lightroom;
pub mod local;
pub mod merge;
pub mod region;
pub mod render;
pub mod sidebar;
pub mod similar;
pub mod startup;
pub mod superres;
pub mod sync;
pub mod ui_commands;
