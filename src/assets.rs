//! The painted HD art, built into the binary so an installed `hakoniwa` (e.g. from Homebrew)
//! shows it from any folder. A file on disk at the same path still wins, so the art can be
//! replaced without rebuilding.

use std::path::Path;

use image::RgbaImage;

/// Loads `path` (relative paths resolved against `base`) from disk, or else the built-in copy
/// when `path` names one of the bundled images.
pub fn load_rgba(base: &Path, path: &Path) -> Option<RgbaImage> {
    let on_disk = base.join(path);
    if on_disk.is_file() {
        if let Ok(img) = image::open(&on_disk) {
            return Some(img.to_rgba8());
        }
    }
    let bytes = bundled(path)?;
    image::load_from_memory(bytes)
        .ok()
        .map(|img| img.to_rgba8())
}

const BUNDLED: &[(&str, &[u8])] = &[
    (
        "assets/office_bg.png",
        include_bytes!("../assets/office_bg.png"),
    ),
    (
        "assets/chars/sora.png",
        include_bytes!("../assets/chars/sora.png"),
    ),
    (
        "assets/chars/mina.png",
        include_bytes!("../assets/chars/mina.png"),
    ),
    (
        "assets/chars/ren.png",
        include_bytes!("../assets/chars/ren.png"),
    ),
];

/// The built-in copy of a default asset path, if there is one.
fn bundled(path: &Path) -> Option<&'static [u8]> {
    let name = path.to_str()?.replace('\\', "/");
    let name = name.trim_start_matches("./");
    BUNDLED.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hakoniwa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bundled_art_loads_from_a_folder_without_assets() {
        let dir = empty_dir("assets_bundled");
        let bg = load_rgba(&dir, Path::new("assets/office_bg.png")).expect("built-in background");
        assert_eq!(bg.dimensions(), (960, 540));
        for id in ["sora", "mina", "ren"] {
            let sheet = load_rgba(&dir, &Path::new("assets/chars").join(format!("{id}.png")))
                .expect("built-in sprite sheet");
            assert_eq!(sheet.dimensions(), (256, 384), "{id}");
        }
        assert!(load_rgba(&dir, Path::new("assets/chars/claude.png")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_on_disk_replaces_the_bundled_art() {
        let dir = empty_dir("assets_custom");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        RgbaImage::new(4, 3)
            .save(dir.join("assets/office_bg.png"))
            .unwrap();
        let bg = load_rgba(&dir, Path::new("assets/office_bg.png")).unwrap();
        assert_eq!(bg.dimensions(), (4, 3));
        // Absolute paths are read as they are.
        let abs = dir.join("assets/office_bg.png");
        assert_eq!(
            load_rgba(Path::new("/nowhere"), &abs).unwrap().dimensions(),
            (4, 3)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
