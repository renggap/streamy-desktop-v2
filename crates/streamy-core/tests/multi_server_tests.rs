//! Multi-server broadcast: one encoder, N transports. Each server gets the
//! same audio; one server dying never tears the others down.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use streamy_core::audio::source::SineAudioSource;
use streamy_core::core::audio_config_rules::{BroadcastMode, Codec, DjProtocol};
use streamy_core::core::framing::message;
use streamy_core::core::teardown_state::StreamState;
use streamy_core::session::stream_session::{StreamProfile, StreamSession};

struct Mock {
    port: u16,
    running: Arc<AtomicBool>,
    audio_bytes: Arc<AtomicU64>,
    connects: Arc<AtomicU32>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Ultravox handshake (11 ACKs like the Android client) then counts raw audio
/// bytes. Accepts reconnects so a dropped server can come back.
fn mock_uvox() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let audio_bytes = Arc::new(AtomicU64::new(0));
    let connects = Arc::new(AtomicU32::new(0));
    let (r, b, c) = (running.clone(), audio_bytes.clone(), connects.clone());
    let handle = thread::spawn(move || {
        while r.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    c.fetch_add(1, Ordering::SeqCst);
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                    for (typ, ack) in [
                        (0x009u16, b"ACK:foobar\0".as_slice()),
                        (0x001, b"ACK\0"),
                        (0x040, b"ACK\0"),
                        (0x002, b"ACK\0"),
                        (0x003, b"ACK\0"),
                        (0x100, b"ACK\0"),
                        (0x101, b"ACK\0"),
                        (0x102, b"ACK\0"),
                        (0x103, b"ACK\0"),
                        (0x008, b"ACK\0"),
                        (0x004, b"ACK:Data transfer mode\0"),
                    ] {
                        if !read_msg(&mut s) {
                            break;
                        }
                        let _ = s.write_all(&message(1, typ, ack));
                        let _ = s.flush();
                    }
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0u8; 4096];
                    while r.load(Ordering::SeqCst) {
                        match s.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                b.fetch_add(n as u64, Ordering::SeqCst);
                            }
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut =>
                            {
                                continue
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Mock {
        port,
        running,
        audio_bytes,
        connects,
        handle: Some(handle),
    }
}

fn read_msg(s: &mut TcpStream) -> bool {
    let mut hdr = [0u8; 6];
    if s.read_exact(&mut hdr).is_err() {
        return false;
    }
    let len = ((hdr[4] as usize) << 8) | hdr[5] as usize;
    let mut p = vec![0u8; len + 1]; // payload + trailing byte
    s.read_exact(&mut p).is_ok()
}

fn profile(id: i64, port: u16, bitrate: u32) -> StreamProfile {
    StreamProfile {
        id,
        name: format!("Server {id}"),
        host: "127.0.0.1".into(),
        port,
        password: "x".into(),
        codec: Codec::MP3,
        bitrate_kbps: bitrate,
        sample_rate_hz: 44_100,
        mono: true,
        mode: BroadcastMode::SOURCE,
        dj_protocol: DjProtocol::ULTRAVOX,
        auto_reconnect: false,
        ..Default::default()
    }
}

async fn wait_for<F: Fn() -> bool>(f: F, secs: u64) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

#[tokio::test]
async fn two_servers_receive_the_same_audio_and_survive_one_dying() {
    let a = mock_uvox();
    let b = mock_uvox();
    let session = StreamSession::new(Arc::new(|_| {}));

    let audio = Box::new(SineAudioSource::new(44_100, true, 1024));
    session
        .start(
            vec![profile(1, a.port, 128), profile(2, b.port, 128)],
            audio,
            None,
        )
        .expect("start");

    // Both servers go live and both keep receiving audio. (The aggregate goes
    // Live as soon as ONE server is up, so wait on the per-server states.)
    assert!(
        wait_for(
            || session
                .stats()
                .servers
                .iter()
                .all(|s| matches!(s.state, StreamState::Live { .. })),
            8
        )
        .await,
        "both servers never went live: {:?}",
        session.stats().servers
    );
    assert!(
        wait_for(|| a.audio_bytes.load(Ordering::SeqCst) > 0, 3).await,
        "server A got no audio"
    );
    assert!(
        wait_for(|| b.audio_bytes.load(Ordering::SeqCst) > 0, 3).await,
        "server B got no audio"
    );
    let a0 = a.audio_bytes.load(Ordering::SeqCst);
    let b0 = b.audio_bytes.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(a.audio_bytes.load(Ordering::SeqCst) > a0);
    assert!(b.audio_bytes.load(Ordering::SeqCst) > b0);

    let stats = session.stats();
    assert_eq!(stats.servers.len(), 2);
    assert!(stats
        .servers
        .iter()
        .all(|s| matches!(s.state, StreamState::Live { .. })));
    assert!(stats.servers.iter().all(|s| s.bytes_sent > 0));
    assert_eq!(
        stats.bytes_sent,
        stats.servers.iter().map(|s| s.bytes_sent).sum::<u64>()
    );

    // Kill server A: its destination fails, B stays live, the broadcast stays up.
    a.running.store(false, Ordering::SeqCst);
    drop(TcpStream::connect(("127.0.0.1", a.port))); // nudge the listener out of accept
    assert!(
        wait_for(
            || matches!(session.stats().servers[0].state, StreamState::Error { .. }),
            8
        )
        .await,
        "server A should report Error after the listener died"
    );
    assert!(
        matches!(session.state(), StreamState::Live { .. }),
        "aggregate must stay Live while B is up: {:?}",
        session.state()
    );
    assert!(session.is_active());
    let b1 = b.audio_bytes.load(Ordering::SeqCst);
    assert!(
        wait_for(|| b.audio_bytes.load(Ordering::SeqCst) > b1, 3).await,
        "B stopped receiving"
    );

    session.stop_and_shutdown(false);
    assert!(!session.is_active());
    assert!(matches!(session.state(), StreamState::Idle));
}

#[tokio::test]
async fn mismatched_audio_config_is_refused_before_any_connect() {
    let a = mock_uvox();
    let b = mock_uvox();
    let session = StreamSession::new(Arc::new(|_| {}));
    let audio = Box::new(SineAudioSource::new(44_100, true, 1024));
    let err = session
        .start(
            vec![profile(1, a.port, 128), profile(2, b.port, 64)],
            audio,
            None,
        )
        .expect_err("mixed bitrates must be refused");
    assert!(err.starts_with("audio_config_mismatch"), "{err}");
    assert!(!session.is_active());
    assert_eq!(a.connects.load(Ordering::SeqCst), 0);
    assert_eq!(b.connects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn empty_selection_is_an_error() {
    let session = StreamSession::new(Arc::new(|_| {}));
    let audio = Box::new(SineAudioSource::new(44_100, true, 1024));
    assert_eq!(session.start(vec![], audio, None), Err("no_profile".into()));
}
