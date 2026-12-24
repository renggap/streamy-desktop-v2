//! Broadcast stream session management.
//! Manages lifecycle: Profile -> AudioPipeline -> StreamTransport -> SourceClient.
//! Implements drop baselining, 250ms Backpressure throttling, and idempotent teardown.
//!
//! Every start bumps a generation counter; callbacks from an older session
//! (late transport states, a mic error racing a user stop) carry their
//! generation and are ignored once it is stale.

use parking_lot::Mutex;
use serde::Serialize;
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio::pipeline::{AudioPipeline, LevelFeedFn};
use crate::audio::sink::{Mp3DirectSink, Mp3EncodeSink, StreamSink};
use crate::audio::source::AudioSource;
use crate::core::audio_config_rules::{
    AudioConfig, AudioConfigRules, BroadcastMode, Codec, DjProtocol,
};
use crate::core::backoff::MAX_ATTEMPTS;
use crate::core::teardown_state::{resolve_teardown_state, StreamState, TransportState};
use crate::net::client::{AbortHandle, SourceClient, StationInfo, TitleAck};
use crate::net::fallback::FallbackSourceClient;
use crate::net::icecast::IcecastSourceClient;
use crate::net::shoutcast_v1::ShoutcastV1Client;
use crate::net::transport::{ReconnectPolicy, StreamTransport};
use crate::net::uvox::UvoxClient;
use streamy_lame::Mp3Encoder;

/// Total across ALL destinations, not each: a wedged worker eats the budget
/// and every one after it is aborted on the spot.
const TEARDOWN_CLOSE_BUDGET: Duration = Duration::from_millis(300);
/// A wrong host/port should surface quickly instead of walking the whole ladder.
const INITIAL_CONNECT_ATTEMPTS: u32 = 4;
const DEFAULT_GENRE: &str = "Speech";

type StreamStateCallback = Arc<dyn Fn(StreamState) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct StreamProfile {
    pub id: i64,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub sid: u32,
    pub password: String,
    pub mount: String,
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub sample_rate_hz: u32,
    pub mono: bool,
    pub mode: BroadcastMode,
    pub dj_user: Option<String>,
    pub dj_password: Option<String>,
    pub dj_port: Option<u16>,
    pub dj_protocol: DjProtocol,
    pub dj_mount: Option<String>,
    /// Station name announced to the server; falls back to `name` when blank.
    pub stream_name: String,
    pub genre: String,
    pub station_url: String,
    pub public: bool,
    pub auto_reconnect: bool,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            host: String::new(),
            port: 8000,
            sid: 1,
            password: String::new(),
            mount: String::new(),
            codec: Codec::MP3,
            bitrate_kbps: 64,
            sample_rate_hz: 44_100,
            mono: true,
            mode: BroadcastMode::SOURCE,
            dj_user: None,
            dj_password: None,
            dj_port: None,
            dj_protocol: DjProtocol::ULTRAVOX,
            dj_mount: None,
            stream_name: String::new(),
            genre: String::new(),
            station_url: String::new(),
            public: true,
            auto_reconnect: true,
        }
    }
}

/// Live numbers for the UI, all measured in the core (not guessed by the UI).
#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamStats {
    pub bytes_sent: u64,
    /// Seconds since the current connection went live; 0 when not live.
    pub live_secs: u64,
    /// Seconds since start() was called; 0 when idle.
    pub session_secs: u64,
    pub dropped_frames: u64,
    pub recording: bool,
    pub recording_path: Option<String>,
    pub recording_bytes: u64,
    pub recording_secs: u64,
    pub now_playing: Option<String>,
    /// Per-destination numbers; one entry per server, in selection order.
    pub servers: Vec<ServerStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStats {
    pub id: i64,
    pub name: String,
    pub state: StreamState,
    pub bytes_sent: u64,
    pub dropped_frames: u64,
}

type SharedClient = Arc<Mutex<Box<dyn SourceClient>>>;

/// Where the session's title-verdict acks go (see [TitleAck]); the Tauri layer
/// forwards them to the UI so a "Title updated" toast only appears when the
/// server really took the title.
type TitleAckCallback = Arc<dyn Fn(TitleAck) + Send + Sync>;

/// One server connection: its own transport, client and reconnect ladder.
/// Destinations are independent: one failing never tears the others down.
pub(crate) struct Destination {
    client: SharedClient,
    abort: AbortHandle,
    id: i64,
    name: String,
    transport: Arc<StreamTransport>,
    /// Latest transport verdict; `None` while the worker has not reported yet.
    state: Arc<Mutex<Option<TransportState>>>,
    /// Title push pending for THIS server (each has its own live moment).
    title_pending: Arc<AtomicBool>,
    drop_baseline: AtomicU64,
}

struct Active {
    pipeline: AudioPipeline,
    destinations: Vec<Destination>,
    started: Instant,
    /// What the encoder actually produces (after clamping).
    config: AudioConfig,
}

/// Title to (re)announce: set by the UI, delivered by each transport worker
/// right after its connect and between audio frames.
#[derive(Default)]
struct NowPlaying {
    title: Mutex<Option<String>>,
}

pub struct StreamSession {
    active: Mutex<Option<Active>>,
    generation: AtomicU64,
    current_state: Mutex<StreamState>,
    state_callback: StreamStateCallback,

    live_since: Mutex<Option<Instant>>,
    now_playing: Arc<NowPlaying>,

    is_recording: AtomicBool,
    recording_path: Mutex<Option<String>>,
    recording_since: Mutex<Option<Instant>>,
    /// UI-facing now-playing verdict channel (set at start, per session).
    title_ack: Mutex<TitleAckCallback>,
    /// The last USER-initiated push whose verdict the UI is waiting on. Only
    /// its verdict is forwarded (a toast per playlist track or reconnect replay
    /// would be spam); automatic pushes still reach the server, just silently.
    /// Every live destination answers separately; the UI hears ONE verdict once
    /// all of them have (or the deadline passes), `ok` only if none refused.
    pending_verdict: Arc<Mutex<Option<PendingVerdict>>>,
}

/// How long the UI waits for slow servers' title verdicts before toasting with
/// what it has (v1 admin pushes can take ~9 s to time out on a dead Weblet).
const TITLE_VERDICT_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct PendingVerdict {
    title: String,
    /// Live destinations at push time; acks beyond this are replays, ignored.
    expected: usize,
    oks: usize,
    fails: usize,
}

impl StreamSession {
    pub fn new(state_callback: StreamStateCallback) -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(None),
            generation: AtomicU64::new(0),
            current_state: Mutex::new(StreamState::Idle),
            state_callback,
            live_since: Mutex::new(None),
            now_playing: Arc::new(NowPlaying::default()),
            is_recording: AtomicBool::new(false),
            recording_path: Mutex::new(None),
            recording_since: Mutex::new(None),
            title_ack: Mutex::new(Arc::new(|_| {})),
            pending_verdict: Arc::new(Mutex::new(None)),
        })
    }

    /// Set where title-verdict acks are reported. Must be called before start().
    pub fn set_title_ack_callback(&self, cb: TitleAckCallback) {
        *self.title_ack.lock() = cb;
    }

    pub fn state(&self) -> StreamState {
        self.current_state.lock().clone()
    }

    pub fn is_active(&self) -> bool {
        self.active.lock().is_some()
    }

    pub fn is_recording(&self) -> bool {
        self.is_recording.load(Ordering::SeqCst)
    }

    pub fn recording_path(&self) -> Option<String> {
        self.recording_path.lock().clone()
    }

    pub fn stats(&self) -> StreamStats {
        let active = self.active.lock();
        let Some(a) = active.as_ref() else {
            return StreamStats {
                now_playing: self.now_playing.title.lock().clone(),
                ..Default::default()
            };
        };
        let recording_path = self.recording_path.lock().clone();
        let recording = self.is_recording();
        let recording_bytes = match (&recording_path, recording) {
            (Some(p), true) => std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            _ => 0,
        };
        let servers: Vec<ServerStats> = a
            .destinations
            .iter()
            .map(|d| ServerStats {
                id: d.id,
                name: d.name.clone(),
                state: self.destination_state(d),
                bytes_sent: d.transport.bytes_sent(),
                dropped_frames: d
                    .transport
                    .dropped_frames()
                    .saturating_sub(d.drop_baseline.load(Ordering::SeqCst)),
            })
            .collect();
        StreamStats {
            bytes_sent: servers.iter().map(|s| s.bytes_sent).sum(),
            live_secs: self
                .live_since
                .lock()
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0),
            session_secs: a.started.elapsed().as_secs(),
            dropped_frames: servers.iter().map(|s| s.dropped_frames).sum(),
            recording,
            recording_path: if recording { recording_path } else { None },
            recording_bytes,
            recording_secs: if recording {
                self.recording_since
                    .lock()
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0)
            } else {
                0
            },
            now_playing: self.now_playing.title.lock().clone(),
            servers,
        }
    }

    /// Map a destination's latest transport verdict to the UI state.
    fn destination_state(&self, d: &Destination) -> StreamState {
        match d.state.lock().clone() {
            None => StreamState::Connecting,
            Some(TransportState::Connecting) => StreamState::Connecting,
            Some(TransportState::Live) => StreamState::Live { dropped_frames: 0 },
            Some(TransportState::Reconnecting { attempt })
            | Some(TransportState::Backoff { attempt, .. }) => {
                if attempt == 0 {
                    StreamState::Connecting
                } else {
                    StreamState::Reconnecting { attempt }
                }
            }
            // Backpressure only fires on a live socket (the old single-transport
            // path kept Live and just updated the drop count); reading the
            // aggregate here would make the aggregate depend on itself.
            Some(TransportState::Backpressure { .. }) => StreamState::Live { dropped_frames: 0 },
            Some(TransportState::Failed { reason }) => StreamState::Error { reason },
        }
    }

    /// Aggregate state: any live server is Live; else any still trying is
    /// Connecting/Reconnecting; else Error once every server gave up.
    fn aggregate_state(&self) -> StreamState {
        let active = self.active.lock();
        let Some(a) = active.as_ref() else {
            return self.current_state.lock().clone();
        };
        let states: Vec<StreamState> = a
            .destinations
            .iter()
            .map(|d| self.destination_state(d))
            .collect();
        let dropped: u64 = states
            .iter()
            .filter_map(|s| match s {
                StreamState::Live { dropped_frames } => Some(*dropped_frames),
                _ => None,
            })
            .sum();
        if states.iter().any(|s| matches!(s, StreamState::Live { .. })) {
            return StreamState::Live {
                dropped_frames: dropped,
            };
        }
        let mut max_attempt = 0;
        let mut any_trying = false;
        for s in &states {
            match s {
                StreamState::Connecting => any_trying = true,
                StreamState::Reconnecting { attempt } => {
                    any_trying = true;
                    max_attempt = max_attempt.max(*attempt);
                }
                _ => {}
            }
        }
        if any_trying {
            return if max_attempt == 0 {
                StreamState::Connecting
            } else {
                StreamState::Reconnecting {
                    attempt: max_attempt,
                }
            };
        }
        // Every server terminal: report the first error (they all failed).
        let reason = states
            .iter()
            .find_map(|s| match s {
                StreamState::Error { reason } => Some(reason.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "all servers failed".into());
        StreamState::Error { reason }
    }

    /// Called after any destination's verdict changes: refresh the aggregate
    /// and fail the whole session only when EVERY server has given up.
    fn refresh_aggregate(self: &Arc<Self>, gen: u64) {
        if !self.is_current(gen) {
            return;
        }
        let next = self.aggregate_state();
        match &next {
            StreamState::Live { .. } => {
                if !matches!(*self.live_since.lock(), Some(_)) {
                    *self.live_since.lock() = Some(Instant::now());
                }
            }
            StreamState::Error { .. } => {
                *self.live_since.lock() = None;
                // Still-live peers must not be torn down by one failure.
                let active = self.active.lock();
                let any_alive = active.as_ref().is_some_and(|a| {
                    a.destinations.iter().any(|d| {
                        !matches!(d.state.lock().as_ref(), Some(TransportState::Failed { .. }))
                    })
                });
                if any_alive {
                    return;
                }
                drop(active);
                self.fail(
                    gen,
                    match next {
                        StreamState::Error { reason } => reason,
                        _ => unreachable!(),
                    },
                );
                return;
            }
            _ => *self.live_since.lock() = None,
        }
        self.set_state_if_changed(next);
    }

    pub fn start(
        self: &Arc<Self>,
        profiles: Vec<StreamProfile>,
        audio_source: Box<dyn AudioSource>,
        level_feed: Option<LevelFeedFn>,
    ) -> Result<(), String> {
        self.stop_and_shutdown(false);

        let Some(primary) = profiles.first() else {
            return Err("no_profile".into());
        };
        for p in &profiles {
            if p.host.trim().is_empty() {
                return Err(format!("No server address configured for {}", p.name));
            }
            // Only a LAME encoder ships, so the wire format is always MP3. Sending
            // MP3 frames labelled audio/aacp makes DNAS reject or garble the stream.
            if p.codec != Codec::MP3 {
                tracing::warn!(
                    "profile codec {:?} unsupported by this build; streaming MP3",
                    p.codec
                );
            }
        }
        // ponytail: one encoder feeds every server. A server whose clamped
        // format differs from the first selection is refused up front rather
        // than silently sent the wrong bitrate. Per-server encoders if a user
        // ever needs mixed formats in one broadcast.
        let clamp = |p: &StreamProfile| {
            AudioConfigRules::clamp(AudioConfig {
                codec: Codec::MP3,
                bitrate_kbps: p.bitrate_kbps,
                sample_rate_hz: p.sample_rate_hz,
                mono: p.mono,
            })
        };
        let cfg = clamp(primary);
        let mismatched: Vec<&str> = profiles
            .iter()
            .filter(|p| clamp(p) != cfg)
            .map(|p| p.name.as_str())
            .collect();
        if !mismatched.is_empty() {
            return Err(format!(
                "audio_config_mismatch: {} must use {} kbps / {} Hz / {} like {}",
                mismatched.join(", "),
                cfg.bitrate_kbps,
                cfg.sample_rate_hz,
                if cfg.mono { "mono" } else { "stereo" },
                primary.name
            ));
        }

        let encoder = Mp3Encoder::new(cfg.sample_rate_hz, cfg.bitrate_kbps, cfg.mono)
            .map_err(|e| format!("Failed to create MP3 encoder: {:?}", e))?;

        let channels = if cfg.mono { 1 } else { 2 };
        let mime = "audio/mpeg".to_string();
        let bitrate_kbps = cfg.bitrate_kbps;

        // Claim a generation for this session; everything below is tagged with it.
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        let mut destinations: Vec<Destination> = Vec::with_capacity(profiles.len());
        let mut transports: Vec<Arc<StreamTransport>> = Vec::with_capacity(profiles.len());

        for profile in profiles {
            let station = StationInfo {
                url: if profile.station_url.trim().is_empty() {
                    StationInfo::default().url
                } else {
                    profile.station_url.trim().to_string()
                },
                public: profile.public,
            };
            let is_dj = profile.mode == BroadcastMode::DJ;
            let mut source: Box<dyn SourceClient> = if !is_dj {
                Box::new(
                    UvoxClient::new(
                        profile.host.clone(),
                        profile.port,
                        profile.sid,
                        profile.password.clone(),
                        mime.clone(),
                        cfg.sample_rate_hz,
                        channels,
                        None,
                    )
                    .with_station(station),
                )
            } else {
                // DJ mode: authenticate with the DJ credential pair
                // (dj_user + dj_password), not the source password.
                let dj_port = profile.dj_port.unwrap_or(profile.port);
                let dj_password = profile
                    .dj_password
                    .clone()
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| profile.password.clone());
                let dj_user = profile.dj_user.clone().filter(|u| !u.trim().is_empty());
                match profile.dj_protocol {
                    DjProtocol::ULTRAVOX => {
                        // SHOUTcast DJ ports come in several styles, all live-probed on Android:
                        // panels may advertise a v1 login whose source port is the listed port + 1
                        // (Centova / sc_trans2), others speak only Ultravox on the listed port, and
                        // raw sc_trans opens djport2 at the listed port + 2 (Centova convention:
                        // panel 8092, v1 on 8093, Ultravox DJ on 8094). An Ultravox DJ that only
                        // tries the entered port dead-ends at sc_trans's Weblet, which stays SILENT
                        // on binary handshakes -> a ~6 s timeout that looks like "connected, then
                        // dropped after a few seconds". So try v1 on +1 first, then Ultravox on the
                        // listed port, then Ultravox on +2. The wire is always MP3 here, so the v1
                        // leg's MP3-only rule holds.
                        let uvox = Box::new(
                            UvoxClient::new(
                                profile.host.clone(),
                                dj_port,
                                profile.sid,
                                dj_password.clone(),
                                mime.clone(),
                                cfg.sample_rate_hz,
                                channels,
                                dj_user.clone(),
                            )
                            .with_station(station.dup()),
                        ) as Box<dyn SourceClient>;
                        let uvox_alt = if dj_port < 65_533 {
                            Box::new(
                                UvoxClient::new(
                                    profile.host.clone(),
                                    dj_port + 2,
                                    profile.sid,
                                    dj_password.clone(),
                                    mime.clone(),
                                    cfg.sample_rate_hz,
                                    channels,
                                    dj_user.clone(),
                                )
                                .with_station(station.dup()),
                            ) as Box<dyn SourceClient>
                        } else {
                            uvox.clone_box()
                        };
                        let ultravox_chain = Box::new(FallbackSourceClient::new(uvox, uvox_alt))
                            as Box<dyn SourceClient>;
                        if dj_port < 65_535 {
                            let v1 = Box::new(
                                ShoutcastV1Client::new(
                                    profile.host.clone(),
                                    dj_port + 1,
                                    dj_user.clone().unwrap_or_default(),
                                    dj_password,
                                    dj_port, // titles: admin.cgi on the listed (panel) port
                                )
                                .with_sid(profile.sid.max(1)),
                            ) as Box<dyn SourceClient>;
                            Box::new(FallbackSourceClient::new(v1, ultravox_chain))
                        } else {
                            ultravox_chain
                        }
                    }
                    DjProtocol::ICECAST => Box::new(
                        IcecastSourceClient::new(
                            profile.host.clone(),
                            dj_port,
                            profile.dj_mount.clone().unwrap_or_else(|| "/".into()),
                            profile.dj_user.clone().unwrap_or_default(),
                            dj_password,
                            mime.clone(),
                        )
                        .with_station(station),
                    ),
                }
            };

            // The source reports the server's verdict on every title push; only a
            // USER-initiated push's verdict is forwarded to the UI (see
            // [user_ack_title]) so automatic announces and replays stay silent.
            let title_ack_cb = self.title_ack.lock().clone();
            let pending_verdict = self.pending_verdict.clone();
            source.set_title_ack(Arc::new(move |ack| {
                if let Some(v) = Self::record_verdict(&pending_verdict, &ack) {
                    title_ack_cb(v);
                }
            }));

            let abort = source.abort_handle();
            let client: SharedClient = Arc::new(Mutex::new(source));
            let title_pending = Arc::new(AtomicBool::new(false));
            let dest_state_slot: Arc<Mutex<Option<TransportState>>> = Arc::new(Mutex::new(None));

            let station_name = if profile.stream_name.trim().is_empty() {
                profile.name.trim().to_string()
            } else {
                profile.stream_name.trim().to_string()
            };
            let genre = if profile.genre.trim().is_empty() {
                DEFAULT_GENRE.to_string()
            } else {
                profile.genre.trim().to_string()
            };

            // Connect callback (transport worker, blocking pool)
            let client_conn = client.clone();
            let np_conn = self.now_playing.clone();
            let pending_conn = title_pending.clone();
            let connect_fn = Arc::new(move || {
                let mut cl = client_conn.lock();
                cl.connect(bitrate_kbps, &station_name, &genre)?;
                // A fresh connection has no title yet: re-announce the current one.
                if np_conn.title.lock().is_some() {
                    pending_conn.store(true, Ordering::SeqCst);
                }
                Ok(())
            });

            // Send callback (transport worker). Pending titles ride between frames so
            // the UI never blocks on the client lock.
            let client_send = client.clone();
            let np_send = self.now_playing.clone();
            let pending_send = title_pending.clone();
            let send_fn = Arc::new(move |frame: &[u8]| {
                let mut cl = client_send.lock();
                cl.send(frame)?;
                if pending_send.swap(false, Ordering::SeqCst) {
                    let title = np_send.title.lock().clone();
                    if let Some(t) = title {
                        if let Err(e) = cl.update_now_playing(&t) {
                            tracing::warn!("now-playing update failed: {e}");
                            // The push died on the wire (e.g. a failing 0x902 write on
                            // a dying socket): keep the title pending so the next
                            // frame — or the reconnect's replay — tries again instead
                            // of silently dropping it.
                            pending_send.store(true, Ordering::SeqCst);
                        }
                    }
                }
                Ok(())
            });

            // Per-destination verdicts drive the aggregate; stale generations are
            // ignored so a stopped server can't resurrect state.
            let session_weak = Arc::downgrade(self);
            let dest_state = dest_state_slot.clone();
            let on_state_fn = Arc::new(move |ts: TransportState| {
                {
                    // Backpressure is a pulse, not a state: keep Live visible.
                    if !matches!(ts, TransportState::Backpressure { .. }) {
                        *dest_state.lock() = Some(ts.clone());
                    }
                }
                if let Some(session) = session_weak.upgrade() {
                    session.handle_transport_state(gen, ts);
                }
            });

            let transport = Arc::new(StreamTransport::new(connect_fn, send_fn, on_state_fn, None));
            transport.set_policy(ReconnectPolicy {
                auto_reconnect: profile.auto_reconnect,
                initial_max_attempts: INITIAL_CONNECT_ATTEMPTS,
                max_attempts: MAX_ATTEMPTS,
            });
            // Whatever ends the worker (stop, give-up, failure), the socket closes there.
            let client_exit = client.clone();
            transport.set_on_exit(Box::new(move || {
                client_exit.lock().close();
            }));

            destinations.push(Destination {
                client,
                abort,
                id: profile.id,
                name: profile.name.clone(),
                transport: transport.clone(),
                state: dest_state_slot,
                title_pending,
                drop_baseline: AtomicU64::new(0),
            });
            transports.push(transport);
        }

        let session_for_mic = Arc::downgrade(self);
        let on_mic_error = Arc::new(move |reason: String| {
            if let Some(session) = session_for_mic.upgrade() {
                session.fail(gen, reason);
            }
        });

        let mut pipeline = AudioPipeline::new(
            audio_source,
            encoder,
            transports,
            None,
            on_mic_error,
            level_feed,
        );

        if let Err(e) = pipeline.start() {
            pipeline.stop();
            for d in &destinations {
                d.transport.stop();
                d.client.lock().close();
            }
            return Err(e);
        }

        {
            let mut active = self.active.lock();
            *active = Some(Active {
                pipeline,
                destinations,
                started: Instant::now(),
                config: cfg,
            });
        }
        *self.live_since.lock() = None;

        self.set_state(StreamState::Connecting);
        let active = self.active.lock();
        if let Some(a) = active.as_ref() {
            for d in &a.destinations {
                d.transport.start();
            }
        }

        Ok(())
    }

    fn is_current(&self, gen: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == gen
    }

    fn handle_transport_state(self: &Arc<Self>, gen: u64, _ts: TransportState) {
        self.refresh_aggregate(gen);
    }

    /// Terminal failure of session `gen`: surface the error, then release the
    /// mic, encoder and every socket. Teardown runs on its own thread because this is
    /// called from the transport worker or a capture callback, which teardown joins.
    fn fail(self: &Arc<Self>, gen: u64, reason: String) {
        if !self.is_current(gen) {
            return;
        }
        tracing::warn!("stream session failed: {reason}");
        self.set_state(StreamState::Error { reason });
        let me = self.clone();
        std::thread::spawn(move || {
            if let Some(active) = me.take_active(Some(gen)) {
                me.teardown(active);
                let terminal = resolve_teardown_state(&me.current_state.lock(), true);
                me.set_state_if_changed(terminal);
            }
        });
    }

    fn set_state(&self, new_state: StreamState) {
        *self.current_state.lock() = new_state.clone();
        (self.state_callback)(new_state);
    }

    fn set_state_if_changed(&self, new_state: StreamState) {
        let changed = {
            let mut cur = self.current_state.lock();
            if *cur == new_state {
                false
            } else {
                *cur = new_state.clone();
                true
            }
        };
        if changed {
            (self.state_callback)(new_state);
        }
    }

    /// Set the title shown to listeners. Returns `true` when it goes out right
    /// away (live), `false` when it is queued and sent once the stream connects.
    /// This is the USER-initiated push: its server verdict is the one the UI toasts.
    pub fn update_now_playing(&self, title: &str) -> Result<bool, String> {
        let title_trimmed = title.trim();
        if title_trimmed.is_empty() {
            return Err("Title is empty".into());
        }
        // Clients echo the title back sanitized (control chars stripped, capped),
        // so compare against the sanitized form, not the raw input.
        let expected = crate::core::wire_safety::header_value(title_trimmed, usize::MAX);
        let live = self
            .active
            .lock()
            .as_ref()
            .map(|a| {
                a.destinations
                    .iter()
                    .filter(|d| matches!(d.state.lock().as_ref(), Some(TransportState::Live)))
                    .count()
            })
            .unwrap_or(0)
            .max(1);
        *self.pending_verdict.lock() = Some(PendingVerdict {
            title: expected,
            expected: live,
            oks: 0,
            fails: 0,
        });
        // Slow or dead servers must not hold the toast hostage.
        let pv = self.pending_verdict.clone();
        let cb = self.title_ack.lock().clone();
        std::thread::spawn(move || {
            std::thread::sleep(TITLE_VERDICT_DEADLINE);
            if let Some(v) = Self::flush_verdict(&pv) {
                cb(v);
            }
        });
        self.push_title(title_trimmed);
        Ok(self.was_live_for_push())
    }

    /// Count one destination's answer. Returns the aggregate verdict when the
    /// last expected one is in, else `None`.
    fn record_verdict(pending: &Mutex<Option<PendingVerdict>>, ack: &TitleAck) -> Option<TitleAck> {
        let mut p = pending.lock();
        let v = p.as_mut()?;
        if v.title != ack.title || v.oks + v.fails >= v.expected {
            return None; // replay after reconnect, or a late extra: silent
        }
        if ack.ok {
            v.oks += 1;
        } else {
            v.fails += 1;
        }
        if v.oks + v.fails >= v.expected {
            let v = p.take()?;
            Some(TitleAck {
                title: v.title,
                ok: v.fails == 0,
            })
        } else {
            None
        }
    }

    /// Deadline path: report whatever arrived. No answer at all is a failure.
    fn flush_verdict(pending: &Mutex<Option<PendingVerdict>>) -> Option<TitleAck> {
        let v = pending.lock().take()?;
        Some(TitleAck {
            ok: v.fails == 0 && v.oks >= v.expected,
            title: v.title,
        })
    }

    /// Set the title WITHOUT a UI verdict: playlist track announcements and
    /// other automatic pushes reach the server but never toast.
    pub fn announce_now_playing(&self, title: &str) -> Result<bool, String> {
        let title_trimmed = title.trim();
        if title_trimmed.is_empty() {
            return Err("Title is empty".into());
        }
        self.push_title(title_trimmed);
        Ok(self.was_live_for_push())
    }

    fn push_title(&self, title: &str) {
        *self.now_playing.title.lock() = Some(title.to_string());
        // Flag EVERY destination, not just the live ones: a title pushed while
        // one is mid-handshake has no `connect()` replay left (that already ran)
        // and would otherwise be dropped on the floor. `send_fn` only fires once
        // the transport is connected, so the flag simply waits its turn.
        if let Some(a) = self.active.lock().as_ref() {
            for d in &a.destinations {
                d.title_pending.store(true, Ordering::SeqCst);
            }
        }
    }

    fn was_live_for_push(&self) -> bool {
        matches!(self.state(), StreamState::Live { .. })
    }

    pub fn now_playing(&self) -> Option<String> {
        self.now_playing.title.lock().clone()
    }

    /// Record the broadcast to `path` at `quality`. When that matches the
    /// broadcast format, the broadcast's own MP3 frames are saved as-is;
    /// otherwise a second encoder runs on the same audio.
    pub fn arm_recording(&self, path: String, quality: AudioConfig) -> Result<(), String> {
        let active = self.active.lock();
        let Some(a) = active.as_ref() else {
            // Checked before touching the disk so a refused arm leaves no empty file.
            return Err("Start the broadcast before recording it".into());
        };
        // Refuse to clobber an existing recording (same guard as RecordSession).
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("Cannot create recording file {path:?}: {e}"))?;
        let live = a.config;
        let sink: Box<dyn StreamSink> = if quality == live {
            Box::new(Mp3DirectSink::new(file))
        } else {
            let in_channels = if live.mono { 1 } else { 2 };
            match Mp3EncodeSink::new(
                file,
                live.sample_rate_hz,
                in_channels,
                quality.sample_rate_hz,
                quality.bitrate_kbps,
                quality.mono,
            ) {
                Ok(s) => Box::new(s),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
            }
        };
        a.pipeline.arm_record(sink);
        *self.recording_path.lock() = Some(path);
        *self.recording_since.lock() = Some(Instant::now());
        self.is_recording.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn disarm_recording(&self) {
        if let Some(ref a) = *self.active.lock() {
            a.pipeline.disarm_record();
        }
        self.is_recording.store(false, Ordering::SeqCst);
        *self.recording_since.lock() = None;
    }

    /// Take the active session, retiring its generation. With `only_gen`, only
    /// if that generation is still the current one.
    fn take_active(&self, only_gen: Option<u64>) -> Option<Active> {
        let mut guard = self.active.lock();
        if let Some(g) = only_gen {
            if !self.is_current(g) {
                return None;
            }
        }
        let taken = guard.take();
        if taken.is_some() {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        taken
    }

    fn teardown(&self, mut active: Active) {
        self.is_recording.store(false, Ordering::SeqCst);
        *self.recording_since.lock() = None;
        *self.live_since.lock() = None;
        // The session this pending user-verdict belonged to is gone; a later
        // same-text announce from the next session must not false-toast.
        *self.pending_verdict.lock() = None;

        // Capture first: the encoder flush enqueues the trailing frame(s) to
        // every transport while their workers are still draining.
        active.pipeline.disarm_record();
        active.pipeline.stop();
        for d in &active.destinations {
            d.transport.stop();
        }

        // The worker closes the client on exit. If it's mid-handshake or stuck in
        // a write, don't wait on its lock: shut the socket to unblock it. One
        // shared deadline so N wedged servers still stop in ~300 ms.
        let deadline = Instant::now() + TEARDOWN_CLOSE_BUDGET;
        for d in &active.destinations {
            let wait = deadline.saturating_duration_since(Instant::now());
            match d.client.try_lock_for(wait) {
                Some(mut cl) => cl.close(),
                None => d.abort.abort(),
            }
        }
    }

    /// Idempotent stop. `preserve_terminal` keeps an Error state visible.
    pub fn stop_and_shutdown(&self, preserve_terminal: bool) {
        // Retire the generation even when nothing is active, so callbacks that
        // were already in flight can't resurrect state.
        let active = self.take_active(None);
        if let Some(a) = active {
            self.teardown(a);
        }
        let terminal = resolve_teardown_state(&self.current_state.lock(), preserve_terminal);
        self.set_state_if_changed(terminal);
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        if let Some(a) = self.active.lock().take() {
            self.teardown(a);
        }
    }
}

#[cfg(test)]
mod verdict_tests {
    use super::*;

    fn pending(title: &str, expected: usize) -> Mutex<Option<PendingVerdict>> {
        Mutex::new(Some(PendingVerdict {
            title: title.into(),
            expected,
            oks: 0,
            fails: 0,
        }))
    }
    fn ack(title: &str, ok: bool) -> TitleAck {
        TitleAck {
            title: title.into(),
            ok,
        }
    }

    #[test]
    fn one_verdict_after_every_live_server_answers_ok() {
        let p = pending("T", 2);
        assert!(StreamSession::record_verdict(&p, &ack("T", true)).is_none());
        let v = StreamSession::record_verdict(&p, &ack("T", true)).expect("fires on the last");
        assert!(v.ok);
        assert!(p.lock().is_none());
    }

    #[test]
    fn any_refusal_fails_the_verdict() {
        let p = pending("T", 2);
        assert!(StreamSession::record_verdict(&p, &ack("T", false)).is_none());
        let v = StreamSession::record_verdict(&p, &ack("T", true)).unwrap();
        assert!(!v.ok);
    }

    #[test]
    fn replays_and_other_titles_are_ignored() {
        let p = pending("T", 1);
        assert!(StreamSession::record_verdict(&p, &ack("Other", true)).is_none());
        let _ = StreamSession::record_verdict(&p, &ack("T", true)).unwrap();
        // Reconnect replay of the same title after the verdict went out: silent.
        assert!(StreamSession::record_verdict(&p, &ack("T", true)).is_none());
        assert!(p.lock().is_none());
    }

    #[test]
    fn deadline_reports_partial_answers_as_failure() {
        let p = pending("T", 2);
        assert!(StreamSession::record_verdict(&p, &ack("T", true)).is_none());
        let v = StreamSession::flush_verdict(&p).unwrap();
        assert!(!v.ok, "one of two servers never answered");
        assert!(StreamSession::flush_verdict(&p).is_none(), "fires once");
    }
}
