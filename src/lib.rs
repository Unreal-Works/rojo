// Recursion limit bump is to support Ritz, a JSX-like proc macro used for
// Rojo's web UI currently.
#![recursion_limit = "1024"]

pub mod cli;

#[cfg(test)]
mod tree_view;

mod change_processor;
mod glob;
mod json;
mod lua_ast;
mod message_queue;
mod multimap;
mod path_serializer;
mod project;
mod resolution;
mod rojo_ref;
mod serve_session;
mod session_id;
mod snapshot;
mod snapshot_middleware;
mod syncback;
mod variant_eq;
mod web;

// TODO: Work out what we should expose publicly

pub use memofs;
pub use project::*;
pub use rojo_ref::*;
pub use serve_session::{ServeSession, TreeHook};
pub use session_id::SessionId;
pub use snapshot::{
    apply_patch_set, compute_patch_set, AppliedPatchSet, InstanceContext, InstanceMetadata,
    InstanceSnapshot, InstanceWithMeta, InstanceWithMetaMut, PatchAdd, PatchSet, PatchUpdate,
    RojoDescendants, RojoTree,
};
pub use snapshot_middleware::{snapshot_from_vfs, Middleware, ScriptType};
pub use syncback::{
    syncback_live_instance, syncback_live_remove, syncback_loop, FsSnapshot, LiveRemoveRequest,
    LiveSyncbackRequest, SyncbackData, SyncbackSnapshot,
};
pub use web::interface as web_api;
pub use web::{EviHandler, EviHook, EviRequest, EviResponse, EviRouter, LiveServer};
