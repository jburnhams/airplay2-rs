use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::receiver::artwork_handler::Artwork;
use crate::receiver::metadata_handler::parse_dmap_metadata;
use crate::receiver::progress_handler::parse_progress;
use crate::receiver::session_manager::{SessionManager, SessionManagerConfig};

fn address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345)
}

#[tokio::test]
async fn accepted_controls_are_retained_for_late_queries_and_reset_on_reconnect() {
    let manager = SessionManager::new(SessionManagerConfig::default());
    manager
        .start_session_with_volume(address(), -20.5)
        .await
        .unwrap();
    let controls = manager.current_playback_controls().await.unwrap();
    assert_eq!(controls.volume_db, -20.5);
    assert_eq!(controls.metadata.title, None);
    assert!(controls.artwork.is_none());
    assert!(controls.progress.is_none());

    let metadata =
        parse_dmap_metadata(&[b'm', b'i', b'n', b'm', 0, 0, 0, 4, b'c', b'a', b't', b's']).unwrap();
    assert_eq!(metadata.title.as_deref(), Some("cats"));
    let artwork = Artwork::from_data(vec![0xff, 0xd8, 0xff, 0xe0, 0, 16]).unwrap();
    let progress = parse_progress("progress: 0/66150/5292000").unwrap();
    let artwork_data = artwork.data.clone();
    manager
        .with_session(|session| {
            session.set_metadata(metadata);
            session.set_artwork(artwork);
            session.set_progress(progress);
            session.set_volume(-30.0);
        })
        .await
        .unwrap();
    let controls = manager.current_playback_controls().await.unwrap();
    assert_eq!(controls.volume_db, -30.0);
    assert_eq!(controls.metadata.title.as_deref(), Some("cats"));
    assert_eq!(controls.artwork.unwrap().data, artwork_data);
    assert_eq!(controls.progress.unwrap().percentage(), 0.0125);
    manager.end_session("disconnect").await;
    assert!(manager.current_playback_controls().await.is_none());
    manager
        .start_session_with_volume(address(), -17.0)
        .await
        .unwrap();
    let controls = manager.current_playback_controls().await.unwrap();
    assert_eq!(controls.volume_db, -17.0);
    assert_eq!(controls.metadata.title, None);
    assert!(controls.artwork.is_none());
    assert!(controls.progress.is_none());
}
