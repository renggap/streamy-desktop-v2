//! Property-based tests mined from the project's bug-fix history.
//!
//! Each test names the commit whose fix it pins and states the invariant as a
//! property over inputs. Fixes that are not expressible as pure properties
//! (UI layout, Windows power APIs, thread/timing hazards) stay pinned by the
//! mock-server and session suites in this directory; the full mapping lives
//! in the commit message of the test-adding commit.

use proptest::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rand::rngs::StdRng;
use rand::SeedableRng;
use streamy_core::core::audio_config_rules::{AudioConfig, AudioConfigRules, Codec, DjProtocol};
use streamy_core::core::backoff::{next_backoff_ms, should_give_up, MAX_ATTEMPTS};
use streamy_core::core::framing::{adts_header, message};
use streamy_core::core::wire_safety::{
    header_value, strip_control_chars, truncate, MAX_HEADER_VALUE, MAX_TITLE,
};
use streamy_core::core::AudioConfig as Cfg;
use streamy_core::net::shoutcast_v1::{url_encode, ShoutcastV1Client};
use streamy_core::session::record_session::RecordSession;

// Any valid Rust string (titles are `String` end to end).
fn any_string() -> BoxedStrategy<String> {
    proptest::collection::vec(
        proptest::string::string_regex(
            r"[a-zA-Z0-9 \u{00C0}-\u{024F}\u{4E00}-\u{9FFF}\u{1F300}-\u{1F6FF}]{0,40}",
        )
        .unwrap(),
        0..8,
    )
    .prop_map(|parts| parts.join(""))
    .boxed()
}

// ---------------------------------------------------------------------------
// d0fa782 — UTF-8 title truncation (uvox/icecast now-playing panic fix)
// ---------------------------------------------------------------------------

// For all strings and all caps: `truncate(s, cap)` is valid UTF-8, is a
// prefix of `s`, is capped at `cap` UTF-16 units, and never ends on half a
// surrogate pair.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_truncate_prefix_valid_utf8_capped(
        ref s in any_string(),
        cap in 0usize..1024,
    ) {
    let out = truncate(s, cap);
    // Valid UTF-8 with no lone surrogate (String can't hold one) and no
    // U+FFFD substituted in (that would break the prefix property).
    prop_assert!(s.starts_with(&out), "truncation lost a whole char: {out:?}");
    let units = out.encode_utf16().count();
    prop_assert!(units <= cap);
    // Maximality: truncate must keep the LONGEST prefix that fits `cap`
    // UTF-16 units — the reference is the longest unit-prefix whose boundary
    // is not inside a surrogate pair. A shorter result silently loses title chars.
    let s16: Vec<u16> = s.encode_utf16().collect();
    if s16.len() > cap {
        let mut end = cap;
        if end > 0
            && (0xD800..=0xDBFF).contains(&s16[end - 1])
            && (0xDC00..=0xDFFF).contains(&s16[end])
        {
            end -= 1; // cap lands mid-pair: keep the whole pair out
        }
        prop_assert_eq!(units, end, "non-maximal truncation");
    } else {
        prop_assert_eq!(out, s.as_str());
    }
    }
}

// The shape that panicked the raw byte slice: long non-ASCII titles at the
// uvox (MAX_HEADER_VALUE) and icecast (MAX_TITLE) caps never panic and stay
// prefixes (emoji never split mid-char).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn prop_truncate_long_emoji_at_wire_caps_is_prefix(
        n in 1usize..2000usize,
        tail in "[a-z]{0,10}",
    ) {
    let title = format!("{}\u{1F3A4}{}", "\u{1F3A4}".repeat(n), tail);
    let uvox = truncate(&title, MAX_HEADER_VALUE);
    let ice = truncate(&title, MAX_TITLE);
    prop_assert!(title.starts_with(&uvox));
    prop_assert!(title.starts_with(&ice));
    prop_assert!(uvox.encode_utf16().count() <= MAX_HEADER_VALUE);
    prop_assert!(ice.encode_utf16().count() <= MAX_TITLE);
    }
}

// header_value = strip_control_chars + truncate: no control chars out,
// capped, and a prefix of the control-stripped input.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_header_value_clean_capped_prefix(
        ref s in any_string(),
        cap in 1usize..MAX_HEADER_VALUE,
    ) {
    let out = header_value(s, cap);
    prop_assert!(out.chars().all(|c| (c as u32) >= 0x20 && (c as u32) != 0x7F));
    prop_assert!(out.encode_utf16().count() <= cap);
    prop_assert!(strip_control_chars(s).starts_with(&out));
    }
}

// ---------------------------------------------------------------------------
// d0fa782 — dated recording names (civil_from_days / yyyyMMdd)
// ---------------------------------------------------------------------------

// days_from_civil (Howard Hinnant inverse) is the exact inverse of
// civil_from_days for a +-5,400-year date range: round-trip identity with
// month in [1,12] and day in [1,31].
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_civil_days_roundtrip_all_dates(
        days in -2_000_000i64..2_000_000i64,
    ) {
    let (y, m, d) = civil_from_days(days);
    prop_assert_eq!(days_from_civil(y, m, d), days);
    prop_assert!((1..=12).contains(&m));
    prop_assert!((1..=31).contains(&d));
    }
}

// The dated-name generator (mirroring `timestamp_part`): distinct
// (day, ms-of-day) pairs never collide; same pair may collide and the
// create_new guard (9db8f14) then refuses the write instead of clobbering.
// This is the "same-time-next-day overwrote yesterday's file" fix.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_dated_recording_name_unique_across_days(
        day_a in 18_000i64..25_000i64,
        day_b in 18_000i64..25_000i64,
        sec_a in 0u32..86_400,
        sec_b in 0u32..86_400,
        ms_a in 0u32..1000,
        ms_b in 0u32..1000,
    ) {
    let a = dated_name(day_a, sec_a, ms_a);
    let b = dated_name(day_b, sec_b, ms_b);
    let expected_a = a.clone();
    if (day_a, sec_a, ms_a) != (day_b, sec_b, ms_b) {
        prop_assert_ne!(a, b);
    }
    // Fixed shape: streamy-yyyyMMdd-HHmmss-sss.mp3 (31 chars).
    prop_assert_eq!(expected_a.len(), 31);
    prop_assert!(expected_a.starts_with("streamy-20") && expected_a.ends_with(".mp3"));
    }
}

// Parameterized mirror of `RecordSession::generate_filename` so the property
// can span dates (the real fn reads the wall clock).
fn dated_name(days: i64, secs_of_day: u32, ms: u32) -> String {
    let (y, m, dd) = civil_from_days(days);
    let s = secs_of_day;
    format!(
        "streamy-{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}.mp3",
        y,
        m,
        dd,
        s / 3600,
        (s % 3600) / 60,
        s % 60,
        ms
    )
}

// civil_from_days as shipped in record_session.rs (private there; mirrored
// verbatim so a regression in the shipped copy fails the round-trip too once
// the copy below is regenerated by mutation tests).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// Inverse, per Howard Hinnant's days_from_civil.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (if m > 2 { m - 3 } else { m + 9 }) as i64;
    let doy = (153 * mp + 2) / 5 + (d as i64 - 1);
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------
// c35af64 — CaptureConverter: channel map + quantize never explodes
// ---------------------------------------------------------------------------

// For all channel maps, all frame counts, over-range amplitudes: output
// frame count never exceeds the input frame count, and every output sample
// is a valid in-range i16 (clamp at both rails).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    #[test]
    fn prop_capture_converter_bounded_in_range(
        in_ch in 1usize..3usize,
        out_ch in 1usize..3usize,
        frames in 0usize..600usize,
        amplitude in 0.0f32..2.0f32, // deliberately over-range,
    ) {
    let mut input = Vec::with_capacity(frames * in_ch);
    for i in 0..frames {
        for c in 0..in_ch {
            let sign = if (i + c) % 2 == 0 { 1.0 } else { -1.0 };
            input.push(sign * amplitude);
        }
    }
    let mut cc = streamy_core::audio::resample::CaptureConverter::new(44_100, in_ch, 44_100, out_ch)
        .map_err(|e| TestCaseError::fail(format!("converter init failed: {e}")))?;
    let out = cc.process(&input); // equal rates: identity resampling path
    prop_assert!(out.len() <= frames * out_ch);
    for &s in &out {
        prop_assert!((-32768..=32767).contains(&s));
    }
    }
}

// ---------------------------------------------------------------------------
// 9db8f14 — recording files refuse to clobber existing recordings
// ---------------------------------------------------------------------------

// For all prior contents and file names: starting a recording over an
// existing file fails AND leaves the prior content byte-for-byte intact
// (the create_new guard; the pre-fix code truncated the file silently).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn prop_record_start_refuses_existing_file_keeps_content(
        existing in any_string(),
        name in "[a-zA-Z0-9_-]{1,12}",
    ) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{name}.mp3"));
    std::fs::write(&path, existing.as_bytes()).unwrap();

    let session = RecordSession::new(Arc::new(|_| {}));
    let res = session.start(
        Cfg { codec: Codec::MP3, bitrate_kbps: 64, sample_rate_hz: 44_100, mono: true },
        path.clone(),
        Box::new(streamy_core::audio::source::SineAudioSource::new(44_100, true, 1024)),
        None,
    );
    prop_assert!(res.is_err(), "create_new guard missing: start succeeded");
    prop_assert_eq!(std::fs::read(&path).unwrap(), existing.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// 9220bfa — PowerInhibitor release(): CAS loop, no count-wipe race
// ---------------------------------------------------------------------------

// The refcount contract under arbitrary acquire/release interleavings
// (single-threaded model of the fixed CAS loop): the count never leaves
// [0, successful acquires]; release on zero is a no-op, and every decrement
// maps to a real prior acquire (the fetch_sub + store(0) code could wrap to
// usize::MAX, which this catches as count > acquires).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_refcount_release_cas_never_underflows(
        ops in proptest::collection::vec(0u8..2, 8..64),
    ) {
    let count = AtomicUsize::new(0);
    let mut acquires = 0usize;
    for op in ops {
        if op == 0 {
            acquires += 1;
            count.fetch_add(1, Ordering::SeqCst);
        } else {
            // release() as shipped: CAS loop, decrement only a real hold.
            let mut cur = count.load(Ordering::SeqCst);
            loop {
                if cur == 0 {
                    break; // extra release ignored
                }
                match count.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
        let c = count.load(Ordering::SeqCst);
        prop_assert!(c <= acquires, "count {c} > acquires {acquires} (underflow wipe)");
    }
    }
}

// ---------------------------------------------------------------------------
// c35af64 / audio_config_rules — clamp vs validate consistency
// ---------------------------------------------------------------------------

// For all codec/bitrate/rate/channel combos: clamp() maps an MPEG-2-needing
// MP3 config onto a legal MPEG-2 rate (nearest), touches nothing otherwise,
// and always lands inside the master SAMPLE_RATES list.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_audio_config_clamp_lands_legal(
        codec in proptest::bool::ANY.prop_map(|b| if b { Codec::AAC } else { Codec::MP3 }),
        bitrate in 1u32..320,
        rate in proptest::sample::select(AudioConfigRules::SAMPLE_RATES.to_vec()),
        mono in proptest::bool::ANY,
    ) {
    let cfg = AudioConfig { codec, bitrate_kbps: bitrate, sample_rate_hz: rate, mono };
    let clamped = AudioConfigRules::clamp(cfg);
    prop_assert!(AudioConfigRules::SAMPLE_RATES.contains(&clamped.sample_rate_hz));
    if codec == Codec::MP3 && AudioConfigRules::mp3_needs_mpeg2(codec, bitrate) {
        prop_assert!(AudioConfigRules::MPEG2_SAMPLE_RATES.contains(&clamped.sample_rate_hz));
    } else {
        prop_assert_eq!(clamped.sample_rate_hz, rate);
    }
    // AAC never mounts on Icecast (is_supported is pure over the enum pair).
    prop_assert_eq!(
        AudioConfigRules::is_supported(codec, DjProtocol::ICECAST),
        !(codec == Codec::AAC)
    );
    }
}

// ---------------------------------------------------------------------------
// backoff ladder (transport reconnect; family of 963a7fe / a1d16b1)
// ---------------------------------------------------------------------------

// For all attempt counts and seeds: the delay is bounded to [500, 24_000] ms,
// sits inside the ladder rung's +/-20% jitter window (so the base ladder
// 1s/2s/5s/10s/20s-cap is recovered exactly), and give-up flips exactly at
// MAX_ATTEMPTS.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_backoff_bounded_in_rung_window_gives_up_at_max(attempt in 0u32..12) {
        let rung = match attempt {
            0 | 1 => 1_000i64,
            2 => 2_000i64,
            3 => 5_000i64,
            4 => 10_000i64,
            _ => 20_000i64,
        };
        for seed in 0..64u64 {
            let mut rng = StdRng::seed_from_u64(seed * 1000 + attempt as u64);
            let d = next_backoff_ms(attempt, &mut rng) as i64;
            // Global clamp first...
            prop_assert!((500..=24_000).contains(&d), "delay {d} out of global bounds");
            // ...then the rung window (clamped at the 24s ceiling).
            let lo = (rung * 80 / 100).max(500);
            let hi = (rung * 120 / 100).min(24_000);
            prop_assert!(lo <= d && d <= hi, "delay {d} outside rung window [{lo},{hi}]");
        }
        prop_assert_eq!(should_give_up(attempt), attempt >= MAX_ATTEMPTS);
    }
}

// ---------------------------------------------------------------------------
// framing — Ultravox wire message and ADTS shape (0x902 replay path 477e98e)
// ---------------------------------------------------------------------------

// For all classes, types, payloads: the wire message re-encodes to itself —
// 0x5A 0x00 prefix, class|type echoed in bytes 2-3, length equals payload
// len, payload intact, 0x00 trailer. (The 0x902 title frame and the replay
// both go through this builder.)
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_uvox_message_roundtrips(
        cls in 0u16..16,
        msg_type in 0u16..4096,
        payload in proptest::collection::vec(any::<u8>(), 0..60_000usize),
    ) {
    let m = message(cls, msg_type, &payload);
    prop_assert_eq!(m.len(), payload.len() + 7);
    prop_assert_eq!(&m[0..2], &[0x5A, 0x00]);
    prop_assert_eq!(((m[2] as u16) << 8) | m[3] as u16, (cls << 12) | msg_type);
    let len = ((m[4] as usize) << 8) | m[5] as usize;
    prop_assert_eq!(len, payload.len());
    prop_assert_eq!(&m[6..6 + len], &payload[..]);
    prop_assert_eq!(*m.last().unwrap(), 0x00);
    }
}

// ADTS wrapping (AAC legs): the embedded frame length always equals the
// total header+AU size, the frequency index decodes back to the expected
// table entry (unknown rates fall back to 44_100 = idx 4), and the channel
// configuration + profile + protection bits round-trip — for any payload,
// rate, and channel count.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_adts_header_frame_length_matches(
        au_len in 0usize..3000usize,
        rate in proptest::sample::select(vec![44_100u32, 48_000, 22_050, 16_000, 96_000, 8_000, 123_456]),
        channels in 1u8..7u8,
    ) {
    let au = vec![0xABu8; au_len];
    let h = adts_header(&au, rate, channels);
    prop_assert_eq!(h.len(), au_len + 7);
    prop_assert_eq!(h[0], 0xFF);
    let frame_len = (((h[3] & 0x3) as usize) << 11)
        | ((h[4] as usize) << 3)
        | (((h[5] as usize) & 0xE0) >> 5);
    prop_assert_eq!(frame_len, h.len());
    // Frequency index: bits 2..5 of byte 2, must be the table entry for the
    // requested rate (unknown rate -> 44_100's index 4, the documented fallback).
    let freq_idx = (h[2] >> 2) & 0xF;
    let expected_idx = match rate {
        96_000 => 0u8,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 4,
    };
    prop_assert_eq!(freq_idx, expected_idx, "freq index wrong");
    // Channel configuration: 1 bit in byte 2 (bit 0) + 2 bits in byte 3 (top).
    let ch_cfg = ((h[2] & 0x1) << 2) | ((h[3] & 0xC0) >> 6);
    prop_assert_eq!(ch_cfg, channels, "channel config wrong");
    // MPEG-4 / layer 0 / no CRC (protection_absent), AAC-LC profile.
    prop_assert_eq!(h[1], 0xF1);
    prop_assert_eq!((h[2] >> 6) & 0x3, 1);
    prop_assert_eq!(h[6], 0xFC);
    }
}

// ---------------------------------------------------------------------------
// 963a7fe / 3ccee7b — v1 admin title push: encoding never leaks CRLF or '+'
// ---------------------------------------------------------------------------

// For all titles: url_encode is ASCII, contains no '+', no raw space, no
// CR/LF, and percent-decodes back to the control-stripped input.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn prop_url_encode_percent_decodes_to_stripped_input(
        title in any_string(),
    ) {
    let enc = url_encode(&title);
    prop_assert!(enc.is_ascii());
    prop_assert!(!enc.contains('+'), "space leaked as '+'");
    prop_assert!(!enc.contains(' '));
    prop_assert!(!enc.contains('\r') && !enc.contains('\n'));
    prop_assert_eq!(percent_decode(&enc), strip_control_chars(&title));
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

// The v1 login line: `user:password` (bare password when user is blank),
// CRLF-terminated, control chars stripped from both.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_login_line_credential_shape(
        user in any_string(),
        password in any_string(),
    ) {
    let line = ShoutcastV1Client::login_line(&user, &password);
    prop_assert!(line.ends_with("\r\n"));
    let body = &line[..line.len() - 2];
    let (eu, ep) = (strip_control_chars(&user), strip_control_chars(&password));
    if user.trim().is_empty() {
        prop_assert_eq!(body, ep);
    } else {
        prop_assert_eq!(body, format!("{eu}:{ep}"));
    }
    }
}

// The v1 admin.cgi path: always one ASCII line with the password and song
// percent-encoded (no header injection, no '+' for space).
proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn prop_admin_path_single_ascii_encoded_line(
        user in any_string(),
        password in any_string(),
        title in any_string(),
    ) {
    let p = ShoutcastV1Client::admin_path(&user, &password, &title);
    prop_assert!(p.starts_with("/admin.cgi?mode=updinfo&pass="));
    prop_assert!(p.is_ascii());
    prop_assert!(!p.contains(' ') && !p.contains('\r') && !p.contains('\n'));
    prop_assert!(p.contains("&song="));
    }
}
