//! Timing probes for the per-callback hot path (release, min-of-5). Run with:
//!   cargo test -p streamy-core --release --test perf_probe -- --ignored --nocapture
//! Prints ns per callback for each stage so changes are measured, not guessed.

use std::time::Instant;
use streamy_core::audio::denoise::{MicProcessor, NoiseSuppression};
use streamy_core::audio::resample::CaptureConverter;
use streamy_core::audio::switch::{InputControl, InputKind};
use streamy_core::core::level::LevelTap;
use streamy_lame::Mp3Encoder;

const CB: usize = 480; // 10 ms at 48 kHz
const N: usize = 1_000; // 10 s of audio per probe iteration
const REPS: usize = 5; // min-of-5 kills scheduler noise

/// Run `f` REPS times, return the fastest per-callback time in ns.
fn bench(name: &str, mut f: impl FnMut() -> usize) {
    let budget_us = (CB as f64 / 48_000.0) * 1e6;
    let mut best = f64::MAX;
    let mut bytes = 0usize;
    for _ in 0..REPS {
        let t = Instant::now();
        for _ in 0..N {
            bytes = f();
        }
        best = best.min(t.elapsed().as_nanos() as f64 / N as f64);
    }
    println!(
        "{name:<42} {best:>10.0} ns/cb  {:>7.2}% of 10 ms budget  ({bytes} B/cb out)",
        best / 1e3 / budget_us * 100.0
    );
}

fn noise(n: usize, seed: &mut u32) -> Vec<f32> {
    (0..n)
        .map(|_| {
            *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((*seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * 0.3
        })
        .collect()
}

fn pcm16(n: usize, seed: &mut u32) -> Vec<i16> {
    noise(n, seed)
        .iter()
        .map(|&s| (s * 32767.0) as i16)
        .collect()
}

#[test]
#[ignore]
fn hot_path_stages() {
    let mut seed = 7;
    println!("\n=== per-callback stage timings ({N} callbacks x {CB} frames, min of {REPS}, release) ===");

    // 1) gain in-place on i16 (pipeline stage 3)
    let src = pcm16(CB * 2, &mut seed);
    bench("gain clone+apply (i16 stereo)", || {
        let mut pcm = src.clone();
        for s in &mut pcm {
            *s = ((*s as f32 * 1.5) as i32).clamp(-32768, 32767) as i16;
        }
        std::hint::black_box(&pcm);
        0
    });

    // 2) level tap (pipeline stage 4)
    bench("rms_db + peak_db", || {
        let r = LevelTap::rms_db(&src);
        let p = LevelTap::peak_db(&src);
        std::hint::black_box((r, p));
        0
    });

    // 3) LAME encode 48k stereo -> 128 kbps
    let mut enc = Mp3Encoder::new(48_000, 128, false).unwrap();
    bench("LAME encode 48k stereo 128k", || {
        let f = enc.encode(&src).unwrap();
        let b = f.iter().map(|v| v.len()).sum::<usize>();
        std::hint::black_box(&f);
        b
    });
    enc.close();

    // 4) resample 48k stereo -> 44.1k mono, WASAPI-sized callbacks
    let f32src = noise(CB * 2, &mut seed);
    let mut conv = CaptureConverter::new(48_000, 2, 44_100, 1).unwrap();
    bench("CaptureConverter 48k st->44.1k mono", || {
        let o = conv.process(&f32src);
        let b = o.len() * 2;
        std::hint::black_box(&o);
        b
    });

    // 5) resample passthrough (same rate) stereo->mono
    let mut conv = CaptureConverter::new(48_000, 2, 48_000, 1).unwrap();
    bench("CaptureConverter passthrough st->mono", || {
        let o = conv.process(&f32src);
        let b = o.len() * 2;
        std::hint::black_box(&o);
        b
    });

    // 6) denoise High, 48k mono in/out
    let mono = noise(CB, &mut seed);
    let ctl = InputControl::new(InputKind::Mic, 1.0);
    ctl.set_noise_suppression(NoiseSuppression::High);
    let mut mp = MicProcessor::new(48_000, 1, 48_000, 1, ctl).unwrap();
    bench("MicProcessor denoise High 48k mono", || {
        let o = mp.process(&mono);
        let b = o.len() * 2;
        std::hint::black_box(&o);
        b
    });

    // 7) denoise Off, 48k mono in/out (two passthrough converters + block delay)
    let ctl = InputControl::new(InputKind::Mic, 1.0);
    ctl.set_noise_suppression(NoiseSuppression::Off);
    let mut mp = MicProcessor::new(48_000, 1, 48_000, 1, ctl).unwrap();
    bench("MicProcessor Off 48k mono", || {
        let o = mp.process(&mono);
        let b = o.len() * 2;
        std::hint::black_box(&o);
        b
    });
}

/// Isolate allocation cost inside Mp3Encoder::encode: the 7800-byte zeroed
/// buffer per call vs the encode itself. Same call shape as production.
#[test]
#[ignore]
fn encode_alloc_vs_encode() {
    let mut seed = 11;
    let src = pcm16(CB * 2, &mut seed);
    let mut enc = Mp3Encoder::new(48_000, 128, false).unwrap();
    bench("encode() as-is (alloc 7800B zeroed)", || {
        enc.encode(&src).unwrap().len()
    });
    // Just the allocation + zeroing, no encode.
    bench("alloc+zero 7800 B alone", || {
        let v = vec![0u8; CB * 2 * 5 / 4 + 7200];
        std::hint::black_box(&v);
        v.len()
    });
    enc.close();
}

/// resample: cost of front-drain vs ring buffer is not measured here; this
/// measures the passthrough path's `mem::take` + re-alloc per call.
#[test]
#[ignore]
fn converter_passthrough_alloc() {
    let mut seed = 13;
    let f32src = noise(CB * 2, &mut seed);
    let mut conv = CaptureConverter::new(48_000, 2, 48_000, 1).unwrap();
    bench("passthrough st->mono (as-is)", || {
        conv.process(&f32src).len()
    });
    bench("alloc 480 i16 + 960 f32 per cb", || {
        let a: Vec<i16> = Vec::with_capacity(480);
        let b: Vec<f32> = Vec::with_capacity(480);
        let c: Vec<f32> = Vec::with_capacity(480);
        std::hint::black_box((&a, &b, &c));
        0
    });
}

/// How much of CaptureConverter's 37 µs is rubato vs our drain/alloc/plumbing?
#[test]
#[ignore]
fn resample_rubato_share() {
    use rubato::{
        Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
    };
    let mut seed = 17;
    let f32src = noise(CB * 2, &mut seed);
    let mut conv = CaptureConverter::new(48_000, 2, 44_100, 1).unwrap();
    bench("CaptureConverter 48k st->44.1k (as-is)", || {
        conv.process(&f32src).len()
    });

    // Raw rubato: same params, 480-frame chunks, mono, fed exactly as the converter does.
    let params = SincInterpolationParameters {
        sinc_len: 128,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 128,
        window: WindowFunction::BlackmanHarris2,
    };
    let mut r = SincFixedIn::<f32>::new(44_100.0 / 48_000.0, 1.0, params, 480, 1).unwrap();
    let chunk = vec![0.25f32; 480];
    let input: Vec<&[f32]> = vec![&chunk];
    bench("rubato SincFixedIn raw, 480->441 mono", || {
        r.process(&input, None).unwrap()[0].len()
    });

    // Front-drain cost in isolation: 480 f32 out of ~960-1440 element pending.
    let mut pending: Vec<f32> = (0..1440).map(|i| i as f32).collect();
    bench("Vec::drain(..480) on 1440-elem Vec", || {
        pending.extend(std::iter::repeat_n(0.0, 480));
        let d: Vec<f32> = pending.drain(..480).collect();
        std::hint::black_box(&d);
        pending.len()
    });
}
