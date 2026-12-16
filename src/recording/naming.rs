//! 保存先 `<root>\yyyy-MM\VRChat_yyyy-MM-dd_HH-mm-ss.fff_<幅>x<高さ>.mov` を決める。

use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;

use crate::settings::RecordingOrientation;

pub fn create_path(timestamp: NaiveDateTime, orientation: RecordingOrientation, root: &Path) -> std::io::Result<PathBuf> {
    let folder = root.join(timestamp.format("%Y-%m").to_string());
    std::fs::create_dir_all(&folder)?;
    let dimensions = match orientation {
        RecordingOrientation::Landscape => "3840x2160",
        RecordingOrientation::Portrait => "2160x3840",
    };
    let stem = format!("VRChat_{}_{}", timestamp.format("%Y-%m-%d_%H-%M-%S%.3f"), dimensions);
    let mut path = folder.join(format!("{stem}.mov"));
    let mut suffix = 1;
    while path.exists() {
        path = folder.join(format!("{stem}_{suffix:02}.mov"));
        suffix += 1;
    }
    Ok(path)
}

/// プロキシの保存先 (Premiere Pro と同じ形): `<録画の保存先>\Proxies\<録画のファイル名>_Proxy.mov`
pub fn proxy_path(main: &Path) -> std::io::Result<PathBuf> {
    let folder = main.parent().unwrap_or_else(|| Path::new(".")).join("Proxies");
    std::fs::create_dir_all(&folder)?;
    let stem = main.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "VRChat".into());
    Ok(folder.join(format!("{stem}_Proxy.mov")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn matches_v1_naming() {
        let root = std::env::temp_dir().join(format!("4kvrc-naming-test-{}", crate::win::unique_token()));
        let time = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_milli_opt(18, 0, 0, 200).unwrap();
        let landscape = create_path(time, RecordingOrientation::Landscape, &root).unwrap();
        assert!(
            landscape.ends_with(r"2026-01\VRChat_2026-01-01_18-00-00.200_3840x2160.mov"),
            "{}",
            landscape.display()
        );
        let portrait = create_path(time, RecordingOrientation::Portrait, &root).unwrap();
        assert!(portrait.to_string_lossy().ends_with("2160x3840.mov"));

        std::fs::write(&landscape, b"x").unwrap();
        let duplicate = create_path(time, RecordingOrientation::Landscape, &root).unwrap();
        assert!(duplicate.to_string_lossy().ends_with("_3840x2160_01.mov"));

        let proxy = proxy_path(&landscape).unwrap();
        assert!(
            proxy.ends_with(r"2026-01\Proxies\VRChat_2026-01-01_18-00-00.200_3840x2160_Proxy.mov"),
            "{}",
            proxy.display()
        );
        assert!(proxy.parent().unwrap().is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }
}
