//! Multi-server broadcast: one encoder, N transports. Each server gets the
//! same audio; one server dying never tears the others down.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
    /// Payloads of every in-stream metadata message (class 3 / 0x902) seen.
    titles: Arc<Mutex<Vec<String>>>,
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
    mock_uvox_gated(None)
}

/// Same, but `gate` (when set) holds every connection BEFORE the handshake until
/// the flag is true: a destination stuck mid-connect.
fn mock_uvox_gated(gate: Option<Arc<AtomicBool>>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let audio_bytes = Arc::new(AtomicU64::new(0));
    let connects = Arc::new(AtomicU32::new(0));
    let titles = Arc::new(Mutex::new(Vec::new()));
    let (r, b, c, t) = (
        running.clone(),
        audio_bytes.clone(),
        connects.clone(),
        titles.clone(),
    );
    let handle = thread::spawn(move || {
        while r.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    c.fetch_add(1, Ordering::SeqCst);
                    let _ = s.set_nonblocking(false);
                    if let Some(g) = gate.as_ref() {
                        while !g.load(Ordering::SeqCst) && r.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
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
                    // Everything after the handshake is `5A 00 ct_ct len len payload 00`
                    // framing: audio chunks and 0x902 metadata alike. Frame it so
                    // titles can be attributed to THIS server.
                    let mut acc: Vec<u8> = Vec::new();
                    let mut buf = [0u8; 4096];
                    'stream: while r.load(Ordering::SeqCst) {
                        match s.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                b.fetch_add(n as u64, Ordering::SeqCst);
                                acc.extend_from_slice(&buf[..n]);
                                while acc.len() >= 7 && acc[0] == 0x5A {
                                    let len = ((acc[4] as usize) << 8) | acc[5] as usize;
                                    if acc.len() < 7 + len {
                                        break;
                                    }
                                    let ct = ((acc[2] as u16) << 8) | acc[3] as u16;
                                    let (cls, typ) = (ct >> 12, ct & 0xFFF);
                                    if cls == 3 && typ == 0x902 {
                                        let body = &acc[9..6 + len]; // skip MetadataID/Span/Index
                                        t.lock()
                                            .unwrap()
                                            .push(String::from_utf8_lossy(body).to_string());
                                    }
                                    acc.drain(..7 + len);
                                }
                            }
                            Err(ref e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut =>
                            {
                                continue
                            }
                            Err(_) => break 'stream,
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
        titles,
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
async fn title_push_reaches_every_live_server() {
    let a = mock_uvox();
    let b = mock_uvox();
    let acks = Arc::new(Mutex::new(Vec::<streamy_core::net::TitleAck>::new()));
    let acks2 = acks.clone();
    let session = StreamSession::new(Arc::new(|_| {}));
    session.set_title_ack_callback(Arc::new(move |v| acks2.lock().unwrap().push(v)));

    let audio = Box::new(SineAudioSource::new(44_100, true, 1024));
    session
        .start(
            vec![profile(1, a.port, 128), profile(2, b.port, 128)],
            audio,
            None,
        )
        .expect("start");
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

    assert!(session.update_now_playing("Track One").expect("push"));
    assert!(
        wait_for(
            || {
                let ta = a.titles.lock().unwrap();
                let tb = b.titles.lock().unwrap();
                ta.iter().any(|t| t.contains("Track One"))
                    && tb.iter().any(|t| t.contains("Track One"))
            },
            5
        )
        .await,
        "title did not reach both servers: A={:?} B={:?}",
        a.titles.lock().unwrap(),
        b.titles.lock().unwrap()
    );
    // ONE aggregated verdict for the UI, `ok` only because BOTH servers took it.
    assert!(
        wait_for(|| acks.lock().unwrap().len() == 1, 3).await,
        "expected exactly one verdict, got {:?}",
        acks.lock().unwrap()
    );
    let first = acks.lock().unwrap()[0].clone();
    assert_eq!(first.title, "Track One");
    assert!(first.ok, "both servers took the title: {first:?}");

    // A second push must also land on both, not just the first to ack.
    assert!(session.update_now_playing("Track Two").expect("push 2"));
    assert!(
        wait_for(
            || {
                let ta = a.titles.lock().unwrap();
                let tb = b.titles.lock().unwrap();
                ta.iter().any(|t| t.contains("Track Two"))
                    && tb.iter().any(|t| t.contains("Track Two"))
            },
            5
        )
        .await,
        "second title did not reach both servers: A={:?} B={:?}",
        a.titles.lock().unwrap(),
        b.titles.lock().unwrap()
    );
    assert!(
        wait_for(|| acks.lock().unwrap().len() == 2, 3).await,
        "expected a second verdict, got {:?}",
        acks.lock().unwrap()
    );
    assert!(acks.lock().unwrap()[1].ok);

    session.stop_and_shutdown(false);
}

#[tokio::test]
async fn title_pushed_while_a_server_is_still_connecting_reaches_it_too() {
    // Push while a destination is still mid-handshake: the flag must survive
    // until it goes Live. (Narrower window: push after connect() returned but
    // before Live is covered by v1_client_tests::..._reports_verdict.)
    let a = mock_uvox();
    let gate = Arc::new(AtomicBool::new(false));
    let b = mock_uvox_gated(Some(gate.clone()));
    let session = StreamSession::new(Arc::new(|_| {}));

    let audio = Box::new(SineAudioSource::new(44_100, true, 1024));
    session
        .start(
            vec![profile(1, a.port, 128), profile(2, b.port, 128)],
            audio,
            None,
        )
        .expect("start");
    assert!(
        wait_for(
            || matches!(session.stats().servers[0].state, StreamState::Live { .. }),
            8
        )
        .await,
        "A never went live"
    );
    assert!(
        wait_for(|| b.connects.load(Ordering::SeqCst) == 1, 5).await,
        "B never saw the connection"
    );
    assert!(
        !matches!(session.stats().servers[1].state, StreamState::Live { .. }),
        "B must still be mid-handshake: {:?}",
        session.stats().servers[1].state
    );

    session.update_now_playing("Mid Handshake").expect("push");
    gate.store(true, Ordering::SeqCst);

    assert!(
        wait_for(
            || b.titles
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.contains("Mid Handshake")),
            8
        )
        .await,
        "B never got the title pushed during its handshake: A={:?} B={:?}",
        a.titles.lock().unwrap(),
        b.titles.lock().unwrap()
    );
    assert!(
        a.titles
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("Mid Handshake")),
        "A lost it too: {:?}",
        a.titles.lock().unwrap()
    );

    session.stop_and_shutdown(false);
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
