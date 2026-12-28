//! Changing one side to match the other.
//!
//! `plan` divides the changes into waves, `stream` exchanges the contents they need, `apply`
//! stages those, and `commit` publishes them.

mod apply;
mod capacity;
mod change;
mod commit;
mod cow;
mod directory;
mod durability;
mod metadata;
mod output;
mod plan;
mod preflight;
mod removal;
mod staging;
mod stream;
#[cfg(test)]
mod testing;
mod tuning;
mod validate;
mod verify;

#[allow(unused_imports)]
pub use crate::rustsync::Signature;

pub use apply::DetailApplier;
pub use capacity::{
    can_use_clones, staging_filesystem_info, staging_filesystem_info_with_clone_probe,
    StagingFilesystemInfo,
};
pub(crate) use change::applied_change;
pub(crate) use commit::duration_us;
pub use commit::{
    PreparedApply, PreparedApplyReport, StagedCommitProfile, StagedMarkerLifecycleProfile,
};
pub(crate) use directory::{
    directory_path_identity, open_directory_for_access, output_parent, path_component_cstring,
    restore_parent_guard, unlinkat, verify_path_identity, DirectoryIdentity, FileIdentity,
    WritableDirGuard,
};
pub(crate) use durability::{
    create_dir_all_durable, retire_dir_mode, sync_directory, sync_retained_directory,
    MutationDurabilityLedger,
};
pub(crate) use metadata::synced_mode;
pub use plan::{
    file_metadata_targets, hard_linked_files, plan_staging_waves, HardLinkedTargets, StagingBudget,
    StagingPolicy, StagingReserve, StagingWave, StagingWavePlan,
};
pub use preflight::{preflight_apply_report, preflight_apply_with_policy, preflight_state_save};
pub(crate) use removal::remove_quarantined_ignored_path;
#[allow(unused_imports)]
pub use removal::RemovalBlocker;
pub use removal::{ApplyOptions, ApplyPreflightReport, RemovalBlockerType, ScanPolicy};
pub(crate) use staging::{is_staged_output_name, temp_nonce};
pub use stream::{
    detail_frame_transfer_bytes, detail_frames_transfer_bytes, detail_transfer_bytes,
    get_signatures_with_config, ApplyStreamId, DetailFrame, DetailPayload, DetailProducer,
    DetailStreamId, FileByteChunk, SignatureWithPath,
};
#[allow(unused_imports)]
pub use tuning::{
    SignatureWindowConfig, DEFAULT_DETAIL_BATCH_FRAMES, DEFAULT_DETAIL_BATCH_PAYLOAD_BYTES,
    DEFAULT_DETAIL_CHUNK_BYTES, DEFAULT_SIGNATURE_WINDOW_MAX, DEFAULT_SIGNATURE_WINDOW_MIN,
};
pub use tuning::{SyncTuning, SyncTuningRequest};
#[allow(unused_imports)]
pub use validate::{safe_join, validate_relative_path};
pub use validate::{
    validate_actions, validate_entries, validate_scan_path, validate_strong_actions,
};
pub(crate) use validate::{
    validate_changes, validate_manifest, validate_manifest_order, validate_strong_change,
};
#[cfg(test)]
pub(crate) use verify::content_digest;
