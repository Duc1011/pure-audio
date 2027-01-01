pub mod decoder;
pub mod engine;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[allow(unused_imports)]
pub use decoder::{
    downmix_matrix_for_channels, downmix_multichannel_frame_f64, is_track_bit_perfect_eligible,
    pack_bit_perfect_pcm, probe_track, sanitize_seek_target, scan_folder_tracks, TrackDecoder,
};
#[allow(unused_imports)]
pub use engine::{
    check_bit_perfect_volume_safety, d1_confirmation_covers_prompt, probe_d1_volume_safety,
    validate_d1_volume_confirmation, D1SafetyPrompt, D1VolumeConfirmation, DirectPlayerEngine,
    StartOptions,
};

pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "wav", "wave", "mp3", "m4a", "aac", "ogg", "oga", "alac", "aif", "aiff", "mka",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DirectPlayMode {
    #[default]
    BitPerfect,
    DirectDsp,
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub path: PathBuf,
    pub title: String,
    pub codec: String,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    #[allow(dead_code)]
    pub channels: u16,
    pub duration_secs: f64,
    pub is_lossless: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Stopped,
    Playing,
    Paused,
    Ended,
}

#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub status: PlaybackStatus,
    pub mode: DirectPlayMode,
    pub track: Option<TrackInfo>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub negotiated_rate: u32,
    pub negotiated_bits: u16,
    pub is_resampling: bool,
    pub is_bit_perfect_verified: bool,
    pub error: Option<String>,
    pub hw_vol_warning: Option<String>,
    pub underruns: u32,
    pub dropped_events: u32,
    pub silence_frames: u32,
}
