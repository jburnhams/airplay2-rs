//! Track metadata handling for `AirPlay` receiver
//!
//! Parses DMAP (Digital Media Access Protocol) encoded metadata
//! from `SET_PARAMETER` requests.

/// Track metadata
#[derive(Debug, Clone, Default)]
pub struct TrackMetadata {
    /// Track title
    pub title: Option<String>,
    /// Artist name
    pub artist: Option<String>,
    /// Album name
    pub album: Option<String>,
    /// Genre
    pub genre: Option<String>,
    /// Track number
    pub track_number: Option<u32>,
    /// Total tracks on album
    pub track_count: Option<u32>,
    /// Disc number
    pub disc_number: Option<u32>,
    /// Total discs
    pub disc_count: Option<u32>,
    /// Duration in milliseconds
    pub duration_ms: Option<u32>,
}

/// DMAP tag codes for metadata
pub(crate) mod dmap_tags {
    pub const ITEM_NAME: &[u8] = b"minm"; // Title
    pub const ITEM_ARTIST: &[u8] = b"asar"; // Artist
    pub const ITEM_ALBUM: &[u8] = b"asal"; // Album
    pub const ITEM_GENRE: &[u8] = b"asgn"; // Genre
    pub const TRACK_NUMBER: &[u8] = b"astn"; // Track number
    pub const TRACK_COUNT: &[u8] = b"astc"; // Track count
    pub const DISC_NUMBER: &[u8] = b"asdn"; // Disc number
    pub const DISC_COUNT: &[u8] = b"asdc"; // Disc count
    pub const DURATION: &[u8] = b"astm"; // Duration (ms)
}

/// Parse DMAP metadata from binary data
///
/// # Errors
/// Returns `MetadataError::InvalidFormat` if the DMAP data structure is corrupted or invalid.
/// Returns `MetadataError::IncompleteData` if the data buffer ends unexpectedly.
pub fn parse_dmap_metadata(data: &[u8]) -> Result<TrackMetadata, MetadataError> {
    let mut metadata = TrackMetadata::default();
    // Senders wrap the tags in one `mlit` (listing item) container.
    let data = match data.split_at_checked(8) {
        Some((header, body)) if header.starts_with(b"mlit") => {
            let length = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
            body.get(..length).ok_or(MetadataError::IncompleteData)?
        }
        _ => data,
    };
    let mut offset = 0;

    while offset + 8 <= data.len() {
        // DMAP format: 4-byte tag, 4-byte length, data
        let tag = &data[offset..offset + 4];
        let length = u32::from_be_bytes([
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ]) as usize;

        offset += 8;

        let end_offset = offset
            .checked_add(length)
            .ok_or(MetadataError::InvalidFormat)?;

        if end_offset > data.len() {
            return Err(MetadataError::IncompleteData);
        }

        let value = &data[offset..end_offset];
        offset = end_offset;

        // Parse based on tag
        match tag {
            t if t == dmap_tags::ITEM_NAME => {
                metadata.title = Some(String::from_utf8_lossy(value).into_owned());
            }
            t if t == dmap_tags::ITEM_ARTIST => {
                metadata.artist = Some(String::from_utf8_lossy(value).into_owned());
            }
            t if t == dmap_tags::ITEM_ALBUM => {
                metadata.album = Some(String::from_utf8_lossy(value).into_owned());
            }
            t if t == dmap_tags::ITEM_GENRE => {
                metadata.genre = Some(String::from_utf8_lossy(value).into_owned());
            }
            t if t == dmap_tags::TRACK_NUMBER => {
                metadata.track_number = dmap_int(value);
            }
            t if t == dmap_tags::TRACK_COUNT => {
                metadata.track_count = dmap_int(value);
            }
            t if t == dmap_tags::DISC_NUMBER => {
                metadata.disc_number = dmap_int(value);
            }
            t if t == dmap_tags::DISC_COUNT => {
                metadata.disc_count = dmap_int(value);
            }
            t if t == dmap_tags::DURATION => {
                metadata.duration_ms = dmap_int(value);
            }
            _ => {
                // Unknown tag, skip
            }
        }
    }

    Ok(metadata)
}

/// DMAP integers are big-endian and 1, 2, 4 or 8 bytes wide.
fn dmap_int(value: &[u8]) -> Option<u32> {
    if !matches!(value.len(), 1 | 2 | 4 | 8) {
        return None;
    }
    let number = value
        .iter()
        .fold(0u64, |n, &byte| (n << 8) | u64::from(byte));
    u32::try_from(number).ok()
}

/// Errors parsing DMAP metadata
#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    /// Invalid DMAP structure or format
    #[error("Invalid DMAP format")]
    InvalidFormat,

    /// Data buffer ended unexpectedly
    #[error("Incomplete data")]
    IncompleteData,
}
