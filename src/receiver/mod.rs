//! Receiver implementation for AirPlay
//!
//! This module contains the server-side logic for accepting AirPlay sessions.

pub mod announce_handler;
pub mod audio_pipeline;
pub mod config;
pub mod events;
mod gen1_wire;
pub mod rtsp_handler;
pub mod server;
pub mod session;
pub mod session_manager;

pub mod control_receiver;
mod playback_owner;
pub mod playback_timing;
mod raop_playback;
pub(crate) mod raop_tcp;
pub mod receiver_manager;
pub(crate) mod reorder;
pub mod rtp_receiver;
pub mod sequence_tracker;
pub mod timing;

pub mod artwork_handler;
pub mod metadata_handler;
pub mod progress_handler;
pub mod set_parameter_handler;
pub mod volume_handler;

pub mod ap2;

// Public exports
pub use ap2::Ap2Config;
pub use artwork_handler::Artwork;
pub use config::{RaopReceiverProfile, ReceiverConfig};
pub use events::{EventCallback, ReceiverEvent};
pub use metadata_handler::TrackMetadata;
pub use progress_handler::PlaybackProgress;
pub use server::{AirPlayReceiver, ReceiverError, ReceiverState};
pub use session::{AudioCodec, PlaybackControls, SessionState, StreamParameters};
pub use volume_handler::VolumeUpdate;

#[cfg(test)]
mod tests;
