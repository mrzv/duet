use super::*;

#[test]
fn signature_window_config_uses_sqrt_clamped_to_limits() {
    let config = SignatureWindowConfig { min: 8, max: 64 };

    assert_eq!(config.window_for_size(0), 8);
    assert_eq!(config.window_for_size(1), 8);
    assert_eq!(config.window_for_size(256), 16);
    assert_eq!(config.window_for_size(10_000), 64);
    for size in [u64::MAX - 1, u64::MAX] {
        assert_eq!(config.window_for_size(size), 64);
        let unlimited = SignatureWindowConfig {
            min: 1,
            max: usize::MAX,
        };
        assert_eq!(unlimited.window_for_size(size), u32::MAX as usize);
    }
}

#[test]
fn signature_window_config_normalizes_invalid_limits() {
    let config = SignatureWindowConfig { min: 0, max: 0 };

    assert_eq!(config.window_for_size(1), 1);
}

#[test]
fn sync_tuning_applies_env_overrides_and_ignores_invalid_values() {
    let tuning = SyncTuning::preferred().with_env_overrides_from(|name| match name {
        ENV_SIGNATURE_WINDOW_MIN => Some("4096".to_string()),
        ENV_SIGNATURE_WINDOW_MAX => Some("33554432".to_string()),
        ENV_DETAIL_CHUNK_BYTES => Some("8388608".to_string()),
        ENV_DETAIL_BATCH_FRAMES => Some("invalid".to_string()),
        ENV_DETAIL_BATCH_PAYLOAD_BYTES => Some("536870912".to_string()),
        _ => None,
    });

    assert_eq!(tuning.signature_window_min, 4096);
    assert_eq!(tuning.signature_window_max, MAX_SIGNATURE_WINDOW);
    assert_eq!(tuning.detail_chunk_bytes, 8 * 1024 * 1024);
    assert_eq!(
        tuning.detail_batch_frames,
        DEFAULT_DETAIL_BATCH_FRAMES as u32
    );
    assert_eq!(
        tuning.detail_batch_payload_bytes,
        MAX_DETAIL_BATCH_PAYLOAD_BYTES
    );
}
