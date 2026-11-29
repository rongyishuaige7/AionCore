//! Moving a folder the app has work in: every conversation, team, scheduled
//! task and project registration that names the folder, or a folder inside
//! it, is pointed at the new place in one go. Meant for a folder the user has
//! already copied or moved on disk (off a synced Desktop, say), so the work
//! that was left behind carries on there.
//!
//! Only paths the app keeps are rewritten. Message history that mentions the
//! old path stays as it was written, and nothing on disk is moved, except that
//! Claude Code's session files are copied under the new folder so those
//! conversations resume where they were.

mod claude;
mod paths;
mod plan;
mod routes;
mod sites;
mod snapshot;
mod store;

pub(crate) use routes::{RelocationState, relocation_routes};
