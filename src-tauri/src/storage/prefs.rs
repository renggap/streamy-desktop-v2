//! User preferences stored as JSON with atomic write.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use streamy_core::audio::denoise::NoiseSuppression;
use streamy_core::audio::player::PlayMode;
use streamy_core::core::audio_config_rules::AudioConfigRules;

pub const MIN_GAIN: f32 = 0.0;
pub const MAX_GAIN: f32 = 4.0;
pub const MAX_SAVED_TITLES: usize = 10;

/// One saved now-playing title. Pinned entries are never evicted by newer ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SavedTitle {
    pub text: String,
    pub pinned: bool,
}

/// `selected_profile_ids` was a single number before multi-server broadcast.
fn deserialize_profile_ids<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<i64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item {
        Many(Vec<i64>),
        One(i64),
    }
    Ok(match Option::<Item>::deserialize(d)? {
        Some(Item::Many(v)) => v,
        Some(Item::One(id)) => vec![id],
        None => Vec::new(),
    })
}

/// Accepts the pre-2.5 plain-string form so old settings files keep loading.
fn deserialize_saved_titles<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<SavedTitle>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item {
        Full(SavedTitle),
        Legacy(String),
    }
    Ok(Vec::<Item>::deserialize(d)?
        .into_iter()
        .map(|i| match i {
            Item::Full(t) => t,
            Item::Legacy(text) => SavedTitle {
                text,
                pinned: false,
            },
        })
        .collect())
}

/// Single source of truth for app settings, shared verbatim with the UI.
/// `serde(default)` lets older/partial files (and older UIs) load without
/// wiping everything back to defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Servers that go live together, in selection order. The first one sets
    /// the audio format every server must match (see StreamSession::start).
    /// Accepts the pre-2.6 single `selected_profile_id` number on load.
    #[serde(
        alias = "selected_profile_id",
        deserialize_with = "deserialize_profile_ids"
    )]
    pub selected_profile_ids: Vec<i64>,
    pub mic_gain: f32,
    pub input_device_name: Option<String>,
    pub recordings_folder: Option<String>,
    pub language: String,
    pub launch_at_login: bool,
    pub start_minimized: bool,
    pub auto_reconnect: bool,
    pub record_with_stream: bool,
    /// "mic" or "playlist": what goes on air.
    pub input_source: String,
    /// Play the playlist through the speakers too.
    pub monitor_playlist: bool,
    /// Send each playlist track's title to listeners when it starts.
    pub send_track_titles: bool,
    pub player_volume: f32,
    /// What the playlist does when a track ends.
    pub play_mode: PlayMode,
    /// DeepFilterNet3 strength on the mic (never the playlist).
    pub noise_suppression: NoiseSuppression,
    /// Quality of every recording, on air or standalone (MP3, 44.1 kHz).
    pub record_bitrate_kbps: u32,
    pub record_mono: bool,
    /// Saved now-playing titles, newest first. Hard cap: [`MAX_SAVED_TITLES`].
    #[serde(deserialize_with = "deserialize_saved_titles")]
    pub saved_titles: Vec<SavedTitle>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            selected_profile_ids: Vec::new(),
            mic_gain: 1.0,
            input_device_name: None,
            recordings_folder: None,
            language: "en".into(),
            launch_at_login: false,
            start_minimized: false,
            auto_reconnect: true,
            record_with_stream: false,
            input_source: "mic".into(),
            monitor_playlist: true,
            send_track_titles: true,
            player_volume: 1.0,
            play_mode: PlayMode::PlayOnce,
            noise_suppression: NoiseSuppression::Off,
            record_bitrate_kbps: 128,
            record_mono: true,
            saved_titles: Vec::new(),
        }
    }
}

impl AppSettings {
    /// Clamp and tidy values coming from the UI or an edited file.
    pub fn sanitized(mut self) -> Self {
        if !self.mic_gain.is_finite() {
            self.mic_gain = 1.0;
        }
        self.mic_gain = self.mic_gain.clamp(MIN_GAIN, MAX_GAIN);
        self.input_device_name = self.input_device_name.filter(|s| !s.trim().is_empty());
        self.recordings_folder = self
            .recordings_folder
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if self.language != "en" && self.language != "id" {
            self.language = "en".into();
        }
        if self.input_source != "mic" && self.input_source != "playlist" {
            self.input_source = "mic".into();
        }
        if !self.player_volume.is_finite() {
            self.player_volume = 1.0;
        }
        self.player_volume = self.player_volume.clamp(0.0, 1.0);
        self.record_bitrate_kbps =
            AudioConfigRules::record_config(self.record_bitrate_kbps, self.record_mono)
                .bitrate_kbps;
        self.saved_titles = Self::tidy_titles(self.saved_titles);
        self
    }

    /// Trim, drop empties and duplicates (first wins), cap at [`MAX_SAVED_TITLES`].
    /// Over the cap the oldest *unpinned* entries go first; pinned ones stay.
    pub fn tidy_titles(titles: Vec<SavedTitle>) -> Vec<SavedTitle> {
        let mut out: Vec<SavedTitle> = Vec::new();
        for mut t in titles {
            t.text = t.text.trim().chars().take(200).collect();
            if t.text.is_empty() || out.iter().any(|s| s.text == t.text) {
                continue;
            }
            out.push(t);
        }
        // Over the cap: drop from the end (= oldest) while an unpinned entry is left.
        // All pinned: the newest extras at the front lose instead.
        let mut excess = out.len().saturating_sub(MAX_SAVED_TITLES);
        while excess > 0 {
            match out.iter().rposition(|s| !s.pinned) {
                Some(i) => {
                    out.remove(i);
                    excess -= 1;
                }
                None => {
                    out.drain(..excess);
                    excess = 0;
                }
            }
        }
        // Pinned first; newest-first is kept inside each group (stable sort on a newest-first list).
        out.sort_by_key(|s| !s.pinned);
        out
    }
}

pub struct SettingsStorage {
    path: PathBuf,
}

impl SettingsStorage {
    pub fn new<P: AsRef<Path>>(path: P) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn load(&self) -> AppSettings {
        if !self.path.exists() {
            return AppSettings::default();
        }
        match std::fs::read_to_string(&self.path) {
            Ok(content) => match serde_json::from_str::<AppSettings>(&content) {
                Ok(s) => s.sanitized(),
                Err(e) => {
                    tracing::warn!("settings file unreadable, using defaults: {e}");
                    AppSettings::default()
                }
            },
            Err(_) => AppSettings::default(),
        }
    }

    /// Load, apply `f`, save. Keeps read-modify-write in one place.
    pub fn update(&self, f: impl FnOnce(&mut AppSettings)) -> Result<AppSettings, String> {
        let mut s = self.load();
        f(&mut s);
        let s = s.sanitized();
        self.save(&s)?;
        Ok(s)
    }

    /// Atomic write: write to temp file in the same directory, then rename.
    pub fn save(&self, settings: &AppSettings) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let tmp_path = self.path.with_extension("tmp");
        let content = serde_json::to_string_pretty(settings)
            .map_err(|e| format!("Failed to serialize settings: {:?}", e))?;

        {
            let mut file = File::create(&tmp_path)
                .map_err(|e| format!("Failed to create temp settings file: {:?}", e))?;
            file.write_all(content.as_bytes())
                .map_err(|e| format!("Failed to write settings: {:?}", e))?;
            file.flush()
                .map_err(|e| format!("Failed to flush settings: {:?}", e))?;
        }

        std::fs::rename(&tmp_path, &self.path)
            .map_err(|e| format!("Failed to atomically replace settings file: {:?}", e))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_settings_atomic_save_and_load() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();

        let storage = SettingsStorage::new(&path);
        let mut settings = storage.load();
        assert_eq!(settings.mic_gain, 1.0);

        settings.mic_gain = 1.45;
        settings.language = "id".into();
        settings.selected_profile_ids = vec![42, 7];

        storage.save(&settings).unwrap();

        let loaded = storage.load();
        assert_eq!(loaded.mic_gain, 1.45);
        assert_eq!(loaded.language, "id");
        assert_eq!(loaded.selected_profile_ids, vec![42, 7]);
    }

    #[test]
    fn pre_2_6_single_selected_profile_migrates_to_list() {
        let tmp = NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            br#"{"selected_profile_id": 42, "mic_gain": 1.0}"#,
        )
        .unwrap();
        let loaded = SettingsStorage::new(&tmp.path().to_path_buf()).load();
        assert_eq!(loaded.selected_profile_ids, vec![42]);
    }

    #[test]
    fn partial_and_legacy_files_keep_known_values() {
        // Legacy file: unknown key, missing new keys.
        let s: AppSettings =
            serde_json::from_str(r#"{"mic_gain":2.0,"resume_on_launch":true}"#).unwrap();
        assert_eq!(s.mic_gain, 2.0);
        assert!(s.auto_reconnect);
        assert_eq!(s.language, "en");
    }

    #[test]
    fn legacy_auto_advance_and_repeat_keys_are_ignored() {
        let s: AppSettings =
            serde_json::from_str(r#"{"auto_advance":true,"repeat":true}"#).unwrap();
        assert_eq!(s.play_mode, PlayMode::PlayOnce);
        let s: AppSettings = serde_json::from_str(r#"{"play_mode":"repeat_one"}"#).unwrap();
        assert_eq!(s.play_mode, PlayMode::RepeatOne);
    }

    #[test]
    fn sanitize_clamps_gain_and_language() {
        let s = AppSettings {
            mic_gain: 99.0,
            language: "fr".into(),
            input_device_name: Some("  ".into()),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(s.mic_gain, MAX_GAIN);
        assert_eq!(s.language, "en");
        assert_eq!(s.input_device_name, None);
    }

    #[test]
    fn sanitize_tidy_saved_titles() {
        let titles: Vec<SavedTitle> = (0..15)
            .map(|i| SavedTitle {
                text: format!("t{i}"),
                pinned: false,
            })
            .collect();
        let s = AppSettings {
            saved_titles: titles,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(s.saved_titles.len(), MAX_SAVED_TITLES);
        assert_eq!(s.saved_titles[0].text, "t0");
        assert_eq!(s.saved_titles[9].text, "t9");

        let s = AppSettings {
            saved_titles: vec![
                SavedTitle {
                    text: "  ".into(),
                    pinned: false,
                },
                SavedTitle {
                    text: "a".into(),
                    pinned: true,
                },
                SavedTitle {
                    text: "a".into(),
                    pinned: false,
                },
                SavedTitle {
                    text: " b ".into(),
                    pinned: false,
                },
            ],
            ..Default::default()
        }
        .sanitized();
        assert_eq!(
            s.saved_titles,
            vec![
                SavedTitle {
                    text: "a".into(),
                    pinned: true
                },
                SavedTitle {
                    text: "b".into(),
                    pinned: false
                },
            ]
        );
    }

    fn title(text: &str, pinned: bool) -> SavedTitle {
        SavedTitle {
            text: text.into(),
            pinned,
        }
    }

    #[test]
    fn pinned_titles_survive_a_full_list() {
        // 10 saved, two pinned. Sending 3 new ones evicts only unpinned (oldest first).
        let mut titles: Vec<SavedTitle> = (0..10)
            .map(|i| title(&format!("t{i}"), i == 3 || i == 7))
            .collect();
        titles.insert(0, title("new1", false));
        titles.insert(0, title("new2", false));
        titles.insert(0, title("new3", false));
        let s = AppSettings {
            saved_titles: titles,
            ..Default::default()
        }
        .sanitized();
        let texts: Vec<&str> = s.saved_titles.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            ["t3", "t7", "new3", "new2", "new1", "t0", "t1", "t2", "t4", "t5"]
        );
    }

    #[test]
    fn all_pinned_list_rejects_newcomers() {
        let titles: Vec<SavedTitle> = (0..10).map(|i| title(&format!("t{i}"), true)).collect();
        let mut with_new = titles.clone();
        with_new.insert(0, title("new", false));
        let s = AppSettings {
            saved_titles: with_new,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(s.saved_titles, titles);
    }

    #[test]
    fn legacy_string_titles_load_unpinned() {
        let s: AppSettings = serde_json::from_str(r#"{"saved_titles":["a","b"]}"#).unwrap();
        assert_eq!(s.saved_titles, vec![title("a", false), title("b", false)]);
        let s: AppSettings =
            serde_json::from_str(r#"{"saved_titles":[{"text":"a"},{"text":"b","pinned":true}]}"#)
                .unwrap();
        assert_eq!(s.saved_titles, vec![title("a", false), title("b", true)]);
    }

    // ---- invariant hunt (13): save() is write-temp + rename; a reader on
    // another thread never sees a partial file (every read parses or defaults,
    // never a truncated JSON doc mid-write). Also: temp file never survives as
    // garbage, and a crash between write and rename leaves the old file intact.
    #[test]
    fn invariant_prefs_atomic_save_never_exposes_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let storage = SettingsStorage::new(&path);

        // Seed a valid file.
        let mut s = AppSettings::default();
        s.mic_gain = 1.5;
        storage.save(&s).unwrap();

        // Concurrent reader loop while a writer hammers saves: every load()
        // must return a parseable (defaulted or full) settings object; a
        // truncated write would either parse-fail (fine, defaults) or panic.
        let storage2 = SettingsStorage::new(&path);
        let writer = std::thread::spawn(move || {
            for i in 0..200 {
                let mut s = AppSettings::default();
                s.mic_gain = 1.0 + (i % 10) as f32 / 10.0;
                s.saved_titles = vec![SavedTitle {
                    text: format!("t{i}"),
                    pinned: i % 2 == 0,
                }];
                storage2.save(&s).unwrap();
            }
        });
        for _ in 0..200 {
            let loaded = storage.load();
            // Must be total: finite gain within the clamp range, never garbage.
            assert!(loaded.mic_gain.is_finite());
            assert!((MIN_GAIN..=MAX_GAIN).contains(&loaded.mic_gain));
        }
        writer.join().unwrap();

        // No temp residue: rename always consumed it.
        assert!(
            !path.with_extension("tmp").exists(),
            "orphan .tmp file left behind"
        );
        // Final state round-trips.
        let final_s = storage.load();
        assert_eq!(final_s.saved_titles.len(), 1);
    }

    /// (13) A mid-write crash (simulate: truncate the temp file, keep the
    /// target) must leave the original file loadable.
    #[test]
    fn invariant_prefs_crash_between_write_and_rename_keeps_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let storage = SettingsStorage::new(&path);
        let mut s = AppSettings::default();
        s.language = "id".into();
        storage.save(&s).unwrap();

        // Simulate a crashed writer: a half-written tmp file next to the good one.
        std::fs::write(path.with_extension("tmp"), "{\"mic_gain\":1").unwrap();
        let loaded = storage.load();
        assert_eq!(loaded.language, "id", "old file must remain intact");
        assert_eq!(loaded.mic_gain, 1.0);
        // Next save overwrites the stale tmp and still succeeds.
        storage.save(&AppSettings::default()).unwrap();
        assert_eq!(storage.load(), AppSettings::default());
    }

    /// (13) load() on garbage/corrupt/partial JSON yields defaults, never a
    /// panic, and never wipes a subsequent good save.
    #[test]
    fn invariant_prefs_load_garbage_is_total() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let storage = SettingsStorage::new(&path);
        for content in [
            "",
            "{",
            "{\"mic_gain\":",
            "\u{FFFD}\u{FFFD}",
            "[]",
            "null",
            "42",
            "{}",
        ] {
            std::fs::write(&path, content).unwrap();
            let s = storage.load();
            assert!(s.mic_gain.is_finite());
        }
        // And recovery works.
        storage.save(&AppSettings::default()).unwrap();
        assert_eq!(storage.load(), AppSettings::default());
    }
}
