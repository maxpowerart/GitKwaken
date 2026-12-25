//! Lore support: a client for Epic Games' `lore` command line tool.
//!
//! GitKwaken does not link Lore's library. Every request is one `lore --json`
//! process; its events (one JSON object per line) are read by [`event`] and
//! turned into the types of [`model`]. Lore is pre-1.0, so unknown events,
//! fields and values are ignored, and a failed command is reported with the
//! message Lore itself gives.
//!
//! [`LoreSession`] is what the UI talks to: like `gk_core::Session` it hands
//! out immutable snapshots and runs every command on background threads.

pub mod client;
pub mod event;
pub mod model;
pub mod patch;
pub mod repo;
pub mod session;
pub mod tool;

pub use client::{Lore, LoreError, Side};
pub use event::Event;
pub use model::{
    Action, Branch, FileEntry, Files, GitOrigin, Lock, Revision, RevisionDetails, RevisionFile,
    StatusInfo,
};
pub use repo::{LoreRepo, find_lore_dir, is_lore_url, wants_lore};
pub use session::{LoreSession, LoreSnapshot, LoreTarget, Refresh, RemoteInfo};
