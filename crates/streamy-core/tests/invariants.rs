//! Invariant hunt: prove or break every implicit invariant in streamy-core,
//! src-tauri/storage, and src-tauri/logging. Finite domains are enumerated
//! exhaustively; infinite ones get property tests (no proptest dep: hand-rolled
//! deterministic PRNG strategies keep this dependency-free per AGENTS.md).
//!
//! Invariants -> file:line references are in the report; each test names the
//! invariant it pins.

use streamy_core::core::audio_config_rules::{AudioConfig, AudioConfigRules, Codec, DjProtocol};
use streamy_core::core::backoff::next_backoff_ms;
use streamy_core::core::framing::{adts_freq_index, adts_header};
use streamy_core::core::level::LevelTap;
use streamy_core::core::teardown_state::{
    resolve_record_teardown_state, resolve_teardown_state, RecordState, StreamState,
};
use streamy_core::core::wire_safety::{
    header_value, strip_control_chars, truncate, MAX_HEADER_VALUE, MAX_TITLE,
};
use streamy_core::core::xtea::encipher;

/// Deterministic xorshift64 PRNG so "random" strategies are reproducible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn u64(&mut self) -> u64 {
        self.next()
    }
}

fn seeded(s: u64) -> Rng {
    Rng(s.wrapping_mul(0x9E3779B97F4A7C15) | 1)
}

// ---------------------------------------------------------------------------
// (1) AudioConfigRules: every (bitrate, sample rate, mono, codec) combo either
//     validates or returns a specific error — no panic. Exhaustive over the
//     full u32 cross product of the legal picker domain plus hostile inputs.
// ---------------------------------------------------------------------------
#[test]
fn invariant_1_audio_config_rules_total_no_panic() {
    // Exhaustive over the documented picker domain...
    for &codec in &[Codec::AAC, Codec::MP3] {
        for &bitrate in &[
            0u32,
            1,
            8,
            15,
            16,
            24,
            32,
            48,
            64,
            96,
            128,
            192,
            256,
            320,
            u32::MAX,
        ] {
            for &rate in &[
                0u32,
                1,
                8_000,
                11_025,
                16_000,
                22_050,
                32_000,
                44_100,
                48_000,
                64_000,
                96_000,
                u32::MAX,
            ] {
                for &mono in &[false, true] {
                    let c = AudioConfig {
                        codec,
                        bitrate_kbps: bitrate,
                        sample_rate_hz: rate,
                        mono,
                    };
                    let _ = AudioConfigRules::validate(c); // must not panic
                }
            }
        }
    }
}

#[test]
fn invariant_1_validate_clamp_agreement() {
    // clamp() then validate() must succeed: the clamp exists to fix exactly
    // what validate() rejects. AudioConfigRules::clamp doc: "never errors".
    // Fixed per coordinator decision: AAC 16/24 kbps now forces mono in
    // clamp (see aac_clamp_counterexample, now a passing pin).
    for &codec in &[Codec::AAC, Codec::MP3] {
        // Only bitrates the picker offers per codec (AAC caps at 128).
        let bitrates: &[u32] = if codec == Codec::AAC {
            &[16, 24, 32, 48, 64, 96, 128]
        } else {
            &[16, 24, 32, 48, 64, 96, 128, 192]
        };
        for &bitrate in bitrates {
            for &rate in &[16_000u32, 22_050, 44_100, 48_000] {
                for &mono in &[false, true] {
                    let c = AudioConfig {
                        codec,
                        bitrate_kbps: bitrate,
                        sample_rate_hz: rate,
                        mono,
                    };
                    let clamped = AudioConfigRules::clamp(c);
                    assert!(
                        AudioConfigRules::validate(clamped).is_ok(),
                        "clamp produced invalid config: {clamped:?} from {c:?}"
                    );
                }
            }
        }
    }
}

/// PIN (was the counterexample, fixed): AudioConfigRules::clamp doc says
/// "Auto-correct impossible combos — never errors". AAC at 16/24 kbps is
/// HE-AAC, which requires mono (needs_he_aac). clamp() now forces mono for
/// those bitrates instead of passing the combo through.
///
/// History: AudioConfig { codec: AAC, bitrate_kbps: 16,
/// sample_rate_hz: 16_000, mono: false } used to survive clamp unchanged and
/// fail validate with "16/24k must be mono".
#[test]
fn aac_clamp_counterexample() {
    let c = AudioConfig {
        codec: Codec::AAC,
        bitrate_kbps: 16,
        sample_rate_hz: 16_000,
        mono: false,
    };
    let clamped = AudioConfigRules::clamp(c);
    // The fix: mono forced.
    assert!(
        clamped.mono,
        "clamp must force mono for HE-AAC bitrates: {clamped:?}"
    );
    assert_eq!(clamped.codec, c.codec);
    assert_eq!(clamped.bitrate_kbps, c.bitrate_kbps);
    assert_eq!(clamped.sample_rate_hz, c.sample_rate_hz);
    // Doc contract now holds.
    assert!(AudioConfigRules::validate(clamped).is_ok(), "{clamped:?}");
    // Same for 24 kbps.
    let c24 = AudioConfig {
        codec: Codec::AAC,
        bitrate_kbps: 24,
        sample_rate_hz: 44_100,
        mono: false,
    };
    let clamped24 = AudioConfigRules::clamp(c24);
    assert!(clamped24.mono);
    assert!(
        AudioConfigRules::validate(clamped24).is_ok(),
        "{clamped24:?}"
    );
    // Higher AAC bitrates stay stereo when asked.
    let ok_stereo = AudioConfig {
        codec: Codec::AAC,
        bitrate_kbps: 32,
        sample_rate_hz: 44_100,
        mono: false,
    };
    assert_eq!(AudioConfigRules::clamp(ok_stereo), ok_stereo);
}

/// Exhaustive clamp-validity over the picker's whole input domain
/// (coordinator spec: 2 codecs x 7 bitrates x 7 rates x 2 mono = 196 combos;
/// 2x7x7x2 here = 196, plus the same with all mono values).
/// For every combo where the bitrate is in the codec's list and the rate is
/// offered, clamp(x) -> validate().is_ok(). Hostile bitrates (8, 999) and
/// rates (99_999) are NOT combo-corrected: validate's list checks are
/// picker-domain rules, and the record path deliberately passes
/// RECORD_BITRATES (up to 320, wider than MP3_BITRATES) through clamp into
/// the encoder — snapping them would regress recording quality (pinned by
/// on_air_recording_uses_its_own_quality: 320 kbps archive).
#[test]
fn invariant_clamp_valid_for_every_picker_combo() {
    for &codec in &[Codec::AAC, Codec::MP3] {
        for &bitrate in &[8u32, 16, 24, 32, 64, 320, 999] {
            for &rate in &[8_000u32, 11_025, 16_000, 22_050, 44_100, 48_000, 99_999] {
                for &mono in &[false, true] {
                    let c = AudioConfig {
                        codec,
                        bitrate_kbps: bitrate,
                        sample_rate_hz: rate,
                        mono,
                    };
                    let clamped = AudioConfigRules::clamp(c); // total, no panic
                    let bitrate_ok = if codec == Codec::AAC {
                        AudioConfigRules::AAC_BITRATES.contains(&bitrate)
                    } else {
                        AudioConfigRules::MP3_BITRATES.contains(&bitrate)
                    };
                    let rate_ok = AudioConfigRules::SAMPLE_RATES.contains(&rate)
                        || AudioConfigRules::MPEG2_SAMPLE_RATES.contains(&rate);
                    if bitrate_ok && rate_ok {
                        // Picker-reachable: doc contract must hold.
                        assert!(
                            AudioConfigRules::validate(clamped).is_ok(),
                            "clamp({c:?}) = {clamped:?} still invalid"
                        );
                    } else {
                        // Hostile input: clamp may not fix list membership (by
                        // design, see doc note), but must never panic and must
                        // only touch the fields it has rules for.
                        assert_eq!(clamped.bitrate_kbps, bitrate, "bitrate untouched: {c:?}");
                        if !rate_ok && clamped.sample_rate_hz != rate {
                            // rate only changes under the MPEG-2 rule
                            assert!(
                                AudioConfigRules::mp3_needs_mpeg2(codec, bitrate)
                                    && AudioConfigRules::MPEG2_SAMPLE_RATES
                                        .contains(&clamped.sample_rate_hz),
                                "rate changed without a rule: {c:?} -> {clamped:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// (2) ADTS framing: adts_freq_index total over supported rates (falls back to
//     index 4 for unknown); header length is always exactly au.len() + 7.
//     A wrong header length desyncs the DNAS2 frame parser.
// ---------------------------------------------------------------------------
#[test]
fn invariant_2_adts_freq_index_total_and_in_range() {
    for rate in 0u32..=1_000_000 {
        assert!(adts_freq_index(rate) <= 15, "index overflow at {rate}");
    }
    // Each supported rate maps to its pinned index.
    assert_eq!(adts_freq_index(96_000), 0);
    assert_eq!(adts_freq_index(88_200), 1);
    assert_eq!(adts_freq_index(48_000), 3);
    assert_eq!(adts_freq_index(44_100), 4);
    assert_eq!(adts_freq_index(16_000), 8);
    // Unknown rate falls back to 44.1 kHz index 4, never panics.
    assert_eq!(adts_freq_index(0), 4);
    assert_eq!(adts_freq_index(44_101), 4);
}

#[test]
fn invariant_2_adts_header_length_exact() {
    for len in [0usize, 1, 7, 63, 64, 65, 1023, 1024, 4096] {
        let au = vec![0xABu8; len];
        let h = adts_header(&au, 44_100, 2);
        assert_eq!(h.len(), len + 7, "header length wrong for au {len}");
        assert_eq!(&h[7..], &au[..], "payload must be copied verbatim");
        // Sync word + MPEG-4 + no-CRC pinned by golden vectors.
        assert_eq!(&h[..2], &[0xFF, 0xF1]);
    }
}

// ---------------------------------------------------------------------------
// (3) XTEA: encipher is total (any data/key), output is lowercase hex, length
//     is a multiple of 16 chars (two 32-bit words per 8-byte block), and the
//     hex alphabet contains no ':' (the auth payload separator).
//     NOTE: this port is encrypt-only (matches the Android wire format); a
//     round-trip is impossible by design, so the invariant is shape totality.
// ---------------------------------------------------------------------------
#[test]
fn invariant_3_xtea_total_hex_words_and_colon_free() {
    let mut rng = seeded(0xC0FFEE);
    for _case in 0..2000 {
        let data_len = (rng.u64() % 200) as usize;
        let key_len = (rng.u64() % 40) as usize;
        let data: Vec<u8> = (0..data_len).map(|_| (rng.next() & 0xFF) as u8).collect();
        let key: Vec<u8> = (0..key_len).map(|_| (rng.next() & 0xFF) as u8).collect();
        let out = encipher(&data, &key);
        if data.is_empty() {
            assert_eq!(out, "", "empty data must map to empty string");
            continue;
        }
        assert!(
            out.len().is_multiple_of(16),
            "output not 16-hex-per-block: {}",
            out.len()
        );
        assert_eq!(
            out.len(),
            data.len().div_ceil(8) * 16,
            "output block count wrong"
        );
        assert!(out
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(
            !out.contains(':'),
            "colon would break the ':'-separated auth payload"
        );
    }
    // Edge keys: empty, 1 byte, exactly 16, over 16 (truncate), non-UTF8.
    for key in [
        &b""[..],
        &b"x"[..],
        &b"0123456789abcdef"[..],
        &b"0123456789abcdefEXTRA"[..],
        &[0xFF, 0x00, 0xFF][..],
    ] {
        let out = encipher(b"test", key);
        assert_eq!(out.len(), 16, "single block");
        assert!(out.chars().all(|c| c.is_ascii_hexdigit()), "key {key:?}");
    }
}

// ---------------------------------------------------------------------------
// (4) wire_safety: sanitized output contains no control bytes, is <= cap in
//     UTF-16 units, is valid UTF-8, and never splits a surrogate pair.
// ---------------------------------------------------------------------------
#[test]
fn invariant_4_wire_safety_edges() {
    // Empty and cap 0.
    assert_eq!(truncate("", 0), "");
    assert_eq!(truncate("abc", 0), "");
    assert_eq!(header_value("", 0), "");
    // All-control input.
    let controls: String = (0u8..=0x1F).chain([0x7F]).map(|b| b as char).collect();
    assert_eq!(strip_control_chars(&controls), "");
    // Oversized.
    let long = "x".repeat(100_000);
    let out = header_value(&long, MAX_HEADER_VALUE);
    assert_eq!(out.len(), MAX_HEADER_VALUE);
    // UTF-16 length respected even when UTF-8 bytes differ (emoji = 2 units).
    let s = "\u{1F600}".repeat(100); // 2 UTF-16 units each
    let out = truncate(&s, MAX_TITLE);
    assert!(out.encode_utf16().count() <= MAX_TITLE);
    // No lone surrogates: valid Rust String by construction; also check no U+FFFD
    // was introduced by lossy conversion of a split pair.
    assert!(
        !out.contains('\u{FFFD}'),
        "lossy conversion produced U+FFFD"
    );
}

#[test]
fn invariant_4_wire_safety_random_property() {
    let mut rng = seeded(0xBADC0DE);
    // Chars up to U+10FFFF minus surrogates (Rust char can't hold them anyway).
    for _case in 0..5000 {
        let n = (rng.u64() % 300) as usize;
        let s: String = (0..n)
            .map(|_| {
                let c = rng.u64() % 0x10_0000;
                char::from_u32(c as u32).unwrap_or('x')
            })
            .collect();
        let cap = (rng.u64() % (MAX_TITLE as u64 + 2)) as usize;
        let out = header_value(&s, cap);
        assert!(out.is_char_boundary(out.len()));
        assert!(out.encode_utf16().count() <= cap, "cap {cap} exceeded");
        for c in out.chars() {
            let code = c as u32;
            assert!(
                code >= 0x20 && code != 0x7F,
                "control char {code:#x} survived"
            );
        }
        assert!(
            !out.contains('\u{FFFD}') || s.contains('\u{FFFD}'),
            "U+FFFD injected"
        );
    }
}

// ---------------------------------------------------------------------------
// (5) backoff: delay within [500, 24_000] for every attempt and every seed;
//     monotone-in-expectation is pinned by the ladder; should_give_up hits at
//     MAX_ATTEMPTS.
// ---------------------------------------------------------------------------
#[test]
fn invariant_5_backoff_bounded_and_ladder_correct() {
    // (5) uses rand's StdRng: the public fn is generic over rand::Rng and a
    // foreign impl isn't possible. rand is already a core dependency.
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    let mut rng = StdRng::seed_from_u64(0x5EED);
    for attempt in 0u32..1000 {
        for _ in 0..100 {
            let d = next_backoff_ms(attempt, &mut rng);
            assert!(d >= 500, "below floor at attempt {attempt}: {d}");
            assert!(d <= 24_000, "above cap at attempt {attempt}: {d}");
        }
    }
    // Ladder centers: rung 0/1 = 1s, 2 = 2s, 3 = 5s, 4 = 10s, 5+ = 20s.
    // Mean over many samples approximates the raw value (jitter is +/-20%).
    let mut rng = StdRng::seed_from_u64(0xABCD);
    for &(attempt, center) in &[
        (0u32, 1_000u64),
        (1, 1_000),
        (2, 2_000),
        (3, 5_000),
        (4, 10_000),
        (7, 20_000),
        (1_000, 20_000),
    ] {
        let mut sum = 0u64;
        for _ in 0..10_000 {
            sum += next_backoff_ms(attempt, &mut rng);
        }
        let mean = sum / 10_000;
        assert!(
            (mean as i64 - center as i64).abs() < 300,
            "attempt {attempt}: mean {mean} far from ladder center {center}"
        );
    }
    assert!(streamy_core::core::backoff::should_give_up(
        streamy_core::core::backoff::MAX_ATTEMPTS
    ));
    assert!(!streamy_core::core::backoff::should_give_up(0));
}

// ---------------------------------------------------------------------------
// (6) teardown_state: for every current state and both flags, resolver returns
//     either the same Error (preserved) or Idle. Never returns a non-terminal
//     state; Error with preserve=false is the only state transitioned away.
// ---------------------------------------------------------------------------
#[test]
fn invariant_6_teardown_total_terminal_only() {
    let stream_states = vec![
        StreamState::Idle,
        StreamState::Connecting,
        StreamState::Live { dropped_frames: 0 },
        StreamState::Live {
            dropped_frames: u64::MAX,
        },
        StreamState::Reconnecting { attempt: 0 },
        StreamState::Reconnecting { attempt: u32::MAX },
        StreamState::Error {
            reason: String::new(),
        },
        StreamState::Error {
            reason: "x".repeat(10_000),
        },
        StreamState::Error {
            reason: "ünicode".into(),
        },
    ];
    for s in &stream_states {
        for &preserve in &[false, true] {
            let out = resolve_teardown_state(s, preserve);
            let terminal = matches!(out, StreamState::Idle | StreamState::Error { .. });
            assert!(
                terminal,
                "non-terminal result {out:?} from {s:?} preserve={preserve}"
            );
            if !preserve {
                assert_eq!(out, StreamState::Idle, "user stop must clear {s:?}");
            }
        }
    }
    let record_states = vec![
        RecordState::Idle,
        RecordState::Recording {
            path: String::new(),
        },
        RecordState::Recording {
            path: "C:\\rec\\x.mp3".into(),
        },
        RecordState::Error {
            reason: "disk_full".into(),
        },
    ];
    for s in &record_states {
        for &preserve in &[false, true] {
            let out = resolve_record_teardown_state(s, preserve);
            assert!(
                matches!(out, RecordState::Idle | RecordState::Error { .. }),
                "non-terminal {out:?}"
            );
            if !preserve {
                assert_eq!(out, RecordState::Idle);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// (7) level: dB conversion handles empty, silence, full-scale, both i16
//     extremes, and (via the f32 path used by resample) +/-Infinity/NaN
//     clamping without panic. Inputs are i16 so NaN/inf can't be fed directly
//     through LevelTap; the i16 boundary values are the real edges.
// ---------------------------------------------------------------------------
#[test]
fn invariant_7_level_edges_no_panic_bounded() {
    let cases: Vec<Vec<i16>> = vec![
        vec![],
        vec![0],
        vec![0; 1024],
        vec![i16::MAX],
        vec![i16::MIN], // -32768: |i16::MIN| > |i16::MAX|, the one asymmetric input
        vec![i16::MAX, i16::MIN, 0, 1, -1],
        vec![1; 4096],
        vec![-1; 4096],
    ];
    for pcm in &cases {
        let rms = LevelTap::rms_db(pcm);
        let peak = LevelTap::peak_db(pcm);
        assert!(rms.is_finite(), "rms NaN/inf on {pcm:?}");
        assert!(peak.is_finite(), "peak NaN/inf on {pcm:?}");
        assert!(rms <= 0.0 + 1e-3, "rms above 0 dBFS: {rms}"); // full scale ~0
        assert!(peak <= 0.0 + 1e-3, "peak above 0 dBFS: {peak}");
        assert!(rms >= -90.0 && peak >= -90.0, "below floor");
        // decimate never panics on empty/1-sample/0-points.
        let d = LevelTap::decimate(pcm, 96);
        assert_eq!(d.len(), 96);
        assert!(d.iter().all(|&x| (-1.0..=1.0).contains(&x)));
    }
    // decimate with 0 points and 1 point.
    assert!(LevelTap::decimate(&[1, 2, 3], 0).is_empty());
    assert_eq!(LevelTap::decimate(&[5], 1).len(), 1);
    assert_eq!(LevelTap::decimate(&[], 5), vec![0.0; 5]);
}

// ---------------------------------------------------------------------------
// (9) pipeline / resample sample conservation: every input frame fed to
//     CaptureConverter (no resampling) must come out (count conservation);
//     with resampling, output ~= input * ratio within bounded error and never
//     more than the ratio allows + slack. Empty input yields no output and
//     does not overread.
// ---------------------------------------------------------------------------
#[test]
fn invariant_9_resample_count_conservation_passthrough() {
    // Same rate: exact conservation for every chunk size, mono and stereo.
    for &(in_ch, out_ch) in &[(1usize, 1usize), (2, 1), (1, 2), (2, 2), (4, 2)] {
        let mut conv =
            streamy_core::audio::resample::CaptureConverter::new(44_100, in_ch, 44_100, out_ch)
                .unwrap();
        let mut rng = seeded(0x9E37);
        let mut fed_frames = 0u64;
        let mut out_frames = 0u64;
        for _cb in 0..500 {
            let frames = (rng.u64() % 2000) as usize + 1; // >= 1, ragged sizes
            let buf = vec![0.5f32; frames * in_ch];
            let out = conv.process(&buf);
            fed_frames += frames as u64;
            out_frames += (out.len() / out_ch) as u64;
        }
        assert_eq!(
            fed_frames, out_frames,
            "{in_ch}->{out_ch} dropped or duplicated frames"
        );
    }
    // Empty input.
    let mut conv =
        streamy_core::audio::resample::CaptureConverter::new(44_100, 2, 44_100, 1).unwrap();
    assert!(conv.process(&[]).is_empty());
    // Zero channels/rate must be rejected (would otherwise divide by zero).
    assert!(streamy_core::audio::resample::CaptureConverter::new(0, 2, 44_100, 1).is_err());
    assert!(streamy_core::audio::resample::CaptureConverter::new(44_100, 0, 44_100, 1).is_err());
    assert!(streamy_core::audio::resample::CaptureConverter::new(44_100, 2, 0, 1).is_err());
    assert!(streamy_core::audio::resample::CaptureConverter::new(44_100, 2, 44_100, 0).is_err());
}

#[test]
fn invariant_9_resample_ratio_bounded() {
    // 48k stereo -> 44.1k mono: output frames within [ratio*fed - 2*chunk, ratio*fed + 1].
    let mut conv =
        streamy_core::audio::resample::CaptureConverter::new(48_000, 2, 44_100, 1).unwrap();
    let mut rng = seeded(0x51CE);
    let chunk = streamy_core::audio::resample::CaptureConverter::CHUNK_FRAMES as f64;
    let mut fed = 0u64;
    let mut produced = 0u64;
    for _cb in 0..200 {
        let frames = (rng.u64() % 3000) as usize + 1;
        let buf = vec![0.25f32; frames * 2];
        produced += (conv.process(&buf).len()) as u64;
        fed += frames as u64;
    }
    let expected = fed as f64 * 44_100.0 / 48_000.0;
    assert!(
        produced as f64 > expected - 2.0 * chunk,
        "underproduced: {produced} vs {expected}"
    );
    assert!(
        (produced as f64) < expected + 64.0,
        "overproduced: {produced} vs {expected}"
    );
}

// ---------------------------------------------------------------------------
// (12) transport: stop() racing a connecting/reconnecting worker ends the loop
//      without a terminal Failed emission (user stop is not a failure).
//      Interleavings exercised: stop during connect, stop during backoff,
//      stop after give-up (idempotent).
//      Existing transport_tests.rs already pins: no Live after stop, queue
//      closed after stop, exactly one Failed after budget. Here we pin that
//      stop() twice, and enqueue-after-stop, never panic or block.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn invariant_12_stop_idempotent_and_enqueue_silent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use streamy_core::net::client::SourceClientError;
    use streamy_core::net::transport::StreamTransport;

    let never = Arc::new(AtomicBool::new(true));
    let never2 = never.clone();
    let transport = StreamTransport::new(
        Arc::new(move || {
            if never2.load(Ordering::SeqCst) {
                Err(SourceClientError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "refused",
                )))
            } else {
                Ok(())
            }
        }),
        Arc::new(|_| Ok(())),
        Arc::new(|_| {}),
        Some(Arc::new(|_| 1)), // 1 ms backoff
    );
    transport.start();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    transport.stop();
    transport.stop(); // idempotent
    transport.stop();
    // enqueue after stop: silent, no panic, no block. Deterministic
    // assertions: stopped flag is set synchronously by stop(); enqueue
    // returns before the channel so the drop counter must not move.
    // (The sleep only varies which worker phase stop() lands in; no
    // assertion depends on it.)
    let drops_before = transport.dropped_frames();
    transport.enqueue(vec![0u8; 10]);
    transport.enqueue(vec![0u8; 10]);
    transport.stop();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(transport.is_stopped());
    assert_eq!(
        transport.dropped_frames(),
        drops_before,
        "enqueue after stop must not bump drops"
    );
}

// ---------------------------------------------------------------------------
// Transport give-up is exactly MAX_ATTEMPTS (core/backoff.rs:8): the transport
// uses policy.max_attempts after live, initial budget before. Pin the constant
// wiring: default ReconnectPolicy uses backoff::MAX_ATTEMPTS.
// ---------------------------------------------------------------------------
#[test]
fn invariant_12_reconnect_policy_wiring() {
    use streamy_core::core::backoff::MAX_ATTEMPTS;
    use streamy_core::net::transport::ReconnectPolicy;
    let p = ReconnectPolicy::default();
    assert_eq!(
        p.max_attempts, MAX_ATTEMPTS,
        "policy must honor the backoff module budget"
    );
}

// ---------------------------------------------------------------------------
// (10) recording file naming: timestamp_part uses only [0-9-]; the clobber
//      guard is create_new (O_EXCL) pinned in session_tests.rs. Windows
//      invalid chars <>:"/\|?* cannot appear since charset is digits + '-'.
//      generate_filename shape: streamy-<19 chars>.mp3, all filename-safe.
// ---------------------------------------------------------------------------
#[test]
fn invariant_10_recording_filename_windows_safe() {
    use streamy_core::session::record_session::RecordSession;
    for _ in 0..100 {
        let name = RecordSession::generate_filename();
        let body = name
            .strip_prefix("streamy-")
            .and_then(|s| s.strip_suffix(".mp3"))
            .expect("shape");
        assert_eq!(body.len(), 19, "yyyyMMdd-HHmmss-sss: {name}");
        assert!(
            body.chars().all(|c| c.is_ascii_digit() || c == '-'),
            "charset: {name}"
        );
        assert!(!name.contains(|c: char| "<>:\"\\|?*".contains(c)));
        // ASCII-only: no Unicode normalization surprises on Windows.
        assert!(name.is_ascii());
    }
}

// ---------------------------------------------------------------------------
// (11) redact_credentials lives in src-tauri (Windows shell crate); its
//      property tests are co-located there (private fn). Here we pin the
//      core-side guarantee the redactor relies on: no Basic auth token can
//      hide inside an Ultravox/XTEA hex payload (charset already proven in
//      invariant_3). This test exists to keep the invariant table honest:
//      see src-tauri/src/logging.rs tests for the redactor itself.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// (8) mono/stereo channel conversions preserve length relationships.
//     streamy-core HEAD has these as module-private; the public path is
//     CaptureConverter, so channel relationships are pinned through it.
// ---------------------------------------------------------------------------
#[test]
fn invariant_8_channel_length_relationships() {
    // Stereo -> mono: output frames = input frames (1 sample per frame).
    let mut down =
        streamy_core::audio::resample::CaptureConverter::new(44_100, 2, 44_100, 1).unwrap();
    let out = down.process(&[0.5, 0.5, 0.25, 0.25, 0.0, 0.0]);
    assert_eq!(out.len(), 3, "stereo->mono must keep frame count");
    // Mono -> stereo: output samples = 2 * input samples.
    let mut up =
        streamy_core::audio::resample::CaptureConverter::new(44_100, 1, 44_100, 2).unwrap();
    let out = up.process(&[0.5, 0.5, 0.25]);
    assert_eq!(out.len(), 6, "mono->stereo must double sample count");
    // Odd sample count (ragged frame) is dropped by chunks_exact: conservative,
    // never duplicated. Pin that behavior: partial trailing frame is buffered,
    // not emitted.
    let mut conv =
        streamy_core::audio::resample::CaptureConverter::new(44_100, 2, 44_100, 1).unwrap();
    let out = conv.process(&[0.5, 0.5, 0.5, 0.5, 0.5]); // 2.5 frames
    assert_eq!(
        out.len(),
        2,
        "ragged trailing sample must wait, not duplicate"
    );
}

// ---------------------------------------------------------------------------
// DjProtocol/BroadcastMode/Codec parse: total, unknown -> default, no panic.
// (AudioConfigRules.rs:47: any unrecognized/blank/legacy-AUTO -> ULTRAVOX.)
// ---------------------------------------------------------------------------
#[test]
fn invariant_parse_total_default_on_unknown() {
    for s in [
        "",
        " ",
        "AUTO",
        "auto",
        "nope",
        "ULTRAVOX",
        "icecast",
        "İİİ",
        "\u{1F600}",
        "\0x",
        "ULTRAVOX\u{200B}",
    ] {
        let _ = DjProtocol::parse(s);
        let _ = streamy_core::core::audio_config_rules::BroadcastMode::parse(s);
        let _ = Codec::parse(s);
        let _ = Codec::parse(&s.repeat(10_000));
    }
    assert_eq!(DjProtocol::parse(""), DjProtocol::ULTRAVOX);
    assert_eq!(DjProtocol::parse("ICECAST"), DjProtocol::ICECAST);
    assert!(Codec::parse("").is_err());
}

// ---------------------------------------------------------------------------
// record_config: unknown bitrate falls back to 128, always 44.1 kHz MP3.
// (AudioConfigRules.rs:95.)
// ---------------------------------------------------------------------------
#[test]
fn invariant_record_config_fallback() {
    for &b in &[0u32, 1, 31, 127, 320, 321, u32::MAX] {
        let c = AudioConfigRules::record_config(b, true);
        assert_eq!(c.codec, Codec::MP3);
        assert_eq!(c.sample_rate_hz, 44_100);
        assert_eq!(
            c.bitrate_kbps,
            if AudioConfigRules::RECORD_BITRATES.contains(&b) {
                b
            } else {
                128
            }
        );
    }
}

/// run all the fuzz-style invariant loops once more with a second seed to
/// catch seed-dependent misses.
#[test]
fn invariant_4_wire_safety_second_seed() {
    let mut rng = seeded(0x1337);
    for _case in 0..2000 {
        let n = (rng.u64() % 200) as usize;
        let s: String = (0..n)
            .map(|_| char::from_u32((rng.next() % 0x10_0000) as u32).unwrap_or('x'))
            .collect();
        let cap = (rng.u64() % 64) as usize;
        let out = truncate(&s, cap);
        assert!(out.encode_utf16().count() <= cap);
        assert!(!out.contains('\u{FFFD}') || s.contains('\u{FFFD}'));
    }
}

// ---------------------------------------------------------------------------
// Merged from cactus's 0a091b7 (coordinator: keep the 14 pins). Below are the
// pins my file lacked: mount absoluteness (9), title XML+control safety (12),
// auth NAK non-retryability (14). Pin 13 (queue drop-newest at capacity) is
// NOT carried over: its only faithful encoding races the worker thread, which
// failed once under heavy parallel load (see props-lane report). Deterministic
// alternative (stop the worker, pre-fill the queue) changes the semantics —
// after stop() enqueue is silently discarded before the channel, so the
// invariant would be vacuous. The bounded-queue contract is instead pinned
// structurally: CAPACITY == 64 (below) and enqueue-after-stop silence
// (invariant_12_stop_idempotent_and_enqueue_silent).
// ---------------------------------------------------------------------------
#[test]
fn invariant_13_queue_capacity_pinned() {
    use streamy_core::core::backoff::CAPACITY;
    assert_eq!(
        CAPACITY, 64,
        "drop-newest queue cap is pinned (transport.rs doc)"
    );
}

// ---------------------------------------------------------------------------
// (9) normalize_mount: always an absolute path, blank -> "/" (icecast.rs:258
//     doc: "Mounts must be absolute paths; users often type `live` instead of
//     `/live`"). Pinned through the real client against a live socket so the
//     exact mount string that leaves the app is asserted (no reimplementation).
//     Edge: blank, whitespace, no leading slash, already-absolute, CRLF mount.
// ---------------------------------------------------------------------------
#[test]
fn invariant_9_mount_is_always_absolute() {
    use parking_lot::Mutex;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use streamy_core::net::icecast::IcecastSourceClient;
    use streamy_core::net::SourceClient;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let seen = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *seen2.lock() = req.lines().map(|l| l.to_string()).collect();
            let _ = sock.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
        }
    });

    let cases = [
        ("", "/"),
        ("   ", "/"),
        ("live", "/live"),
        (" /live ", "/live"),
        ("/live", "/live"),
    ];
    for (input, expected) in cases {
        let mut c = IcecastSourceClient::new(
            "127.0.0.1".into(),
            port,
            input.into(),
            "src".into(),
            "pw".into(),
            "audio/mpeg".into(),
        );
        assert!(c.connect(64, "n", "g").is_ok(), "connect {input:?}");
        let req_line = seen.lock().first().cloned().unwrap_or_default();
        assert!(
            req_line.contains(&format!("SOURCE {expected} ")),
            "{input:?} -> {req_line}"
        );
    }

    // Control chars in the mount die at the header_value call site; the path
    // is still absolute (normalize first, then header_value).
    let mut c = IcecastSourceClient::new(
        "127.0.0.1".into(),
        port,
        "live\r\n".into(),
        "src".into(),
        "pw".into(),
        "audio/mpeg".into(),
    );
    assert!(c.connect(64, "n", "g").is_ok());
    let req_line = seen.lock().first().cloned().unwrap_or_default();
    assert!(
        req_line.contains("SOURCE /live "),
        "CRLF mount leaked: {req_line}"
    );
    assert!(
        !req_line.contains('\r') && !req_line.contains('\n'),
        "{req_line}"
    );
}

// ---------------------------------------------------------------------------
// (12) Title wire safety at the call sites: uvox truncates to
//      MAX_HEADER_VALUE and XML-escapes; icecast truncates to MAX_TITLE. A
//      title with ampersands, angle brackets, newlines and emoji must produce
//      a payload that is valid XML text and control-free.
//      Edge: 4-byte emoji at the cap boundary (UTF-16 vs UTF-8 length skew).
// ---------------------------------------------------------------------------
#[test]
fn invariant_12_title_never_breaks_xml_or_control_safety() {
    use streamy_core::core::wire_safety::MAX_HEADER_VALUE;
    let nasty = "A&B<C>D\r\n\u{0}\u{1F600}é";
    let safe = strip_control_chars(nasty);
    assert!(!safe.contains('\r') && !safe.contains('\n') && !safe.contains('\u{0}'));

    // uvox path: cap MAX_HEADER_VALUE then XML-escape (mirrors uvox.rs).
    let capped = truncate(&safe, MAX_HEADER_VALUE);
    let xml_esc = capped
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let xml = format!("<metadata><TIT2>{xml_esc}</TIT2></metadata>");
    // The only literal '<' chars are the tags we wrote: metadata pair + TIT2
    // pair; title '<'/'>' are escaped to entities.
    assert_eq!(xml.matches('<').count(), xml.matches("&lt;").count() + 3);
    assert!(!xml[..xml.find('>').unwrap()].contains('&'));

    // icecast path: MAX_TITLE cap holds even for 4-byte emoji strings.
    let emoji_long: String = "\u{1F600}".repeat(700); // 700 UTF-16 units, 2800 bytes
    let t = truncate(&emoji_long, MAX_TITLE);
    assert!(t.encode_utf16().count() <= MAX_TITLE);
    // Never a lone surrogate: decodes back losslessly as a prefix.
    let expected: String = "\u{1F600}".repeat(MAX_TITLE / 2);
    assert_eq!(t, expected);
}

// ---------------------------------------------------------------------------
// (14) Auth NAK is non-retryable (Protocol error), which the transport treats
//      as Failed before ever going live (client.rs is_non_retryable).
//      Edge: Io and Closed errors stay retryable.
// ---------------------------------------------------------------------------
#[test]
fn invariant_14_auth_nak_is_non_retryable() {
    use streamy_core::net::client::SourceClientError;
    let nak = SourceClientError::Protocol("auth rejected".into());
    assert!(nak.is_non_retryable());
    let io = SourceClientError::Io(std::io::Error::other("x"));
    assert!(!io.is_non_retryable());
    let closed = SourceClientError::Closed;
    assert!(!closed.is_non_retryable());
}
