//! Phone backup: copy new photos and videos from a phone to the backup
//! drive (or a staging folder on the laptop), keeping a ledger of what was
//! already taken. No UI here.

#[cfg(windows)]
mod apple;
pub mod drive;
pub mod hash;
#[cfg(windows)]
pub mod hidden;
pub mod camera;
pub mod import;
pub mod mover;
pub mod plan;
pub mod rekey;
pub mod source;
pub mod store;
#[cfg(windows)]
pub mod wpd;

#[cfg(windows)]
pub use apple::name_starting_service;
pub use drive::DriveRef;
pub use import::{backup, plan_new, NewItems, Progress, RunSummary};
pub use mover::{move_staged, replay_journal, MoveSummary};
pub use rekey::{finish_root_moves, rekey, rekey_ids, set_face_taken};
pub use source::{DeviceInfo, FolderSource, PhoneObj, PhoneSource};
pub use store::{Config, Device, SmartWait, Spread, Status, Store};

/// The file the app watches to know the library changed outside it.
pub const LIBRARY_CHANGED: &str = "library.changed";

/// Tell a running ZimaView that library.db changed (it reloads its views).
pub fn signal_library_changed(data_dir: &std::path::Path) {
    let _ = std::fs::write(data_dir.join(LIBRARY_CHANGED), store::now().to_string());
}
