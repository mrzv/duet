//! Sizes of signature windows and of batches, which both sides agree on.

use color_eyre::eyre::{eyre, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SIGNATURE_WINDOW_MIN: usize = 1024;
pub const DEFAULT_SIGNATURE_WINDOW_MAX: usize = 64 * 1024;
pub const DEFAULT_DETAIL_CHUNK_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_DETAIL_BATCH_FRAMES: usize = 256;
pub const DEFAULT_DETAIL_BATCH_PAYLOAD_BYTES: usize = DEFAULT_DETAIL_CHUNK_BYTES;
const MAX_SIGNATURE_WINDOW: u32 = 16 * 1024 * 1024;
const MAX_DETAIL_CHUNK_BYTES: u32 = 64 * 1024 * 1024;
const MAX_DETAIL_BATCH_FRAMES: u32 = 4096;
const MAX_DETAIL_BATCH_PAYLOAD_BYTES: u32 = 64 * 1024 * 1024;
const ENV_SIGNATURE_WINDOW_MIN: &str = "DUET_SYNC_SIGNATURE_WINDOW_MIN";
const ENV_SIGNATURE_WINDOW_MAX: &str = "DUET_SYNC_SIGNATURE_WINDOW_MAX";
const ENV_DETAIL_CHUNK_BYTES: &str = "DUET_SYNC_DETAIL_CHUNK_BYTES";
const ENV_DETAIL_BATCH_FRAMES: &str = "DUET_SYNC_DETAIL_BATCH_FRAMES";
const ENV_DETAIL_BATCH_PAYLOAD_BYTES: &str = "DUET_SYNC_DETAIL_BATCH_PAYLOAD_BYTES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureWindowConfig {
    pub min: usize,
    pub max: usize,
}

impl SignatureWindowConfig {
    pub fn normalized(self) -> Self {
        let min = self.min.max(1);
        let max = self.max.max(min);
        Self { min, max }
    }

    pub fn window_for_size(self, size: u64) -> usize {
        let config = self.normalized();
        let window = size.isqrt().max(config.min as u64);
        window.min(config.max as u64) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTuningRequest {
    pub preferred: SyncTuning,
}

impl SyncTuningRequest {
    pub fn preferred() -> Self {
        Self {
            preferred: SyncTuning::preferred_with_env(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTuning {
    pub signature_window_min: u32,
    pub signature_window_max: u32,
    pub detail_chunk_bytes: u32,
    pub detail_batch_frames: u32,
    pub detail_batch_payload_bytes: u32,
}

impl SyncTuning {
    pub fn preferred() -> Self {
        Self {
            signature_window_min: DEFAULT_SIGNATURE_WINDOW_MIN as u32,
            signature_window_max: DEFAULT_SIGNATURE_WINDOW_MAX as u32,
            detail_chunk_bytes: DEFAULT_DETAIL_CHUNK_BYTES as u32,
            detail_batch_frames: DEFAULT_DETAIL_BATCH_FRAMES as u32,
            detail_batch_payload_bytes: DEFAULT_DETAIL_BATCH_PAYLOAD_BYTES as u32,
        }
    }

    pub fn preferred_with_env() -> Self {
        Self::preferred().with_env_overrides_from(|name| std::env::var(name).ok())
    }

    fn with_env_overrides_from(mut self, mut get: impl FnMut(&str) -> Option<String>) -> Self {
        if let Some(value) = get(ENV_SIGNATURE_WINDOW_MIN).and_then(|value| value.parse().ok()) {
            self.signature_window_min = value;
        }
        if let Some(value) = get(ENV_SIGNATURE_WINDOW_MAX).and_then(|value| value.parse().ok()) {
            self.signature_window_max = value;
        }
        if let Some(value) = get(ENV_DETAIL_CHUNK_BYTES).and_then(|value| value.parse().ok()) {
            self.detail_chunk_bytes = value;
        }
        if let Some(value) = get(ENV_DETAIL_BATCH_FRAMES).and_then(|value| value.parse().ok()) {
            self.detail_batch_frames = value;
        }
        if let Some(value) =
            get(ENV_DETAIL_BATCH_PAYLOAD_BYTES).and_then(|value| value.parse().ok())
        {
            self.detail_batch_payload_bytes = value;
        }
        self.normalized()
    }

    pub fn normalized(self) -> Self {
        let signature_window_min = self.signature_window_min.clamp(1, MAX_SIGNATURE_WINDOW);
        let signature_window_max = self
            .signature_window_max
            .clamp(signature_window_min, MAX_SIGNATURE_WINDOW);
        Self {
            signature_window_min,
            signature_window_max,
            detail_chunk_bytes: self.detail_chunk_bytes.clamp(1, MAX_DETAIL_CHUNK_BYTES),
            detail_batch_frames: self.detail_batch_frames.clamp(1, MAX_DETAIL_BATCH_FRAMES),
            detail_batch_payload_bytes: self
                .detail_batch_payload_bytes
                .clamp(1, MAX_DETAIL_BATCH_PAYLOAD_BYTES),
        }
    }

    pub fn negotiate(self, peer: Self) -> Self {
        let local = self.normalized();
        let peer = peer.normalized();
        let signature_window_min = local.signature_window_min.max(peer.signature_window_min);
        let signature_window_max = local
            .signature_window_max
            .min(peer.signature_window_max)
            .max(signature_window_min);
        Self {
            signature_window_min,
            signature_window_max,
            detail_chunk_bytes: local.detail_chunk_bytes.min(peer.detail_chunk_bytes),
            detail_batch_frames: local.detail_batch_frames.min(peer.detail_batch_frames),
            detail_batch_payload_bytes: local
                .detail_batch_payload_bytes
                .min(peer.detail_batch_payload_bytes),
        }
        .normalized()
    }

    pub fn signature_window_config(self) -> SignatureWindowConfig {
        let tuning = self.normalized();
        SignatureWindowConfig {
            min: tuning.signature_window_min as usize,
            max: tuning.signature_window_max as usize,
        }
    }

    pub fn detail_chunk_bytes(self) -> usize {
        self.normalized().detail_chunk_bytes as usize
    }

    pub fn detail_batch_frames(self) -> usize {
        self.normalized().detail_batch_frames as usize
    }

    pub fn detail_batch_payload_bytes(self) -> usize {
        self.normalized().detail_batch_payload_bytes as usize
    }
}

pub(super) fn validate_signature_window(window: usize) -> Result<()> {
    if window == 0 || window > MAX_SIGNATURE_WINDOW as usize {
        return Err(eyre!(
            "invalid signature window {}, expected 1..={}",
            window,
            MAX_SIGNATURE_WINDOW
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
