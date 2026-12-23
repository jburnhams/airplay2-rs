//! Core types for the airplay2 library

/// `AirPlay` 2 receiver audio capability parsing and negotiation
pub mod audio_caps;
mod config;
mod device;
/// RAOP (`AirPlay` 1) types
pub mod raop;

mod state;
mod track;

#[cfg(test)]
mod tests;

pub use audio_caps::{NegotiatedStreamParams, ReceiverAudioCapabilities, audio_format_flags};
pub use config::{AirPlayConfig, AirPlayConfigBuilder, AudioStreamMode, TimingProtocol};
pub use device::{AirPlayDevice, DeviceCapabilities};
mod password;
pub use password::Password;
pub use raop::{RaopCapabilities, RaopCodec, RaopEncryption, RaopMetadataType};
pub use state::{ConnectionState, PlaybackInfo, PlaybackState, RepeatMode};
pub use track::{QueueItem, QueueItemId, TrackInfo};
