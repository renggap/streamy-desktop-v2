//! Pure DSP helpers for the VU meter (pre-encoder level tap).
//! Operates on raw 16-bit PCM before reaching the encoder.

const FLOOR_DB: f32 = -90.0;

#[derive(Debug, Clone)]
pub struct LevelSnapshot {
    pub rms_db: f32,
    pub peak_db: f32,
}

pub struct LevelTap;

impl LevelTap {
    /// Calculate RMS level in dBFS, floored at -90 dBFS.
    pub fn rms_db(pcm: &[i16]) -> f32 {
        if pcm.is_empty() {
            return FLOOR_DB;
        }
        let mut sum = 0.0;
        for &s in pcm {
            let n = s as f64 / 32768.0;
            sum += n * n;
        }
        let rms = (sum / pcm.len() as f64).sqrt();
        let db = (20.0 * (rms.max(1e-7)).log10()) as f32;
        if db < FLOOR_DB {
            FLOOR_DB
        } else {
            db
        }
    }

    /// Sample peak in dBFS, floored at -90 dBFS.
    pub fn peak_db(pcm: &[i16]) -> f32 {
        let peak = pcm
            .iter()
            .map(|&s| (s as i32).unsigned_abs())
            .max()
            .unwrap_or(0);
        if peak == 0 {
            return FLOOR_DB;
        }
        let db = 20.0 * (peak as f32 / 32768.0).log10();
        db.max(FLOOR_DB)
    }

    /// Point-count waveform decimation to [-1.0, 1.0] floats for the scope view.
    pub fn decimate(pcm: &[i16], points: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; points];
        if pcm.is_empty() || points == 0 {
            return out;
        }
        let denom = (points - 1).max(1);
        for i in 0..points {
            let src = (i * (pcm.len() - 1)) / denom;
            out[i] = pcm[src] as f32 / 32768.0;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_db_silence_is_floor_and_fullscale_is_zero() {
        let silence = vec![0i16; 1024];
        assert_eq!(LevelTap::rms_db(&silence), -90.0);

        let fullscale = vec![32767i16; 1024];
        let db = LevelTap::rms_db(&fullscale);
        assert!((db - 0.0).abs() < 0.01, "got {}", db);
    }

    #[test]
    fn rms_db_half_amplitude_is_minus_six() {
        let half = vec![-16384i16; 1024];
        let db = LevelTap::rms_db(&half);
        assert!((db - (-6.02)).abs() < 0.05, "got {}", db);
    }

    #[test]
    fn peak_db_tracks_largest_sample() {
        assert_eq!(LevelTap::peak_db(&[0, 0, 0]), -90.0);
        assert!(LevelTap::peak_db(&[0, -32768, 10]).abs() < 0.01);
        assert!((LevelTap::peak_db(&[100, 16384]) + 6.02).abs() < 0.05);
    }

    #[test]
    fn decimate_produces_normalized_fixed_length() {
        let mut pcm = vec![0i16; 1024];
        for i in 0..1024 {
            pcm[i] = (((i % 256) * 256) as i32 - 32768) as i16;
        }
        let out = LevelTap::decimate(&pcm, 96);
        assert_eq!(out.len(), 96);
        for &s in &out {
            assert!((-1.0..=1.0).contains(&s), "sample out of range: {}", s);
        }
    }

    /// Endpoint pin: decimation spans the whole buffer, so the first and last
    /// output points must be the first and last input samples (regardless of
    /// `points`), and `points == len` is the identity. Kills `denom` mutants
    /// (`points - 1` -> `points + 1` / `points / 1`) that compress the waveform
    /// without leaving [-1, 1].
    #[test]
    fn decimate_endpoints_hit_first_and_last_sample() {
        let pcm: Vec<i16> = (0..1000)
            .map(|i| (i * 37 % 60_000 - 30_000) as i16)
            .collect();
        for points in [2usize, 3, 96, 500, 1000] {
            let out = LevelTap::decimate(&pcm, points);
            assert_eq!(out[0], pcm[0] as f32 / 32768.0, "first, points={points}");
            assert_eq!(
                out[points - 1],
                *pcm.last().unwrap() as f32 / 32768.0,
                "last, points={points}"
            );
        }
        // points == len -> identity.
        let out = LevelTap::decimate(&pcm, pcm.len());
        for (o, s) in out.iter().zip(&pcm) {
            assert_eq!(*o, *s as f32 / 32768.0);
        }
    }
}
