//! v1 と互換のある settings.json を読み書きする。
//!
//! v1 (System.Text.Json) は PascalCase のプロパティ名、列挙型は数値で保存していた。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::logger::FileLogger;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordingOrientation {
    #[default]
    Landscape,
    Portrait,
}

impl RecordingOrientation {
    pub fn toggled(self) -> Self {
        match self {
            Self::Landscape => Self::Portrait,
            Self::Portrait => Self::Landscape,
        }
    }
}

impl Serialize for RecordingOrientation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i32(match self {
            Self::Landscape => 0,
            Self::Portrait => 1,
        })
    }
}

impl<'de> Deserialize<'de> for RecordingOrientation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 数値 (v1 の既定) と文字列の両方を受け付ける。
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(n) if n.as_i64() == Some(1) => Ok(Self::Portrait),
            serde_json::Value::Number(_) => Ok(Self::Landscape),
            serde_json::Value::String(s) if s.eq_ignore_ascii_case("portrait") => Ok(Self::Portrait),
            _ => Ok(Self::Landscape),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppSettings {
    pub orientation: RecordingOrientation,
    pub include_microphone: bool,
    pub separate_microphone_track: bool,
    pub launch_count: i32,
    pub suppress_advertisement: bool,
}

#[derive(Debug)]
pub struct SettingsStore {
    path: PathBuf,
    settings: Mutex<AppSettings>,
}

impl SettingsStore {
    pub fn load(directory: &Path, logger: &FileLogger) -> Arc<Self> {
        let _ = std::fs::create_dir_all(directory);
        let path = directory.join("settings.json");
        let settings = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<AppSettings>(text.trim_start_matches('\u{feff}')) {
                Ok(settings) => settings,
                Err(error) => {
                    logger.warn(format!("設定を読み込めなかったため初期値を使用します: {error}"));
                    AppSettings::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => AppSettings::default(),
            Err(error) => {
                logger.warn(format!("設定を読み込めなかったため初期値を使用します: {error}"));
                AppSettings::default()
            }
        };
        Arc::new(Self { path, settings: Mutex::new(settings) })
    }

    pub fn snapshot(&self) -> AppSettings {
        self.lock().clone()
    }

    /// 設定を変更して保存する。保存に失敗した場合もメモリ上の設定は更新される。
    pub fn update(&self, change: impl FnOnce(&mut AppSettings)) -> (AppSettings, std::io::Result<()>) {
        let mut settings = self.lock();
        change(&mut settings);
        let result = self.save(&settings);
        (settings.clone(), result)
    }

    fn save(&self, settings: &AppSettings) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, json)?;
        std::fs::rename(&temp, &self.path)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AppSettings> {
        self.settings.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_v1_settings_file() {
        let json = r#"{
  "Orientation": 1,
  "IncludeMicrophone": true,
  "SeparateMicrophoneTrack": false,
  "LaunchCount": 7,
  "SuppressAdvertisement": true
}"#;
        let settings: AppSettings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.orientation, RecordingOrientation::Portrait);
        assert!(settings.include_microphone);
        assert!(!settings.separate_microphone_track);
        assert_eq!(settings.launch_count, 7);
        assert!(settings.suppress_advertisement);
    }

    #[test]
    fn writes_v1_compatible_names() {
        let settings = AppSettings { orientation: RecordingOrientation::Portrait, launch_count: 2, ..Default::default() };
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"Orientation\":1"));
        assert!(json.contains("\"LaunchCount\":2"));
        assert!(json.contains("\"SuppressAdvertisement\":false"));
    }

    #[test]
    fn missing_fields_use_defaults() {
        let settings: AppSettings = serde_json::from_str("{\"LaunchCount\":1,\"Unknown\":true}").unwrap();
        assert_eq!(settings.orientation, RecordingOrientation::Landscape);
        assert_eq!(settings.launch_count, 1);
    }

    #[test]
    fn update_persists_to_disk() {
        let dir = std::env::temp_dir().join(format!("4kvrc-settings-test-{}", crate::win::unique_token()));
        let logger = FileLogger::new(&dir);
        let store = SettingsStore::load(&dir, &logger);
        let (updated, saved) = store.update(|s| s.launch_count += 1);
        saved.unwrap();
        assert_eq!(updated.launch_count, 1);
        let reloaded = SettingsStore::load(&dir, &logger);
        assert_eq!(reloaded.snapshot().launch_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
