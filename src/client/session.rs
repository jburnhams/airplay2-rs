//! Unified session abstraction

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::client::AirPlayClient;
use crate::error::AirPlayError;
use crate::net::{AsyncReadExt, AsyncWriteExt};
use crate::protocol::raop::digest::{self, DigestStyle};
use crate::protocol::rtsp::{Method, RtspCodec, RtspRequest, RtspResponse};
use crate::types::{AirPlayConfig, AirPlayDevice, PlaybackState, TrackInfo};

/// Common session operations for both `AirPlay` 1 and 2
#[async_trait]
pub trait AirPlaySession: Send + Sync {
    /// Connect to the device
    async fn connect(&mut self) -> Result<(), AirPlayError>;

    /// Disconnect from the device
    async fn disconnect(&mut self) -> Result<(), AirPlayError>;

    /// Check if connected
    fn is_connected(&self) -> bool;

    /// Start playback
    async fn play(&mut self) -> Result<(), AirPlayError>;

    /// Pause playback
    async fn pause(&mut self) -> Result<(), AirPlayError>;

    /// Stop playback
    async fn stop(&mut self) -> Result<(), AirPlayError>;

    /// Set volume (0.0 - 1.0)
    async fn set_volume(&mut self, volume: f32) -> Result<(), AirPlayError>;

    /// Get current volume
    async fn get_volume(&self) -> Result<f32, AirPlayError>;

    /// Stream audio data
    async fn stream_audio(&mut self, data: &[u8]) -> Result<(), AirPlayError>;

    /// Flush audio buffer
    async fn flush(&mut self) -> Result<(), AirPlayError>;

    /// Set track metadata
    async fn set_metadata(&mut self, track: &TrackInfo) -> Result<(), AirPlayError>;

    /// Set artwork
    async fn set_artwork(&mut self, data: &[u8]) -> Result<(), AirPlayError>;

    /// Tell the device how far into the current track playback is.
    ///
    /// Only RAOP sessions implement this so far.
    async fn set_progress(
        &mut self,
        _position: Duration,
        _duration: Duration,
    ) -> Result<(), AirPlayError> {
        Err(AirPlayError::NotImplemented {
            feature: format!("progress over {}", self.protocol_version()),
        })
    }

    /// Time from handing audio to `stream_audio`, in real time, to hearing it.
    ///
    /// Use it to delay video or other outputs. Only RAOP sessions know it, and
    /// only once connected.
    async fn output_latency(&self) -> Option<Duration> {
        None
    }

    /// Get playback state
    async fn playback_state(&self) -> PlaybackState;

    /// Get protocol version string
    fn protocol_version(&self) -> &'static str;
}

struct RaopMediaService {
    task: JoinHandle<std::io::Result<()>>,
    clock_task: JoinHandle<std::io::Result<()>>,
    sync_enabled: Arc<AtomicBool>,
    /// Set once the device is recording, and kept through a pause.
    recording: Arc<AtomicBool>,
    streamer: Arc<Mutex<crate::streaming::raop_streamer::RaopStreamer>>,
}

impl RaopMediaService {
    fn new(
        streamer: crate::streaming::raop_streamer::RaopStreamer,
        audio: Arc<UdpSocket>,
        control: Arc<UdpSocket>,
        timing: Arc<UdpSocket>,
        silence: Vec<u8>,
    ) -> Self {
        let streamer = Arc::new(Mutex::new(streamer));
        let sync_enabled = Arc::new(AtomicBool::new(false));
        let recording = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(Self::run(
            streamer.clone(),
            sync_enabled.clone(),
            recording.clone(),
            audio,
            control,
            silence,
        ));
        let clock_task = tokio::spawn(Self::run_clock(timing));
        Self {
            task,
            clock_task,
            sync_enabled,
            recording,
            streamer,
        }
    }

    async fn run(
        streamer: Arc<Mutex<crate::streaming::raop_streamer::RaopStreamer>>,
        sync_enabled: Arc<AtomicBool>,
        recording: Arc<AtomicBool>,
        audio: Arc<UdpSocket>,
        control: Arc<UdpSocket>,
        silence: Vec<u8>,
    ) -> std::io::Result<()> {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
        let idle = streamer.lock().await.keepalive_idle(RAOP_KEEPALIVE_IDLE);
        let mut last_sync = std::time::Instant::now();
        loop {
            // A resend request is only useful if answered at once, so wake for
            // one as well as on the tick.
            tokio::select! {
                _ = interval.tick() => {}
                readable = control.readable() => readable?,
            }
            if sync_enabled.load(Ordering::Acquire)
                && crate::streaming::raop_streamer::RaopStreamer::sync_due_since(
                    last_sync,
                    std::time::Duration::from_secs(1),
                )
                // Before any audio there is nothing to time: a sync then left
                // a gen 1 AirPort Express with a half second hole.
                && streamer.lock().await.has_audio()
            {
                last_sync = std::time::Instant::now();
                let packet = streamer.lock().await.create_sync_packet();
                if let Err(error) = control.send(&packet).await {
                    tracing::debug!(%error, "RAOP periodic sync failed");
                    return Err(error);
                }
            }
            if recording.load(Ordering::Acquire) {
                // Held over the sends, so that audio resuming just now cannot
                // get its sync and packet out ahead of these older ones.
                let mut streamer = streamer.lock().await;
                if let Some((sync, packet)) = streamer.keepalive_packets(idle, &silence) {
                    // Not fatal: the next one, or the audio itself, may get through.
                    if let Err(error) = control.send(&sync).await {
                        tracing::debug!(%error, "RAOP keepalive sync failed");
                    }
                    if let Err(error) = audio.send(&packet).await {
                        tracing::debug!(%error, "RAOP keepalive failed");
                    }
                }
            }
            if let Err(error) = Self::service_control(&streamer, &audio, &control).await {
                tracing::debug!(%error, "RAOP control service failed");
                return Err(error);
            }
        }
    }

    /// Timing requests are receiver-driven I/O, not a polling deadline. Waiting
    /// for the media-control tick can delay RECORD's clock negotiation.
    async fn run_clock(socket: Arc<UdpSocket>) -> std::io::Result<()> {
        let mut request = [0u8; 256];
        loop {
            let size = socket.recv(&mut request).await?;
            if size < 32 || request[1] & 0x7f != 0x52 {
                continue;
            }
            let now = crate::protocol::rtp::NtpTimestamp::now();
            let response = crate::protocol::rtp::raop_timing::RaopTimingResponse::respond_to(
                &request[..size],
                now,
                now,
            );
            if let Ok(response) = response {
                socket.send(&response).await?;
            }
        }
    }

    async fn service_control(
        streamer: &Arc<Mutex<crate::streaming::raop_streamer::RaopStreamer>>,
        audio: &UdpSocket,
        control: &UdpSocket,
    ) -> std::io::Result<()> {
        let mut buf = [0u8; 4096];
        for _ in 0..16 {
            let size = match control.try_recv(&mut buf) {
                Ok(size) => size,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            };
            if buf.len() < 2 {
                continue;
            }
            // 4-byte header, then first sequence number and count. The reply goes back
            // on the control channel. Gen 1 ignores it on the audio port.
            if size >= 8 && buf[1] & 0x7f == 0x55 {
                let Ok(request) =
                    crate::protocol::rtp::raop::RetransmitRequest::decode(&buf[4..size])
                else {
                    continue;
                };
                let replies = streamer
                    .lock()
                    .await
                    .handle_retransmit(request.seq_start, request.count);
                for reply in replies {
                    control.send(&reply).await?;
                }
            } else if size >= 16 && buf[1] & 0x7f == 0x56 {
                let packet = &buf[4..size];
                if packet.first() == Some(&0x80) && packet.len() > 8 && packet[1] & 0x7f == 0x56 {
                    audio.send(packet).await?;
                }
            }
        }
        Ok(())
    }
}

impl RaopMediaService {
    async fn shutdown(mut self) {
        self.task.abort();
        self.clock_task.abort();
        let _ = (&mut self.task).await;
        let _ = (&mut self.clock_task).await;
    }
}

impl Drop for RaopMediaService {
    fn drop(&mut self) {
        self.task.abort();
        self.clock_task.abort();
    }
}

/// Frames a RAOP device adds on top of the sender's lead before sound comes
/// out. A gen 1 `AirPort` Express measured 0.233 s beyond leads of 1.5 and 2 s on
/// its line output, against this nominal 0.25 s.
const RAOP_DEVICE_LATENCY: u32 = 11_025;

/// How long a stream may send nothing before a packet of silence goes out.
const RAOP_KEEPALIVE_IDLE: std::time::Duration = std::time::Duration::from_secs(5);

const RAOP_TCP_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// The explicitly enabled gen 1 diagnostic bounds a missing RECORD response.
/// That observation is returned as an error, never treated as playback or an
/// authorization to stream. Normal requests retain the 10-second timeout.
const RAOP_RECORD_OVERRIDE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn write_all_deadline(
    stream: &mut TcpStream,
    bytes: &[u8],
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    tokio::time::timeout(timeout, stream.write_all(bytes))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "complete RAOP request write deadline exceeded",
            )
        })?
}

/// RAOP session implementation
pub struct RaopSessionImpl {
    rtsp_session: crate::protocol::raop::RaopRtspSession,
    stream: Option<TcpStream>,
    codec: RtspCodec,
    streamer: Option<Arc<Mutex<crate::streaming::raop_streamer::RaopStreamer>>>,
    media_service: Option<RaopMediaService>,
    alac_encoder: Option<crate::audio::alac_encoder::AlacEncoder>,
    connected: bool,
    volume: f32,
    state: PlaybackState,
    server_addr: String,
    server_port: u16,
    audio_socket: Option<Arc<UdpSocket>>,
    control_socket: Option<Arc<UdpSocket>>,
    timing_socket: Option<Arc<UdpSocket>>,
    allow_record_timeout: bool,
    buffer: std::time::Duration,
    password: Option<crate::types::Password>,
    /// The device's `(realm, nonce)` once it has asked for the password.
    challenge: Option<(String, String)>,
    digest_style: DigestStyle,
}

impl RaopSessionImpl {
    /// Create new RAOP session
    #[must_use]
    pub fn new(server_addr: &str, server_port: u16) -> Self {
        Self::with_rtsp_session(
            crate::protocol::raop::RaopRtspSession::new(server_addr, server_port)
                .with_strict_response_cseq(true),
            server_addr,
            server_port,
        )
    }

    /// Create an unencrypted 44.1 kHz stereo PCM RAOP session.
    #[must_use]
    pub fn new_unencrypted_pcm(server_addr: &str, server_port: u16) -> Self {
        Self::with_rtsp_session(
            crate::protocol::raop::RaopRtspSession::new_unencrypted_pcm(server_addr, server_port)
                .with_strict_response_cseq(true),
            server_addr,
            server_port,
        )
    }

    fn with_rtsp_session(
        rtsp_session: crate::protocol::raop::RaopRtspSession,
        server_addr: &str,
        server_port: u16,
    ) -> Self {
        Self {
            rtsp_session,
            stream: None,
            codec: RtspCodec::new(),
            streamer: None,
            media_service: None,
            alac_encoder: None,
            connected: false,
            volume: 1.0,
            state: PlaybackState::default(),
            server_addr: server_addr.to_string(),
            server_port,
            audio_socket: None,
            control_socket: None,
            timing_socket: None,
            allow_record_timeout: false,
            buffer: crate::client::RaopClientConfig::default().buffer,
            password: None,
            challenge: None,
            digest_style: DigestStyle::ITunes,
        }
    }

    /// Enable or disable the bounded RECORD timeout diagnostic.
    /// A timeout remains an error and can never authorize media or playback.
    #[must_use]
    pub fn with_record_timeout(mut self, allow_record_timeout: bool) -> Self {
        self.allow_record_timeout = allow_record_timeout;
        self
    }

    /// Build a session using explicit codec, transport, and surrogate-key settings.
    #[must_use]
    pub fn with_config(
        server_addr: &str,
        server_port: u16,
        config: &crate::client::RaopClientConfig,
    ) -> Self {
        let mut session = if config.unencrypted_pcm {
            Self::new_unencrypted_pcm(server_addr, server_port)
        } else {
            Self::new(server_addr, server_port)
        }
        .with_record_timeout(config.allow_record_timeout);
        session.buffer = config.buffer;
        session.rtsp_session = session.rtsp_session.without_unchecked_challenge();
        session.password.clone_from(&config.password);
        if let Some(public_key) = &config.rsa_public_key {
            session.rtsp_session = session.rtsp_session.with_rsa_public_key(public_key.clone());
        }
        session
    }

    /// Media ports returned by the receiver's SETUP response.
    ///
    /// The source of these endpoints is the negotiated peer, never a locally
    /// advertised port that might be mistaken for their peer addresses.
    #[must_use]
    pub fn negotiated_transport(&self) -> Option<&crate::protocol::raop::RaopTransport> {
        self.rtsp_session.transport()
    }
}

impl RaopSessionImpl {
    /// RTP timestamp of the next audio packet, which metadata and progress
    /// refer to. Zero before a stream exists.
    async fn rtp_time(&self) -> u32 {
        match &self.streamer {
            Some(streamer) => streamer.lock().await.timestamp(),
            None => 0,
        }
    }

    async fn read_reply(&mut self, record: bool) -> Result<RtspResponse, AirPlayError> {
        if record {
            self.read_record_response().await
        } else {
            self.read_response().await
        }
    }

    async fn read_record_response(
        &mut self,
    ) -> Result<crate::protocol::rtsp::RtspResponse, AirPlayError> {
        if self.allow_record_timeout {
            if let Ok(response) =
                tokio::time::timeout(RAOP_RECORD_OVERRIDE_TIMEOUT, self.read_response()).await
            {
                return response;
            }
            tracing::warn!(
                timeout_ms = RAOP_RECORD_OVERRIDE_TIMEOUT.as_millis(),
                "RAOP: RECORD was not acknowledged within the diagnostic interval; rejecting media"
            );
            return Err(AirPlayError::Timeout);
        }
        self.read_response().await
    }

    async fn write_request(&mut self, request: &RtspRequest) -> Result<(), AirPlayError> {
        if std::env::var("RAOP_TRACE_RTSP").as_deref() == Ok("1") {
            tracing::info!(
                "RAOP control {}",
                crate::protocol::raop::redacted_request_summary(request)
            );
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: format!("{}:{}", self.server_addr, self.server_port),
            })?;
        let device_name = format!("{}:{}", self.server_addr, self.server_port);
        let encoded = match (&self.password, &self.challenge) {
            (Some(password), Some(challenge)) => {
                let mut signed = request.clone();
                signed.headers.insert(
                    "Authorization",
                    digest::authorization(
                        self.digest_style,
                        password.expose(),
                        challenge,
                        signed.method.as_str(),
                        &signed.uri,
                    ),
                );
                signed.encode()
            }
            _ => request.encode(),
        };
        let result = write_all_deadline(stream, &encoded, RAOP_TCP_IO_TIMEOUT).await;
        if matches!(&result, Err(error) if error.kind() == std::io::ErrorKind::TimedOut) {
            return Err(AirPlayError::Timeout);
        }
        result.map_err(|e| AirPlayError::ConnectionFailed {
            message: format!("Write failed: {e}"),
            source: Some(Box::new(e)),
            device_name,
        })
    }

    /// Send `SET_PARAMETER` and report a refusal instead of ignoring it.
    async fn set_parameter(&mut self, request: RtspRequest) -> Result<(), AirPlayError> {
        let response = self.send_request(request).await?;
        if response.status.is_success() {
            Ok(())
        } else {
            Err(AirPlayError::RtspError {
                message: "receiver refused SET_PARAMETER".to_string(),
                status_code: Some(response.status.as_u16()),
            })
        }
    }

    /// Tell the device to drop the audio it holds, about two seconds of it.
    async fn send_flush(&mut self) -> Result<(), AirPlayError> {
        let Some(streamer) = self.streamer.clone().filter(|_| self.connected) else {
            return Ok(());
        };
        let (sequence, timestamp) = {
            let streamer = streamer.lock().await;
            (streamer.sequence(), streamer.timestamp())
        };
        let request = self.rtsp_session.flush_request(sequence, timestamp);
        let response = self.send_request(request).await?;
        self.rtsp_session
            .process_response(Method::Flush, &response)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: Some(response.status.as_u16()),
            })
    }

    /// How far ahead of playback audio is sent.
    pub(super) fn lead(&self) -> std::time::Duration {
        self.buffer
    }

    async fn restart_stream(&self) {
        if let Some(streamer) = &self.streamer {
            streamer.lock().await.flush();
        }
    }

    async fn send_request(&mut self, request: RtspRequest) -> Result<RtspResponse, AirPlayError> {
        self.exchange(request, false).await
    }

    /// Send a request and read its answer, signing in if the device asks.
    /// `record` applies the bounded wait used for `RECORD`.
    async fn exchange(
        &mut self,
        request: RtspRequest,
        record: bool,
    ) -> Result<RtspResponse, AirPlayError> {
        self.write_request(&request).await?;
        let mut response = self.read_reply(record).await?;
        // A password-protected device answers 401 with a challenge. Try the
        // gen 1 spelling of the digest first, then the others.
        for style in [
            DigestStyle::ITunes,
            DigestStyle::Plain,
            DigestStyle::ITunesUpper,
        ] {
            if response.status.as_u16() != 401 {
                return Ok(response);
            }
            let challenge = response
                .headers
                .get("WWW-Authenticate")
                .and_then(digest::parse_challenge);
            if self.password.is_none() || challenge.is_none() {
                break;
            }
            self.challenge = challenge;
            self.digest_style = style;
            self.write_request(&request).await?;
            response = self.read_reply(record).await?;
        }
        if response.status.as_u16() != 401 {
            return Ok(response);
        }
        Err(AirPlayError::AuthenticationFailed {
            message: if self.password.is_some() {
                "the device rejected the password".to_string()
            } else {
                "the device needs a password".to_string()
            },
            recoverable: false,
        })
    }

    async fn read_response(&mut self) -> Result<RtspResponse, AirPlayError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: format!("{}:{}", self.server_addr, self.server_port),
            })?;

        // Read loop using codec
        loop {
            // Check if we already have a response
            match self.codec.decode() {
                Ok(Some(response)) => return Ok(response),
                Ok(None) => {} // Need more data
                Err(e) => {
                    return Err(AirPlayError::CodecError {
                        message: e.to_string(),
                    });
                }
            }

            // Read more
            let mut buf = [0u8; 4096];
            let read_fut = stream.read(&mut buf);
            let n = tokio::time::timeout(std::time::Duration::from_secs(10), read_fut)
                .await
                .map_err(|_| AirPlayError::Timeout)?
                .map_err(|e| AirPlayError::ConnectionFailed {
                    message: format!("Read failed: {e}"),
                    source: Some(Box::new(e)),
                    device_name: format!("{}:{}", self.server_addr, self.server_port),
                })?;

            if n == 0 {
                return Err(AirPlayError::ConnectionFailed {
                    message: "Connection closed".into(),
                    source: None,
                    device_name: format!("{}:{}", self.server_addr, self.server_port),
                });
            }

            self.codec
                .feed(&buf[..n])
                .map_err(|e| AirPlayError::CodecError {
                    message: e.to_string(),
                })?;
        }
    }

    async fn setup_audio_streaming(&mut self) -> Result<(), AirPlayError> {
        // Initialize audio streamer with negotiated ports
        let transport =
            self.rtsp_session
                .transport()
                .ok_or_else(|| AirPlayError::ConnectionFailed {
                    message: "RTSP session initialized without transport configuration".to_string(),
                    source: None,
                    device_name: self.server_addr.clone(),
                })?;

        let placeholder_keys = crate::protocol::raop::RaopSessionKeys {
            aes_key: [0; 16],
            aes_iv: [0; 16],
            encrypted_key: Vec::new(),
        };
        let keys = self
            .rtsp_session
            .session_keys()
            .unwrap_or(&placeholder_keys);

        let audio_socket =
            self.audio_socket
                .take()
                .ok_or_else(|| AirPlayError::ConnectionFailed {
                    message: "RTSP SETUP attempted without a pre-bound audio socket".to_string(),
                    source: None,
                    device_name: self.server_addr.clone(),
                })?;
        let control_socket =
            self.control_socket
                .take()
                .ok_or_else(|| AirPlayError::ConnectionFailed {
                    message: "RTSP SETUP attempted without a pre-bound control socket".to_string(),
                    source: None,
                    device_name: self.server_addr.clone(),
                })?;
        let timing_socket =
            self.timing_socket
                .take()
                .ok_or_else(|| AirPlayError::ConnectionFailed {
                    message: "RTSP SETUP attempted without a pre-bound timing socket".to_string(),
                    source: None,
                    device_name: self.server_addr.clone(),
                })?;

        self.connect_udp_socket(&audio_socket, transport.server_port, "audio")
            .await?;
        self.connect_udp_socket(&control_socket, transport.control_port, "control")
            .await?;
        self.connect_udp_socket(&timing_socket, transport.timing_port, "timing")
            .await?;

        let mut config = crate::streaming::raop_streamer::RaopStreamConfig::default();
        config.encrypt = !self.rtsp_session.is_unencrypted_pcm();
        config.ssrc = self.rtsp_session.stream_id();
        config.start_latency =
            u32::try_from(self.buffer.as_micros() * u128::from(config.sample_rate) / 1_000_000)
                .unwrap_or(u32::MAX);
        let alac_format = crate::audio::alac_encoder::FormatDescription::alac(
            f64::from(config.sample_rate),
            config.samples_per_packet,
            2,
        );
        self.alac_encoder = (!self.rtsp_session.is_unencrypted_pcm())
            .then(|| crate::audio::alac_encoder::AlacEncoder::new(&alac_format));
        let streamer = crate::streaming::raop_streamer::RaopStreamer::new(keys, config);
        let silence = self.encode_alac_pcm(&[0; super::raop_source::PCM_FRAME_BYTES])?;
        let service = RaopMediaService::new(
            streamer,
            Arc::clone(&audio_socket),
            Arc::clone(&control_socket),
            Arc::clone(&timing_socket),
            silence,
        );
        self.streamer = Some(service.streamer.clone());
        self.media_service = Some(service);
        self.audio_socket = Some(audio_socket);
        self.control_socket = Some(control_socket);
        self.timing_socket = Some(timing_socket);
        self.send_initial_timing().await?;

        Ok(())
    }

    async fn send_initial_timing(&self) -> Result<(), AirPlayError> {
        let streamer = self
            .streamer
            .as_ref()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "RAOP streamer must precede initial timing".to_string(),
                current_state: "transport_uninitialized".to_string(),
            })?;
        let request = streamer.lock().await.create_timing_request();
        let socket = self
            .timing_socket
            .as_ref()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "timing socket must precede initial timing".to_string(),
                current_state: "transport_uninitialized".to_string(),
            })?;
        tokio::time::timeout(std::time::Duration::from_millis(500), socket.send(&request))
            .await
            .map_err(|_| AirPlayError::Timeout)?
            .map_err(|error| AirPlayError::ConnectionFailed {
                message: "RAOP initial timing packet failed".to_string(),
                source: Some(Box::new(error)),
                device_name: self.server_addr.clone(),
            })?;
        Ok(())
    }

    fn encode_alac_pcm(&mut self, pcm: &[u8]) -> Result<Vec<u8>, AirPlayError> {
        if self.rtsp_session.is_unencrypted_pcm() {
            let mut network_order = Vec::with_capacity(pcm.len());
            for chunk in pcm.chunks_exact(2) {
                network_order.push(chunk[1]);
                network_order.push(chunk[0]);
            }
            return Ok(network_order);
        }
        let expected = 352usize * 4;
        if pcm.len() != expected {
            return Err(AirPlayError::InvalidParameter {
                name: "audio data".to_string(),
                message: format!(
                    "RAOP ALAC input must be one 352-frame stereo i16 packet ({expected} bytes), \
                     got {}",
                    pcm.len()
                ),
            });
        }

        let input_format = crate::audio::alac_encoder::FormatDescription::pcm::<i16>(44_100.0, 2);
        let mut output = vec![0u8; 4096];
        let encoded_size = self
            .alac_encoder
            .as_mut()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "ALAC encoder is not initialized".to_string(),
                current_state: "disconnected".to_string(),
            })?
            .encode(&input_format, pcm, &mut output);
        if encoded_size == 0 || encoded_size > output.len() {
            return Err(AirPlayError::PlaybackError {
                message: format!("ALAC encoder returned invalid size {encoded_size}"),
            });
        }
        output.truncate(encoded_size);
        Ok(output)
    }

    async fn negotiate_audio_transport(&mut self) -> Result<(), AirPlayError> {
        // Bind every UDP socket before SETUP so the receiver can reach the
        // control and timing endpoints advertised in the Transport header.
        let device_name = format!("{}:{}", self.server_addr, self.server_port);
        let audio_socket = self.bind_udp_socket("audio").await?;
        let control_socket = self.bind_udp_socket("control").await?;
        let timing_socket = self.bind_udp_socket("timing").await?;
        let control_port = control_socket
            .local_addr()
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Failed to read control socket address: {e}"),
                source: Some(Box::new(e)),
                device_name: device_name.clone(),
            })?
            .port();
        let timing_port = timing_socket
            .local_addr()
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Failed to read timing socket address: {e}"),
                source: Some(Box::new(e)),
                device_name,
            })?
            .port();
        self.audio_socket = Some(audio_socket);
        self.control_socket = Some(control_socket);
        self.timing_socket = Some(timing_socket);

        tracing::info!(control_port, timing_port, "RAOP: sending SETUP");
        let req = self.rtsp_session.setup_request(control_port, timing_port);
        let resp = self.send_request(req).await?;
        tracing::info!(status = resp.status.as_u16(), "RAOP: SETUP response");
        self.rtsp_session
            .process_response(Method::Setup, &resp)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: Some(resp.status.as_u16()),
            })?;
        if let Some(transport) = self.rtsp_session.transport() {
            tracing::info!(
                server_audio_port = transport.server_port,
                server_control_port = transport.control_port,
                server_timing_port = transport.timing_port,
                "RAOP: negotiated UDP transport"
            );
        }

        self.setup_audio_streaming().await
    }

    async fn bind_udp_socket(&self, name: &'static str) -> Result<Arc<UdpSocket>, AirPlayError> {
        let socket =
            UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|e| AirPlayError::ConnectionFailed {
                    message: format!("Failed to bind {name} socket: {e}"),
                    source: Some(Box::new(e)),
                    device_name: self.server_addr.clone(),
                })?;
        Ok(Arc::new(socket))
    }

    async fn connect_udp_socket(
        &self,
        socket: &UdpSocket,
        port: u16,
        name: &'static str,
    ) -> Result<(), AirPlayError> {
        socket
            .connect((self.server_addr.as_str(), port))
            .await
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Failed to connect {name} socket: {e}"),
                source: Some(Box::new(e)),
                device_name: self.server_addr.clone(),
            })
    }
}

#[async_trait]
impl AirPlaySession for RaopSessionImpl {
    async fn connect(&mut self) -> Result<(), AirPlayError> {
        // Connect TCP
        let addr = format!("{}:{}", self.server_addr, self.server_port);
        let stream = tokio::time::timeout(RAOP_TCP_IO_TIMEOUT, TcpStream::connect(&addr))
            .await
            .map_err(|_| AirPlayError::Timeout)?
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Connect failed: {e}"),
                source: Some(Box::new(e)),
                device_name: addr.clone(),
            })?;
        self.stream = Some(stream);

        // 1. Send OPTIONS
        tracing::info!(%addr, "RAOP: sending OPTIONS");
        let req = self.rtsp_session.options_request();
        let resp = self.send_request(req).await?;
        tracing::info!(status = resp.status.as_u16(), "RAOP: OPTIONS response");
        self.rtsp_session
            .process_response(Method::Options, &resp)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: None,
            })?;

        // 2. Send ANNOUNCE with SDP
        let client_ip = self
            .stream
            .as_ref()
            .ok_or_else(|| AirPlayError::Disconnected {
                device_name: addr.clone(),
            })?
            .local_addr()
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Failed to read RTSP local address: {e}"),
                source: Some(Box::new(e)),
                device_name: addr.clone(),
            })?
            .ip()
            .to_string();
        let sdp = self
            .rtsp_session
            .prepare_announce_for_client(&client_ip)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: None,
            })?;
        tracing::info!("RAOP: sending ANNOUNCE");
        let req = self.rtsp_session.announce_request(&sdp);
        let resp = self.send_request(req).await?;
        tracing::info!(status = resp.status.as_u16(), "RAOP: ANNOUNCE response");
        self.rtsp_session
            .process_response(Method::Announce, &resp)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: None,
            })?;

        self.negotiate_audio_transport().await?;

        if self.allow_record_timeout {
            // Keep hardware qualification at a conservative level before the
            // diagnostic RECORD-ahead path, matching proven legacy ordering.
            let req = self.rtsp_session.set_volume_request(-20.1);
            let resp = self.send_request(req).await?;
            tracing::info!(
                status = resp.status.as_u16(),
                "RAOP: initial volume response"
            );
        }

        // 4. Send RECORD to start
        tracing::info!("RAOP: sending RECORD");
        let initial_timestamp = self
            .streamer
            .as_ref()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "RAOP streamer is not initialized".to_string(),
                current_state: "disconnected".to_string(),
            })?
            .lock()
            .await
            .start_latency();
        let req = self.rtsp_session.record_request(0, initial_timestamp);
        let resp = self.exchange(req, true).await?;
        tracing::info!(status = resp.status.as_u16(), "RAOP: RECORD response");
        self.rtsp_session
            .process_response(Method::Record, &resp)
            .map_err(|e| AirPlayError::RtspError {
                message: e,
                status_code: Some(resp.status.as_u16()),
            })?;

        self.connected = true;
        self.state.is_playing = true;
        if let Some(service) = &self.media_service {
            service.sync_enabled.store(true, Ordering::Release);
            service.recording.store(true, Ordering::Release);
        }
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), AirPlayError> {
        if self.connected {
            // Send TEARDOWN
            let req = self.rtsp_session.teardown_request();
            if let Ok(resp) = self.send_request(req).await {
                let _ = self.rtsp_session.process_response(Method::Teardown, &resp);
            }
        }

        if let Some(service) = self.media_service.take() {
            service.shutdown().await;
        }
        self.audio_socket = None;
        self.control_socket = None;
        self.timing_socket = None;
        self.streamer = None;
        self.stream = None;
        self.connected = false;
        self.state = PlaybackState::default();
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn play(&mut self) -> Result<(), AirPlayError> {
        // RECORD was acknowledged during connect and stays in force across a
        // pause: gen 1 answers a second RECORD with 455, so resuming only
        // restarts sync and media.
        if self.connected && !self.state.is_playing {
            if let Some(service) = &self.media_service {
                service.sync_enabled.store(true, Ordering::Release);
            }
            self.state.is_playing = true;
        }
        Ok(())
    }

    async fn pause(&mut self) -> Result<(), AirPlayError> {
        // Classic RAOP pauses with FLUSH: gen 1 answers PAUSE with 501.
        self.send_flush().await?;
        // Stop syncing first, so none goes out for the restarted stream yet.
        if let Some(service) = &self.media_service {
            service.sync_enabled.store(false, Ordering::Release);
        }
        self.restart_stream().await;
        self.state.is_playing = false;
        Ok(())
    }

    async fn stop(&mut self) -> Result<(), AirPlayError> {
        self.pause().await?;
        self.state.position_secs = 0.0;
        Ok(())
    }

    async fn set_volume(&mut self, volume: f32) -> Result<(), AirPlayError> {
        // Convert to dB: 0.0 = -144dB (mute), 1.0 = 0dB
        // Using a simple log scale approximation or -30dB floor
        // volume_db = 20 * log10(volume) is standard.
        // if volume is 0, -144.0.

        let volume_db = if volume <= 0.0 {
            -144.0
        } else {
            // AirPlay attenuation runs from -30 to 0 dB, with -144 for mute.
            (20.0 * volume.log10()).max(-30.0)
        };

        let req = self.rtsp_session.set_volume_request(volume_db);
        self.set_parameter(req).await?;

        // Report what the receiver was set to, including the -30 dB floor.
        self.volume = if volume <= 0.0 {
            0.0
        } else {
            10f32.powf(volume_db / 20.0)
        };
        Ok(())
    }

    async fn get_volume(&self) -> Result<f32, AirPlayError> {
        Ok(self.volume)
    }

    async fn stream_audio(&mut self, data: &[u8]) -> Result<(), AirPlayError> {
        if let Some(service) = &self.media_service
            && service.task.is_finished()
        {
            return Err(AirPlayError::PlaybackError {
                message: "RAOP clock and retransmission service stopped unexpectedly".to_string(),
            });
        }
        if !self.state.is_playing {
            return Ok(());
        }
        let streamer = self
            .streamer
            .clone()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "RAOP streamer is not initialized".to_string(),
                current_state: "disconnected".to_string(),
            })?;
        let socket = self
            .audio_socket
            .clone()
            .ok_or_else(|| AirPlayError::InvalidState {
                message: "RAOP audio socket is not initialized".to_string(),
                current_state: "disconnected".to_string(),
            })?;
        let payload = self.encode_alac_pcm(data)?;
        // Held over the sends to keep them in order with the idle keepalive.
        let mut streamer = streamer.lock().await;
        let sync = streamer.opening_sync_packet();
        let packet = streamer.encode_frame(&payload);
        if let (Some(sync), Some(control)) = (sync, &self.control_socket)
            && let Err(error) = control.send(&sync).await
        {
            tracing::debug!(%error, "RAOP opening sync failed");
        }
        socket
            .send(&packet)
            .await
            .map_err(|e| AirPlayError::ConnectionFailed {
                message: format!("Failed to send audio packet: {e}"),
                source: Some(Box::new(e)),
                device_name: self.server_addr.clone(),
            })?;
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), AirPlayError> {
        self.send_flush().await?;
        self.restart_stream().await;
        Ok(())
    }

    async fn set_metadata(&mut self, track: &TrackInfo) -> Result<(), AirPlayError> {
        // TrackMetadata from protocol/daap
        let meta = crate::protocol::daap::TrackMetadata {
            title: Some(track.title.clone()),
            artist: Some(track.artist.clone()),
            album: track.album.clone(),
            genre: track.genre.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            duration_ms: track.duration_secs.map(|s| {
                let ms = s * 1000.0;
                if ms >= f64::from(u32::MAX) {
                    u32::MAX
                } else if ms < 0.0 {
                    0
                } else {
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "Duration in seconds * 1000 fits in u32 (max ~49 days) and is \
                                  checked for bounds"
                    )]
                    {
                        ms as u32
                    }
                }
            }),
            ..Default::default()
        };

        let rtptime = self.rtp_time().await;
        let req = self.rtsp_session.set_metadata_request(&meta, rtptime);
        self.set_parameter(req).await?;
        Ok(())
    }

    async fn set_artwork(&mut self, data: &[u8]) -> Result<(), AirPlayError> {
        // Detect format or default
        let format = crate::protocol::daap::ArtworkFormat::detect(data)
            .unwrap_or(crate::protocol::daap::ArtworkFormat::Jpeg);

        let artwork = crate::protocol::daap::Artwork {
            data: data.to_vec(),
            format,
        };

        let rtptime = self.rtp_time().await;
        let req = self.rtsp_session.set_artwork_request(&artwork, rtptime);
        self.set_parameter(req).await?;
        Ok(())
    }

    async fn output_latency(&self) -> Option<Duration> {
        let streamer = self.streamer.as_ref()?.lock().await;
        let frames = u64::from(streamer.start_latency()) + u64::from(RAOP_DEVICE_LATENCY);
        Some(Duration::from_micros(
            frames * 1_000_000 / u64::from(streamer.sample_rate()),
        ))
    }

    async fn set_progress(
        &mut self,
        position: Duration,
        duration: Duration,
    ) -> Result<(), AirPlayError> {
        // RAOP carries RTP timestamps at 44.1 kHz, which wrap.
        let frames = |time: Duration| {
            u32::try_from(time.as_millis().saturating_mul(441) / 10).unwrap_or(u32::MAX)
        };
        let now = self.rtp_time().await;
        let start = now.wrapping_sub(frames(position));
        let progress = crate::protocol::daap::DmapProgress::new(
            start,
            now,
            start.wrapping_add(frames(duration)),
        );
        let req = self.rtsp_session.set_progress_request(&progress);
        self.set_parameter(req).await
    }

    async fn playback_state(&self) -> PlaybackState {
        self.state.clone()
    }

    fn protocol_version(&self) -> &'static str {
        "RAOP/1.0"
    }
}

/// `AirPlay` 2 session implementation
pub struct AirPlay2SessionImpl {
    client: AirPlayClient,
    device: AirPlayDevice,
    connected: bool,
}

impl AirPlay2SessionImpl {
    /// Create new `AirPlay` 2 session
    #[must_use]
    pub fn new(device: AirPlayDevice, config: AirPlayConfig) -> Self {
        Self {
            client: AirPlayClient::new(config),
            device,
            connected: false,
        }
    }
}

#[async_trait]
impl AirPlaySession for AirPlay2SessionImpl {
    async fn connect(&mut self) -> Result<(), AirPlayError> {
        self.client.connect(&self.device).await?;
        self.connected = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), AirPlayError> {
        self.connected = false;
        self.client.disconnect().await
    }

    fn is_connected(&self) -> bool {
        // Tracked locally because the trait method is sync and AirPlayClient's is async.
        // This does not notice a connection the device drops on its own.
        self.connected
    }

    async fn play(&mut self) -> Result<(), AirPlayError> {
        self.client.play().await
    }

    async fn pause(&mut self) -> Result<(), AirPlayError> {
        self.client.pause().await
    }

    async fn stop(&mut self) -> Result<(), AirPlayError> {
        self.client.stop().await
    }

    async fn set_volume(&mut self, volume: f32) -> Result<(), AirPlayError> {
        self.client.set_volume(volume).await
    }

    async fn get_volume(&self) -> Result<f32, AirPlayError> {
        Ok(self.client.volume().await)
    }

    async fn stream_audio(&mut self, _data: &[u8]) -> Result<(), AirPlayError> {
        // AirPlayClient supports streaming via AudioSource.
        // To support raw bytes, we would need a push-based source.
        // For now, return not implemented
        Err(AirPlayError::NotImplemented {
            feature: "raw byte streaming for AirPlay 2".to_string(),
        })
    }

    async fn flush(&mut self) -> Result<(), AirPlayError> {
        // AirPlay 2 flushing is handled by controller usually
        Ok(())
    }

    async fn set_metadata(&mut self, track: &TrackInfo) -> Result<(), AirPlayError> {
        // TrackMetadata from protocol/daap
        let meta = crate::protocol::daap::TrackMetadata {
            title: Some(track.title.clone()),
            artist: Some(track.artist.clone()),
            album: track.album.clone(),
            genre: track.genre.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            duration_ms: track.duration_secs.map(|s| {
                let ms = s * 1000.0;
                if ms >= f64::from(u32::MAX) {
                    u32::MAX
                } else if ms < 0.0 {
                    0
                } else {
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "Duration in seconds * 1000 fits in u32 (max ~49 days) and is \
                                  checked for bounds"
                    )]
                    {
                        ms as u32
                    }
                }
            }),
            ..Default::default()
        };

        self.client.set_metadata(meta).await
    }

    async fn set_artwork(&mut self, data: &[u8]) -> Result<(), AirPlayError> {
        // Detect format or default
        let format = crate::protocol::daap::ArtworkFormat::detect(data)
            .unwrap_or(crate::protocol::daap::ArtworkFormat::Jpeg);
        let mime_type = format.mime_type();

        self.client.set_artwork(data, mime_type).await
    }

    async fn playback_state(&self) -> PlaybackState {
        self.client.playback_state().await
    }

    fn protocol_version(&self) -> &'static str {
        "AirPlay/2.0"
    }
}

#[cfg(test)]
#[path = "session/tcp_deadline_tests.rs"]
mod tcp_deadline_tests;

#[cfg(test)]
#[path = "session/raop_media_tests.rs"]
mod raop_media_tests;
