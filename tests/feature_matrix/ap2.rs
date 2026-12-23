//! AirPlay 2: our sender against our receiver.

use std::time::Duration;

use airplay2::audio::{AudioCodec, AudioFormat, ChannelConfig, SampleFormat, SampleRate};
use airplay2::group::MultiRoomPlayer;
use airplay2::protocol::daap::{DmapProgress, TrackMetadata};
use airplay2::receiver::ap2::{AirPlay2Receiver, Ap2Config, DeviceProfile, ReceiverEvent};
use airplay2::streaming::AudioSource;
use airplay2::{
    AirPlayClient, AirPlayConfig, AirPlayDevice, AudioStreamMode, DeviceCapabilities,
    TimingProtocol,
};
use tokio::sync::broadcast;

use super::audio;
use super::spec::Outcome;

const PASSWORD: &str = "open sesame";

/// Samples as a track in any of the formats the sender takes.
struct Track {
    data: std::io::Cursor<Vec<u8>>,
    format: AudioFormat,
}

impl Track {
    fn new(samples: &[i16], bits: u8, rate: u32) -> Self {
        let data = if bits == 24 {
            samples
                .iter()
                .flat_map(|s| {
                    let [low, high] = s.to_le_bytes();
                    [0, low, high]
                })
                .collect()
        } else {
            audio::bytes(samples)
        };
        Self {
            data: std::io::Cursor::new(data),
            format: AudioFormat::new(
                if bits == 24 {
                    SampleFormat::I24
                } else {
                    SampleFormat::I16
                },
                if rate == 48_000 {
                    SampleRate::Hz48000
                } else {
                    SampleRate::Hz44100
                },
                ChannelConfig::Stereo,
            ),
        }
    }
}

impl AudioSource for Track {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.data, buffer)
    }
}

struct Target {
    server: AirPlay2Receiver,
    events: broadcast::Receiver<ReceiverEvent>,
    profile: DeviceProfile,
    id: String,
}

#[derive(Default)]
struct Heard {
    samples: Vec<i16>,
    rate: u32,
    volume_db: Option<f32>,
    title: Option<(String, String, String)>,
    artwork: Option<Vec<u8>>,
    progress: Option<(f64, f64)>,
}

impl Target {
    async fn start(
        profile: &str,
        password: bool,
        advertise: bool,
        number: u8,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let name = format!("matrix-{profile}-{number}-{}", std::process::id());
        let (mut config, profile) = if profile == "express_gen2" {
            (
                Ap2Config::airport_express_gen2(&name),
                DeviceProfile::AirPortExpressGen2,
            )
        } else {
            (
                Ap2Config::new(&name).with_profile(DeviceProfile::Universal),
                DeviceProfile::Universal,
            )
        };
        config = config.with_port(0);
        if !advertise {
            config = config.with_bind_addr("127.0.0.1").without_mdns();
        }
        if password {
            config.password = Some(PASSWORD.to_string());
        }
        let mut server = AirPlay2Receiver::new(config);
        let events = server.subscribe();
        server.start().await?;
        Ok(Self {
            server,
            events,
            profile,
            id: format!("AA:BB:CC:DD:EE:{number:02}"),
        })
    }

    fn device(&self) -> AirPlayDevice {
        AirPlayDevice {
            id: self.id.clone(),
            name: self.server.config().name.clone(),
            model: None,
            addresses: vec![std::net::Ipv4Addr::LOCALHOST.into()],
            port: self.server.local_port(),
            capabilities: DeviceCapabilities::from_features(self.profile.spec().features),
            raop_port: None,
            raop_capabilities: None,
            txt_records: std::collections::HashMap::new(),
            last_seen: None,
            ipv6_scope_id: None,
        }
    }

    async fn heard(&mut self) -> Heard {
        let mut heard = Heard::default();
        while let Ok(event) =
            tokio::time::timeout(Duration::from_millis(700), self.events.recv()).await
        {
            match event {
                Ok(ReceiverEvent::AudioData {
                    samples,
                    sample_rate,
                    ..
                }) => {
                    heard.rate = sample_rate;
                    heard.samples.extend(samples);
                }
                Ok(ReceiverEvent::VolumeChanged { volume_db }) => {
                    heard.volume_db = Some(volume_db);
                }
                Ok(ReceiverEvent::MetadataUpdated {
                    title,
                    artist,
                    album,
                    ..
                }) => {
                    heard.title = Some((
                        title.unwrap_or_default(),
                        artist.unwrap_or_default(),
                        album.unwrap_or_default(),
                    ));
                }
                Ok(ReceiverEvent::ArtworkUpdated { data, .. }) => heard.artwork = Some(data),
                Ok(ReceiverEvent::ProgressUpdated {
                    position_secs,
                    duration_secs,
                }) => heard.progress = Some((position_secs, duration_secs)),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        heard
    }
}

fn config(codec: AudioCodec, bits: u8, rate: u32) -> AirPlayConfig {
    let mut config = AirPlayConfig::builder()
        .stream_mode(AudioStreamMode::Auto)
        .timing_protocol(TimingProtocol::Ntp)
        .audio_codec(codec)
        .bit_depth(bits)
        .prefer_hires_audio(rate == 48_000)
        .auto_negotiate_format(true)
        .latency_ms(100)
        .build();
    config.pin = None;
    config
}

/// What the receiver hands on is read as it comes: a broadcast channel only
/// holds so much, so listen while the track plays.
async fn stream(
    client: &mut AirPlayClient,
    target: &mut Target,
    track: Track,
) -> Result<Heard, airplay2::AirPlayError> {
    let (sent, heard) = tokio::join!(client.stream_audio(track), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        target.heard().await
    });
    sent?;
    Ok(heard)
}

/// Stream a track and judge what arrived.
async fn play(
    client: &mut AirPlayClient,
    target: &mut Target,
    codec: AudioCodec,
    bits: u8,
    rate: u32,
    seed: u32,
) -> Outcome {
    let negotiated = client
        .negotiated_params()
        .await
        .ok_or("nothing negotiated")?;
    if (negotiated.codec, negotiated.bit_depth) != (codec, bits)
        || negotiated.sample_rate.as_u32() != rate
    {
        return Err(format!("negotiated {negotiated:?}").into());
    }
    let lossy = matches!(codec, AudioCodec::Aac | AudioCodec::AacEld);
    let frames = 32 * 1024;
    let sent = if lossy {
        audio::tones(frames, rate)
    } else {
        audio::noise(frames, seed)
    };
    let heard = stream(client, target, Track::new(&sent, bits, rate)).await?;
    if heard.rate != rate {
        return Err(format!("received at {} Hz", heard.rate).into());
    }
    if lossy {
        audio::tone_intact(&heard.samples, frames, rate)?;
    } else {
        audio::exactly(&sent, &heard.samples)?;
    }
    Ok(())
}

pub async fn case(case: &str, profile: &str) -> Outcome {
    match case {
        "password" => return password(profile).await,
        "two_rooms" => return two_rooms(profile).await,
        "discovery" => return discovery(profile).await,
        _ => {}
    }
    let (codec, bits, rate) = match case {
        "alac_16" => (AudioCodec::Alac, 16, 44_100),
        "pcm_24" => (AudioCodec::Pcm, 24, 44_100),
        "alac_24" => (AudioCodec::Alac, 24, 44_100),
        "hires_48k" => (AudioCodec::Pcm, 16, 48_000),
        "aac_lc" => (AudioCodec::Aac, 16, 44_100),
        "aac_eld" => (AudioCodec::AacEld, 16, 44_100),
        _ => (AudioCodec::Pcm, 16, 44_100),
    };
    let mut target = Target::start(profile, false, false, 1).await?;
    let mut client = AirPlayClient::new(config(codec, bits, rate));
    client.connect(&target.device()).await?;
    session_case(case, &mut client, &mut target, (codec, bits, rate)).await?;
    client.disconnect().await?;
    target.server.stop().await?;
    Ok(())
}

async fn session_case(
    case: &str,
    client: &mut AirPlayClient,
    target: &mut Target,
    (codec, bits, rate): (AudioCodec, u8, u32),
) -> Outcome {
    match case {
        "connect" => {
            if !client.is_connected().await {
                return Err("not connected".into());
            }
        }
        "pcm_16" | "alac_16" | "pcm_24" | "alac_24" | "hires_48k" | "aac_lc" | "aac_eld" => {
            play(client, target, codec, bits, rate, 1).await?;
        }
        "volume" => {
            target.heard().await;
            client.set_volume(0.1).await?;
            let db = target.heard().await.volume_db.ok_or("no volume arrived")?;
            if (db + 20.0).abs() > 0.1 {
                return Err(format!("{db} dB, wanted -20").into());
            }
        }
        "metadata" => {
            let track = TrackMetadata::builder()
                .title("Title")
                .artist("Artist")
                .album("Album")
                .build();
            client.set_metadata(track).await?;
            let got = target.heard().await.title;
            if got != Some(("Title".into(), "Artist".into(), "Album".into())) {
                return Err(format!("received {got:?}").into());
            }
        }
        "artwork" => {
            let art = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 0xFF, 0xD9];
            client.set_artwork(&art, "image/jpeg").await?;
            if target.heard().await.artwork.as_deref() != Some(&art[..]) {
                return Err("artwork differs".into());
            }
        }
        "progress" => {
            client
                .set_progress(DmapProgress::new(0, 30 * 44_100, 200 * 44_100))
                .await?;
            let (position, duration) = target.heard().await.progress.ok_or("no progress")?;
            if (position - 30.0).abs() > 0.1 || (duration - 200.0).abs() > 0.1 {
                return Err(format!("{position} of {duration} s").into());
            }
        }
        "pause_resume" => pause_resume(client, target).await?,
        "second_track" => {
            play(client, target, codec, bits, rate, 2).await?;
            play(client, target, codec, bits, rate, 3).await?;
        }
        "reconnect" => {
            play(client, target, codec, bits, rate, 4).await?;
            client.disconnect().await?;
            target.heard().await;
            client.connect(&target.device()).await?;
            play(client, target, codec, bits, rate, 5).await?;
        }
        other => return Err(format!("no AirPlay 2 test for {other}").into()),
    }
    Ok(())
}

/// Pause while a track is streaming, from another task, as a player would.
async fn pause_resume(client: &mut AirPlayClient, target: &mut Target) -> Outcome {
    let frames = 3 * 44_100;
    let sent = audio::noise(frames, 6);
    let track = Track::new(&sent, 16, 44_100);
    let shared: &AirPlayClient = client;
    let control = async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let second = shared
            .stream_audio(Track::new(&audio::noise(44_100, 7), 16, 44_100))
            .await;
        assert!(
            matches!(second, Err(airplay2::AirPlayError::InvalidState { .. })),
            "a second track was not refused: {second:?}"
        );
        shared.pause().await?;
        // Let what is already on the way arrive.
        let before = drain(target).await;
        let during = drain(target).await;
        shared.play().await?;
        let after = target.heard().await.samples;
        Ok::<_, airplay2::AirPlayError>((before, during, after))
    };
    let (streamed, controlled) = tokio::join!(shared.stream_audio(track), control);
    streamed?;
    let (_, during, after) = controlled?;
    if !during.is_empty() {
        return Err(format!("{} samples while paused", during.len()).into());
    }
    // What follows the pause must run to the very end of the track.
    let tail = &sent[sent.len() - 44_100..];
    if after.len() < tail.len() || !after.windows(tail.len()).rev().any(|w| w == tail) {
        return Err(format!("the end of the track is missing ({} after)", after.len()).into());
    }
    Ok(())
}

/// Collect the audio of the next 350 ms.
async fn drain(target: &mut Target) -> Vec<i16> {
    let mut all = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(350);
    while let Ok(event) = tokio::time::timeout_at(deadline, target.events.recv()).await {
        match event {
            Ok(ReceiverEvent::AudioData { samples, .. }) => all.extend(samples),
            Ok(_) => {}
            Err(error) => panic!("receiver events lost: {error}"),
        }
    }
    all
}

async fn password(profile: &str) -> Outcome {
    let mut target = Target::start(profile, true, false, 1).await?;
    for wrong in [None, Some("guess")] {
        let mut settings = config(AudioCodec::Pcm, 16, 44_100);
        settings.pin = wrong.map(str::to_string);
        if AirPlayClient::new(settings)
            .connect(&target.device())
            .await
            .is_ok()
        {
            return Err(format!("password {wrong:?} got in").into());
        }
    }
    let mut settings = config(AudioCodec::Pcm, 16, 44_100);
    settings.pin = Some(PASSWORD.to_string());
    let mut client = AirPlayClient::new(settings);
    client.connect(&target.device()).await?;
    play(&mut client, &mut target, AudioCodec::Pcm, 16, 44_100, 7).await?;
    client.disconnect().await?;
    target.server.stop().await?;
    Ok(())
}

async fn two_rooms(profile: &str) -> Outcome {
    let mut first = Target::start(profile, false, false, 1).await?;
    let mut second = Target::start(profile, false, false, 2).await?;
    let mut player = MultiRoomPlayer::new(config(AudioCodec::Pcm, 16, 44_100));
    player
        .connect_all(&[first.device(), second.device()])
        .await?;
    let sent = audio::noise(32 * 1024, 8);
    let (streamed, one, two) = tokio::join!(
        player.stream_audio(Track::new(&sent, 16, 44_100)),
        first.heard(),
        second.heard()
    );
    streamed?;
    player.disconnect_all().await?;
    audio::exactly(&sent, &one.samples).map_err(|e| format!("first room: {e}"))?;
    audio::exactly(&sent, &two.samples).map_err(|e| format!("second room: {e}"))?;
    Ok(())
}

async fn discovery(profile: &str) -> Outcome {
    let mut target = Target::start(profile, false, true, 3).await?;
    let found = airplay2::scan(Duration::from_secs(4)).await?;
    let name = target.server.config().name.clone();
    let ours = found
        .iter()
        .find(|device| device.name.contains(&name))
        .ok_or_else(|| {
            format!(
                "{name} not found among {:?}",
                found.iter().map(|d| &d.name).collect::<Vec<_>>()
            )
        })?;
    if ours.port != target.server.local_port() {
        return Err(format!("wrong port {}", ours.port).into());
    }
    target.server.stop().await?;
    Ok(())
}
