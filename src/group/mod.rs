//! Multi-room support module

mod manager;
mod multiroom;

#[cfg(test)]
mod tests;

pub use manager::*;
pub use multiroom::{MultiRoomControl, MultiRoomPlayer};
