//! AirPlay 1: our sender against our receiver, or against real hardware.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Duration;

use airplay2::protocol::crypto::RaopRsaPrivateKey;
use airplay2::receiver::config::RaopReceiverProfile;
use airplay2::receiver::{AirPlayReceiver, ReceiverConfig, ReceiverEvent};
use airplay2::types::TrackInfo;
use airplay2::{
    AirPlayDevice, ClientConfig, DeviceCapabilities, PreferredProtocol, RaopClientConfig,
    UnifiedAirPlayClient,
};
use tokio::sync::{broadcast, mpsc};

use super::audio;
use super::line_in::{self, Recording};
use super::spec::Outcome;

const PACKET: usize = 352;
const PASSWORD: &str = "open sesame";

/// The thing being sent to: our receiver, or a device on the network.
struct Target {
    server: Option<(AirPlayReceiver, mpsc::UnboundedReceiver<ReceiverEvent>)>,
    address: SocketAddr,
    key: Option<rsa::RsaPublicKey>,
    name: String,
}

/// Keep reading events so that none are lost while audio is being sent.
fn collect(
    mut events: broadcast::Receiver<ReceiverEvent>,
) -> mpsc::UnboundedReceiver<ReceiverEvent> {
    let (kept, later) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if kept.send(event).is_err() {
                        break;
                    }
                }
                // Comparing what is left would blame the sender.
                Err(broadcast::error::RecvError::Lagged(lost)) => {
                    eprintln!("{lost} receiver events lost");
                    std::process::abort();
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    later
}

#[derive(Default)]
struct Heard {
    samples: Vec<i16>,
    concealed: usize,
    volume_db: Option<f32>,
    title: Option<(String, String, String)>,
    artwork: Option<Vec<u8>>,
    progress: Option<(f64, f64)>,
}

impl Target {
    async fn start(
        profile: &str,
        live: Option<String>,
        password: bool,
        advertise: bool,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(address) = live {
            return Ok(Self {
                server: None,
                address: address.parse()?,
                key: None,
                name: "live".into(),
            });
        }
        let private = RaopRsaPrivateKey::generate()?;
        let key = private.public_key();
        let name = format!("matrix {profile} {}", std::process::id());
        let mut receiver = AirPlayReceiver::new(ReceiverConfig {
            name: name.clone(),
            port: 0,
            bind_addr: if advertise {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            },
            advertise,
            device_mac: Some([0x02, 0, 0, 0, 0, if profile == "gen1" { 8 } else { 7 }]),
            rsa_private_key: Some(private),
            password: password.then(|| PASSWORD.into()),
            raop_profile: if profile == "gen1" {
                RaopReceiverProfile::AirPortExpressGen1Draft
            } else {
                RaopReceiverProfile::Generic
            },
            // Play what arrives without a long wait at the end of each case.
            latency_ms: 250,
            ..ReceiverConfig::default()
        });
        let mut events = receiver.subscribe();
        receiver.start().await?;
        let port = loop {
            if let ReceiverEvent::Started { port, .. } = events.recv().await? {
                break port;
            }
        };
        Ok(Self {
            server: Some((receiver, collect(events))),
            address: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            key: Some(key),
            name,
        })
    }

    fn device(&self, port: u16) -> AirPlayDevice {
        AirPlayDevice {
            id: self.name.clone(),
            name: self.name.clone(),
            model: None,
            addresses: vec![self.address.ip()],
            port,
            capabilities: DeviceCapabilities::default(),
            raop_port: Some(port),
            raop_capabilities: None,
            txt_records: std::collections::HashMap::new(),
            last_seen: None,
            ipv6_scope_id: None,
        }
    }

    fn client(&self, alac: bool, password: Option<&str>) -> UnifiedAirPlayClient {
        UnifiedAirPlayClient::with_config(ClientConfig {
            preferred_protocol: PreferredProtocol::ForceRaop,
            raop: RaopClientConfig {
                unencrypted_pcm: !alac,
                rsa_public_key: self.key.clone(),
                password: password.map(Into::into),
                ..RaopClientConfig::default()
            },
            ..ClientConfig::default()
        })
    }

    async fn connected(&self, alac: bool) -> Result<UnifiedAirPlayClient, airplay2::AirPlayError> {
        let mut client = self.client(alac, None);
        client.connect(self.device(self.address.port())).await?;
        if self.server.is_none() {
            // Real speakers: keep it quiet.
            if let Some(session) = client.session_mut() {
                session.set_volume(0.05).await?;
            }
        }
        Ok(client)
    }

    /// Everything the receiver reported, once it has gone quiet. Hardware
    /// reports nothing, so there is nothing to judge.
    async fn heard(&mut self) -> Option<Heard> {
        let (_, events) = self.server.as_mut()?;
        let mut heard = Heard::default();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(900), events.recv()).await
        {
            match event {
                ReceiverEvent::AudioData {
                    samples, concealed, ..
                } => {
                    heard.concealed += usize::from(concealed);
                    heard.samples.extend(samples);
                }
                ReceiverEvent::VolumeChanged { db, .. } => heard.volume_db = Some(db),
                ReceiverEvent::MetadataUpdated(track) => {
                    heard.title = Some((
                        track.title.unwrap_or_default(),
                        track.artist.unwrap_or_default(),
                        track.album.unwrap_or_default(),
                    ));
                }
                ReceiverEvent::ArtworkUpdated(art) => heard.artwork = Some(art.data),
                ReceiverEvent::ProgressUpdated(progress) => {
                    heard.progress = Some((
                        progress.position().as_secs_f64(),
                        progress.end - progress.start,
                    ));
                }
                _ => {}
            }
        }
        Some(heard)
    }
}

/// Send `samples` a packet at a time, in real time.
async fn send(client: &mut UnifiedAirPlayClient, samples: &[i16]) -> Outcome {
    let mut tick = tokio::time::interval(Duration::from_secs_f64(PACKET as f64 / 44_100.0));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for packet in samples.chunks(PACKET * 2) {
        tick.tick().await;
        client.stream_audio(&audio::bytes(packet)).await?;
    }
    Ok(())
}

/// Stream noise and require it back unchanged.
async fn play(target: &mut Target, client: &mut UnifiedAirPlayClient, seed: u32) -> Outcome {
    let sent = audio::noise(PACKET * 120, seed);
    send(client, &sent).await?;
    if let Some(heard) = target.heard().await {
        audio::exactly(&sent, &heard.samples)?;
    }
    Ok(())
}

pub async fn case(case: &str, profile: &str, live: Option<String>) -> Outcome {
    if case == "password" {
        if live.is_some() {
            return Err("the password case has no live device form".into());
        }
        return password(profile).await;
    }
    let mut target = Target::start(profile, live, false, case == "discovery").await?;
    match case {
        "discovery" => discovery(&target).await?,
        "packet_loss" => packet_loss(&mut target).await?,
        _ if target.server.is_none() && line_in().is_some() && AUDIBLE.contains(&case) => {
            listened(case, &mut target).await?;
        }
        _ => {
            let alac = case == "alac_16";
            let mut client = target.connected(alac).await?;
            session_case(case, &mut target, &mut client).await?;
            client.disconnect().await?;
        }
    }
    if let Some((mut server, _)) = target.server.take() {
        server.stop().await?;
    }
    Ok(())
}

async fn session_case(
    case: &str,
    target: &mut Target,
    client: &mut UnifiedAirPlayClient,
) -> Outcome {
    match case {
        "connect" => {
            if !client.is_connected() {
                return Err("not connected".into());
            }
        }
        "pcm_16" | "alac_16" => play(target, client, 1).await?,
        "volume" => {
            client
                .session_mut()
                .ok_or("no session")?
                .set_volume(0.1)
                .await?;
            if let Some(heard) = target.heard().await {
                let db = heard.volume_db.ok_or("no volume arrived")?;
                if (db + 20.0).abs() > 0.1 {
                    return Err(format!("{db} dB, wanted -20").into());
                }
            }
        }
        "metadata" => {
            let track = TrackInfo {
                title: "Title".into(),
                artist: "Artist".into(),
                album: Some("Album".into()),
                ..TrackInfo::default()
            };
            client.set_metadata(&track).await?;
            if let Some(heard) = target.heard().await {
                let want = ("Title".into(), "Artist".into(), "Album".into());
                if heard.title != Some(want) {
                    return Err(format!("received {:?}", heard.title).into());
                }
            }
        }
        "artwork" => {
            let art = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 0xFF, 0xD9];
            client.set_artwork(&art).await?;
            if let Some(heard) = target.heard().await
                && heard.artwork.as_deref() != Some(&art[..])
            {
                return Err("artwork differs".into());
            }
        }
        "progress" => {
            client
                .set_progress(Duration::from_secs(30), Duration::from_secs(200))
                .await?;
            if let Some(heard) = target.heard().await {
                let (position, duration) = heard.progress.ok_or("no progress arrived")?;
                if (position - 30.0).abs() > 0.1 || (duration - 200.0).abs() > 0.1 {
                    return Err(format!("{position} of {duration} s").into());
                }
            }
        }
        "pause_resume" => {
            let sent = audio::noise(PACKET * 120, 2);
            let (before, after) = sent.split_at(PACKET * 2 * 60);
            send(client, before).await?;
            tokio::time::sleep(Duration::from_millis(600)).await;
            client.pause().await?;
            let first = target.heard().await;
            // Audio offered while paused must go nowhere.
            send(client, &audio::noise(PACKET * 20, 99)).await?;
            let paused = target.heard().await;
            client.play().await?;
            send(client, after).await?;
            if let (Some(first), Some(paused), Some(second)) = (first, paused, target.heard().await)
            {
                if !paused.samples.is_empty() {
                    return Err(format!("{} samples while paused", paused.samples.len()).into());
                }
                audio::exactly(before, &first.samples)?;
                audio::exactly(after, &second.samples)?;
            }
        }
        "seek" => {
            send(client, &audio::noise(PACKET * 60, 3)).await?;
            client.session_mut().ok_or("no session")?.flush().await?;
            // Whatever was still queued is allowed to be gone.
            target.heard().await;
            play(target, client, 4).await?;
        }
        "second_track" => {
            play(target, client, 5).await?;
            play(target, client, 6).await?;
        }
        "reconnect" => {
            play(target, client, 7).await?;
            client.disconnect().await?;
            target.heard().await;
            // A real gen 1 needs a moment between sessions.
            if target.server.is_none() {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            *client = target.connected(false).await?;
            play(target, client, 8).await?;
        }
        other => return Err(format!("no AirPlay 1 test for {other}").into()),
    }
    Ok(())
}

/// The cases which can be judged by ear on real hardware.
const AUDIBLE: [&str; 7] = [
    "pcm_16",
    "alac_16",
    "volume",
    "pause_resume",
    "seek",
    "second_track",
    "reconnect",
];

fn line_in() -> Option<String> {
    std::env::var("AIRPLAY_MATRIX_LINE_IN").ok()
}

/// Run a case on real hardware while recording what it plays.
async fn listened(case: &str, target: &mut Target) -> Outcome {
    use line_in::{UNWANTED, WANTED, signal};
    // The device holds about two seconds before it plays them, and drops
    // them on a flush or teardown.
    let drain = || tokio::time::sleep(Duration::from_secs(3));
    let source = line_in().ok_or("no line-in")?;
    let mut client = target.connected(case == "alac_16").await?;
    client
        .session_mut()
        .ok_or("no session")?
        .set_volume(0.1)
        .await?;
    let recording = Recording::start(&source).await?;
    // Whole packets: ALAC takes nothing else.
    let whole = |mut samples: Vec<i16>| {
        samples.resize(samples.len().next_multiple_of(PACKET * 2), 0);
        samples
    };
    let track = whole(signal(WANTED, 2.0));
    // Shorter than the device holds, so none of it has played yet when a
    // flush follows.
    let doomed = whole(signal(UNWANTED, 0.4));
    send(&mut client, &track).await?;
    drain().await;
    let lengths: &[f64] = match case {
        "pcm_16" | "alac_16" => &[2.0],
        "volume" => {
            client
                .session_mut()
                .ok_or("no session")?
                .set_volume(0.0316)
                .await?;
            send(&mut client, &track).await?;
            drain().await;
            &[2.0, 2.0]
        }
        "pause_resume" => {
            // Pause with audio still queued on the device, then offer more.
            flush(&mut client).await?;
            send(&mut client, &doomed).await?;
            client.pause().await?;
            send(&mut client, &doomed).await?;
            drain().await;
            client.play().await?;
            send(&mut client, &track).await?;
            drain().await;
            &[2.0, 2.0]
        }
        "seek" => {
            flush(&mut client).await?;
            send(&mut client, &doomed).await?;
            flush(&mut client).await?;
            send(&mut client, &track).await?;
            drain().await;
            &[2.0, 2.0]
        }
        "second_track" => {
            // No flush: the device has simply run out of audio meanwhile.
            send(&mut client, &track).await?;
            drain().await;
            &[2.0, 2.0]
        }
        "reconnect" => {
            client.disconnect().await?;
            tokio::time::sleep(Duration::from_secs(10)).await;
            client = target.connected(false).await?;
            client
                .session_mut()
                .ok_or("no session")?
                .set_volume(0.1)
                .await?;
            send(&mut client, &track).await?;
            drain().await;
            &[2.0, 2.0]
        }
        other => return Err(format!("no listening test for {other}").into()),
    };
    client.disconnect().await?;
    let levels = recording.finish()?.tracks(lengths)?;
    if case == "volume" {
        let change = 20.0 * (levels[1] / levels[0]).log10();
        println!("-20 to -30 dB changed the level by {change:.1} dB");
        if change > -6.0 {
            return Err(format!("turning down 10 dB changed the level by {change:.1} dB").into());
        }
    }
    Ok(())
}

/// Drop what is queued, as a seek does.
async fn flush(client: &mut UnifiedAirPlayClient) -> Outcome {
    client.session_mut().ok_or("no session")?.flush().await?;
    Ok(())
}

async fn password(profile: &str) -> Outcome {
    let mut target = Target::start(profile, None, true, false).await?;
    let port = target.address.port();
    for wrong in [None, Some("guess")] {
        let mut client = target.client(false, wrong);
        match client.connect(target.device(port)).await {
            Err(airplay2::AirPlayError::AuthenticationFailed { .. }) => {}
            other => return Err(format!("password {wrong:?}: {other:?}").into()),
        }
    }
    let mut client = target.client(false, Some(PASSWORD));
    client.connect(target.device(port)).await?;
    play(&mut target, &mut client, 9).await?;
    client.disconnect().await?;
    Ok(())
}

async fn packet_loss(target: &mut Target) -> Outcome {
    let (port, dropped) = super::proxy::lossy(target.address.port()).await?;
    let mut client = target.client(false, None);
    client.connect(target.device(port)).await?;
    let sent = audio::noise(PACKET * 250, 10);
    send(&mut client, &sent).await?;
    let heard = target.heard().await.ok_or("no receiver")?;
    client.disconnect().await?;
    let lost = dropped.load(Ordering::Relaxed);
    if lost == 0 {
        return Err("the proxy dropped nothing".into());
    }
    audio::exactly(&sent, &heard.samples)
        .map_err(|e| format!("{lost} packets dropped, {} concealed: {e}", heard.concealed))?;
    Ok(())
}

async fn discovery(target: &Target) -> Outcome {
    let found = airplay2::scan(Duration::from_secs(4)).await?;
    let ours = found
        .iter()
        .find(|device| device.name.contains(&target.name))
        .ok_or_else(|| format!("{} not found among {}", target.name, found.len()))?;
    if ours.raop_port != Some(target.address.port()) {
        return Err(format!("wrong port {:?}", ours.raop_port).into());
    }
    Ok(())
}
