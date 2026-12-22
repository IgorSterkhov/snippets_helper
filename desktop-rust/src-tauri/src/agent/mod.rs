//! Local content/recovery foundation; not registered as an IPC or Tauri surface.
mod history;
mod ownership;
mod store;
mod types;
mod permissions;
pub(crate) mod runtime;
pub(crate) mod dispatch;
pub(crate) mod journal;
mod protocol;
mod read;
mod write;
#[cfg(any(unix, windows))]
mod ipc;
pub mod backup;
pub mod ui;
mod service;
mod private_fs;
#[cfg(all(feature = "portable-qa", any(windows, test)))]
pub(crate) mod qa_profile;
pub use history::{apply_group, undo_operation, undo_record};
pub use history::{history_revisions, history_storage_bytes, list_history};
pub use ownership::bind_initial_owner;
pub(crate) use ownership::{bind_sync_owners, deferred_sync_tasks, verify_sync_owner};
pub use store::get_record;
pub use types::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(all(test, any(unix, windows)))]
mod ipc_tests;
#[cfg(all(test, unix))]
mod runtime_tests;
