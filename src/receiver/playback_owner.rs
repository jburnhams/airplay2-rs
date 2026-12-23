//! One owner for the single-session RAOP playback lifecycle.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Mutex;

use super::raop_playback::RaopPlayback;

/// Serializes preemption and teardown without duplicating receive workers.
#[derive(Default)]
pub(crate) struct PlaybackOwner {
    tasks: Mutex<Option<(u64, RaopPlayback)>>,
    latest_connection: AtomicU64,
}

impl PlaybackOwner {
    pub(crate) fn new_connection(&self) -> u64 {
        self.latest_connection.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn is_current(&self, connection: u64) -> bool {
        self.latest_connection.load(Ordering::Acquire) == connection
    }

    pub(crate) async fn retire_previous(&self, connection: u64) {
        let stale = {
            let mut guard = self.tasks.lock().await;
            let take = guard.as_ref().is_some_and(|(prior, _)| *prior < connection);
            if take { guard.take() } else { None }
        };
        if let Some((_, playback)) = stale {
            playback.stop().await;
        }
    }

    pub(crate) async fn insert(&self, connection: u64, playback: RaopPlayback) {
        if self.is_current(connection) {
            let mut guard = self.tasks.lock().await;
            if guard.is_none() {
                *guard = Some((connection, playback));
            }
        }
    }

    pub(crate) async fn pause(&self, connection: u64, paused: bool) {
        let guard = self.tasks.lock().await;
        if let Some((prior, playback)) = guard.as_ref()
            && *prior == connection
        {
            playback.set_paused(paused);
        }
    }

    pub(crate) async fn record(
        &self,
        connection: u64,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        let guard = self.tasks.lock().await;
        guard
            .as_ref()
            .filter(|(prior, _)| *prior == connection)
            .and_then(|(_, playback)| playback.record())
    }

    pub(crate) async fn flush(&self, connection: u64) {
        let guard = self.tasks.lock().await;
        if let Some((prior, playback)) = guard.as_ref()
            && *prior == connection
        {
            playback.flush();
        }
    }

    pub(crate) async fn stop(&self, connection: u64) {
        let playback = {
            let mut guard = self.tasks.lock().await;
            let take = guard
                .as_ref()
                .is_some_and(|(prior, _)| *prior == connection);
            if take { guard.take() } else { None }
        };
        if let Some((_, playback)) = playback {
            playback.stop().await;
        }
    }
    pub(crate) async fn stop_all(&self) {
        let playback = self.tasks.lock().await.take();
        if let Some((_, playback)) = playback {
            playback.stop().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::net::UdpSocket;
    use tokio::sync::broadcast;

    use super::*;
    use crate::receiver::StreamParameters;

    async fn fixture(
        id: u64,
    ) -> (
        PlaybackOwner,
        Arc<UdpSocket>,
        Arc<UdpSocket>,
        Arc<UdpSocket>,
    ) {
        let owner = PlaybackOwner::default();
        owner.new_connection();
        let (audio, control, timing) = sockets().await;
        let (events, _) = broadcast::channel(8);
        owner
            .insert(
                id,
                RaopPlayback::start(
                    audio.clone(),
                    control.clone(),
                    timing.clone(),
                    StreamParameters::default(),
                    events,
                    None,
                    None,
                ),
            )
            .await;
        (owner, audio, control, timing)
    }

    async fn sockets() -> (Arc<UdpSocket>, Arc<UdpSocket>, Arc<UdpSocket>) {
        let mut sockets = Vec::new();
        for _ in 0..3 {
            sockets.push(Arc::new(
                UdpSocket::bind("127.0.0.1:0").await.expect("UDP fixture"),
            ));
        }
        let [a, b, c] = sockets.try_into().expect("socket trio");
        (a, b, c)
    }

    async fn released(sockets: &[Arc<UdpSocket>], description: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        for socket in sockets {
            while Arc::strong_count(socket) != 1 {
                assert!(std::time::Instant::now() < deadline, "{description}");
                tokio::task::yield_now().await;
            }
        }
    }

    #[tokio::test]
    async fn preemption_releases_previous_workers_and_stale_cleanup_is_harmless() {
        let (owner, audio, control, timing) = fixture(1).await;
        owner.new_connection();
        owner.retire_previous(2).await;
        owner.stop(1).await;
        released(
            &[audio, control, timing],
            "preempted playback task stayed alive",
        )
        .await;
    }
}
