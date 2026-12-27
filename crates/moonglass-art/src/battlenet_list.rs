//! Battle.net's own list of installed games (Windows):
//! `C:\ProgramData\Battle.net\Agent\aggregate.json`. It names a square box
//! art image for each game on Blizzard's image host, so Battle.net games
//! get real covers without a key. (Its "logo" is the same picture, smaller,
//! not a transparent logo, so it is not used.)

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{net, ArtError};

const IMAGE_HOST: &str = "https://bnetxboxassets.akamaized.net/";

#[derive(Debug, Default, Deserialize)]
pub struct GameList {
    #[serde(default)]
    installed: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    #[serde(default)]
    product_id: String,
    #[serde(default)]
    box_art_uri: String,
}

impl GameList {
    /// Reads the list. A missing file (an older Battle.net) is an empty one.
    pub fn load(path: &Path) -> Result<Self, ArtError> {
        let raw = match std::fs::read(path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(ArtError::io(path, e)),
        };
        serde_json::from_slice(&raw).map_err(|e| ArtError::Catalog {
            store: "Battle.net",
            path: path.to_path_buf(),
            message: e.to_string(),
        })
    }

    /// The box art of the game with this product UID. Only Blizzard's own
    /// image host is followed.
    pub fn cover(&self, uid: &str) -> Option<&str> {
        self.installed
            .iter()
            .find(|e| e.product_id.eq_ignore_ascii_case(uid))
            .map(|e| e.box_art_uri.as_str())
            .filter(|u| u.starts_with(IMAGE_HOST))
    }
}

/// Downloads a cover into `dir`. `Ok(None)` when the host does not have it.
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    dir: &Path,
) -> Result<Option<PathBuf>, ArtError> {
    net::download_if_found(http, url, dir, "battlenet_cover", "webp").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_box_art() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("aggregate.json");
        std::fs::write(
            &path,
            r#"{"installed": [
                {"box_art_uri": "https://bnetxboxassets.akamaized.net/s2/box-enGB.webp",
                 "name": "StarCraft II", "product_id": "s2", "icon_index": 0},
                {"box_art_uri": "http://evil.example/box.webp", "product_id": "wow"},
                {"product_id": "d3"}
            ]}"#,
        )
        .unwrap();
        let list = GameList::load(&path).unwrap();
        assert_eq!(
            list.cover("s2"),
            Some("https://bnetxboxassets.akamaized.net/s2/box-enGB.webp")
        );
        assert_eq!(list.cover("wow"), None);
        assert_eq!(list.cover("d3"), None);
        assert_eq!(list.cover("fenris"), None);
    }

    #[test]
    fn missing_and_broken_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("aggregate.json");
        assert_eq!(GameList::load(&path).unwrap().cover("s2"), None);
        std::fs::write(&path, "{").unwrap();
        assert!(GameList::load(&path).is_err());
    }
}
