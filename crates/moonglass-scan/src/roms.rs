//! ROM directories (spec 2, "Emulated ROMs").
//!
//! Rules:
//! * one entry per `.m3u` playlist; the discs it lists are hidden;
//! * a `.cue` sheet hides the `.bin` files it references;
//! * a playlist or sheet the profile does not accept hides nothing: it has
//!   no entry of its own to stand for the files;
//! * folder-based games are found by the profile's marker, a path relative
//!   to the game folder (`PS3_GAME/USRDIR/EBOOT.BIN` for RPCS3). The folder
//!   becomes the entry and is not searched further;
//! * a Wii U game dumped as a folder is found by its program
//!   (`<game>/code/*.rpx`) and named after the folder; installed updates
//!   and add-on content are left out.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use moonglass_core::{GameId, Source};
use walkdir::WalkDir;

use crate::{read_to_string, Normalizer, ScanError, ScannedGame};

/// A registered ROM directory joined with its emulator profile's scanning
/// rules.
#[derive(Debug, Clone)]
pub struct RomDirectory {
    pub id: String,
    pub path: PathBuf,
    pub platform: String,
    pub recursive: bool,
    /// Accepted extensions as stored in the profile: ".iso,.rvz" or "iso".
    pub extensions: Vec<String>,
    pub folder_marker: Option<String>,
}

/// Parses the profile's `file_extensions` column (".iso,.rvz,.gcm").
pub fn parse_extensions(s: &str) -> Vec<String> {
    s.split(',')
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

fn ext_lower(p: &Path) -> Option<String> {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
}

/// Files referenced by a playlist or cue sheet, resolved against its folder.
fn referenced_files(sheet: &Path, kind: &str) -> Vec<PathBuf> {
    let Ok(text) = read_to_string(sheet) else {
        return Vec::new();
    };
    let base = sheet.parent().unwrap_or(Path::new(""));
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if kind == "m3u" {
                // Lines are paths; `#` starts a comment or directive.
                (!line.is_empty() && !line.starts_with('#')).then(|| line.to_string())
            } else {
                // FILE "Track 01.bin" BINARY
                let rest = line
                    .strip_prefix("FILE ")
                    .or_else(|| line.strip_prefix("file "))?;
                let rest = rest.trim();
                if let Some(q) = rest.strip_prefix('"') {
                    q.split('"').next().map(str::to_string)
                } else {
                    rest.split_whitespace().next().map(str::to_string)
                }
            }
        })
        .map(|name| base.join(name))
        .collect()
}

/// The text of each `[tag]` in a file name.
fn bracket_tags(stem: &str) -> impl Iterator<Item = &str> {
    stem.split('[')
        .skip(1)
        .filter_map(|s| s.split_once(']'))
        .map(|(tag, _)| tag.trim())
}

/// Whether a dump's name says it is an update or add-on content rather than
/// a game. Switch dumps carry the title ID in brackets: a game's ends in `000`.
fn is_addon(stem: &str) -> bool {
    bracket_tags(stem).any(|tag| {
        let is_title_id = tag.len() == 16 && tag.bytes().all(|b| b.is_ascii_hexdigit());
        (is_title_id && !tag.ends_with("000"))
            || ["UPD", "UPDATE", "DLC"]
                .iter()
                .any(|t| tag.eq_ignore_ascii_case(t))
    })
}

/// What a Wii U program file stands for.
#[derive(Debug, PartialEq, Eq)]
enum WiiU {
    /// A program by itself (homebrew).
    Loose,
    /// The game in this folder, with this title.
    Game(PathBuf, String),
    /// An update or add-on content.
    Addon,
}

/// The text of the first `<tag …>` element in one of the console's XML
/// files, which are flat lists of values.
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let mut rest = xml;
    loop {
        let at = rest.find(&format!("<{tag}"))? + 1 + tag.len();
        rest = &rest[at..];
        // Not a longer name that starts the same (`longname_en_x`).
        if rest.starts_with(|c: char| c == '>' || c.is_whitespace()) {
            break;
        }
    }
    let (attributes, rest) = rest.split_once('>')?;
    if attributes.ends_with('/') {
        return None;
    }
    let text = rest.split('<').next()?;
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    // Long names are broken over two lines for the console's menu.
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// Looks at the folder around an `.rpx`: `<game>/code/x.rpx`, with the
/// game's names and title ID in `<game>/meta/meta.xml`.
fn wii_u_program(rpx: &Path) -> WiiU {
    let code = rpx.parent();
    let in_code = code
        .and_then(Path::file_name)
        .is_some_and(|n| n.eq_ignore_ascii_case("code"));
    let Some(game) = code.filter(|_| in_code).and_then(Path::parent) else {
        return WiiU::Loose;
    };
    let meta = read_to_string(&game.join("meta").join("meta.xml")).unwrap_or_default();
    let folder = game
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // The first half of a title ID says what it is: 00050000 is a game,
    // 0005000E an update, 0005000C add-on content.
    let kind = xml_text(&meta, "title_id").map(|id| id.to_ascii_uppercase());
    let addon = |id: &str| id.starts_with("0005000E") || id.starts_with("0005000C");
    if kind.as_deref().is_some_and(addon) {
        return WiiU::Addon;
    }
    if kind.is_none() && is_addon(&folder) {
        return WiiU::Addon;
    }
    // A game installed in Cemu sits in a folder named by its ID.
    let by_id = folder.len() == 8 && folder.bytes().all(|b| b.is_ascii_hexdigit());
    let title = by_id
        .then(|| xml_text(&meta, "longname_en"))
        .flatten()
        .unwrap_or_else(|| clean_title(&folder));
    WiiU::Game(game.to_path_buf(), title)
}

/// A title from a file name: the tags at its end are dropped, as in
/// `Hades [0100535012974000][v0]` or `Chrono Trigger (USA) (Rev 1)`. Disc
/// numbers stay, so the discs of one game can be told apart.
fn clean_title(stem: &str) -> String {
    let mut title = stem.trim_end();
    loop {
        let open = match title.chars().last() {
            Some(']') => '[',
            Some(')') => '(',
            _ => break,
        };
        let Some(at) = title.rfind(open) else { break };
        let tag = title[at + 1..title.len() - 1].trim().to_ascii_lowercase();
        if tag.starts_with("disc") || tag.starts_with("disk") {
            break;
        }
        title = title[..at].trim_end();
    }
    if title.is_empty() { stem } else { title }.to_string()
}

pub fn scan(dir: &RomDirectory, normalize: Normalizer<'_>) -> Result<Vec<ScannedGame>, ScanError> {
    std::fs::read_dir(&dir.path).map_err(|e| ScanError::io(&dir.path, e))?;

    let mut candidates: Vec<PathBuf> = Vec::new();
    // Wii U game folders: the program to start and the title, by folder.
    let mut wii_u: BTreeMap<PathBuf, (PathBuf, String)> = BTreeMap::new();
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut hidden: HashSet<String> = HashSet::new();

    let mut walk = WalkDir::new(&dir.path).follow_links(true).min_depth(1);
    if !dir.recursive {
        walk = walk.max_depth(1);
    }
    let mut it = walk.into_iter();
    while let Some(entry) = it.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "skipping unreadable entry in ROM directory");
                continue;
            }
        };
        let path = entry.path();
        if entry.file_type().is_dir() {
            if let Some(marker) = &dir.folder_marker {
                if path.join(marker).is_file() {
                    folders.push(path.to_path_buf());
                    it.skip_current_dir();
                }
            }
            continue;
        }
        let Some(ext) = ext_lower(path) else { continue };
        if (ext == "m3u" || ext == "cue") && dir.extensions.contains(&ext) {
            for f in referenced_files(path, &ext) {
                hidden.insert(normalize(&f));
            }
        }
        if ext == "rpx" && dir.extensions.contains(&ext) {
            match wii_u_program(path) {
                WiiU::Loose => candidates.push(path.to_path_buf()),
                WiiU::Addon => {}
                // One entry per game, whatever order its files come in.
                WiiU::Game(folder, title) => {
                    let entry = wii_u
                        .entry(folder)
                        .or_insert_with(|| (path.to_path_buf(), title));
                    if path < entry.0.as_path() {
                        entry.0 = path.to_path_buf();
                    }
                }
            }
            continue;
        }
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        if dir.extensions.contains(&ext) && !(ext == "nsp" && is_addon(&stem)) {
            candidates.push(path.to_path_buf());
        }
    }

    let make = |path: &Path, title: String| {
        let normalized = normalize(path);
        ScannedGame {
            id: GameId::rom(&normalized),
            title,
            source: Source::Rom,
            source_id: None,
            launch_target: Some(path.to_string_lossy().into_owned()),
            install_dir: None,
            rom_directory_id: Some(dir.id.clone()),
            platform: Some(dir.platform.clone()),
            last_played_hint: None,
        }
    };

    let mut games: Vec<ScannedGame> = candidates
        .iter()
        .filter(|p| !hidden.contains(&normalize(p)))
        .map(|p| {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            make(p, clean_title(&stem))
        })
        .collect();
    games.extend(wii_u.into_values().map(|(rpx, title)| make(&rpx, title)));
    games.extend(folders.iter().map(|p| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        make(p, clean_title(&name))
    }));
    Ok(games)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn norm(p: &Path) -> String {
        // Tests only need a stable key; real normalization lives in the
        // platform layer.
        p.to_string_lossy().replace('\\', "/").to_lowercase()
    }

    fn touch(p: &Path, content: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn titles(dir: &RomDirectory) -> Vec<String> {
        let mut t: Vec<_> = scan(dir, &norm)
            .unwrap()
            .into_iter()
            .map(|g| g.title)
            .collect();
        t.sort();
        t
    }

    #[test]
    fn playlists_cues_and_extensions() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        touch(
            &r.join("FF7/Final Fantasy VII.m3u"),
            "# discs\nFF7 (Disc 1).cue\nFF7 (Disc 2).cue\n",
        );
        touch(
            &r.join("FF7/FF7 (Disc 1).cue"),
            "FILE \"FF7 (Disc 1).bin\" BINARY\n",
        );
        touch(&r.join("FF7/FF7 (Disc 1).bin"), "");
        touch(
            &r.join("FF7/FF7 (Disc 2).cue"),
            "FILE \"FF7 (Disc 2).bin\" BINARY\n",
        );
        touch(&r.join("FF7/FF7 (Disc 2).bin"), "");
        touch(
            &r.join("Crash.CUE"),
            "FILE \"Crash (Track 1).bin\" BINARY\nFILE \"Crash (Track 2).bin\" BINARY\n",
        );
        touch(&r.join("Crash (Track 1).bin"), "");
        touch(&r.join("Crash (Track 2).bin"), "");
        touch(&r.join("Spyro.chd"), "");
        touch(&r.join("notes.txt"), "");

        let dir = RomDirectory {
            id: "d1".into(),
            path: r.to_path_buf(),
            platform: "PlayStation".into(),
            recursive: true,
            extensions: parse_extensions(".m3u,.cue,.bin,.chd"),
            folder_marker: None,
        };
        assert_eq!(titles(&dir), ["Crash", "Final Fantasy VII", "Spyro"]);

        let flat = RomDirectory {
            recursive: false,
            ..dir.clone()
        };
        assert_eq!(titles(&flat), ["Crash", "Spyro"]);

        let g = scan(&dir, &norm)
            .unwrap()
            .into_iter()
            .find(|g| g.title == "Spyro")
            .unwrap();
        assert_eq!(g.platform.as_deref(), Some("PlayStation"));
        assert_eq!(g.rom_directory_id.as_deref(), Some("d1"));
        assert!(g.id.as_str().starts_with("rom:"));
        assert_eq!(PathBuf::from(g.launch_target.unwrap()), r.join("Spyro.chd"));
    }

    #[test]
    fn sheets_the_profile_does_not_accept_hide_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        touch(&r.join("RE4.m3u"), "RE4 (Disc 1).rvz\nRE4 (Disc 2).rvz\n");
        touch(&r.join("RE4 (Disc 1).rvz"), "");
        touch(&r.join("RE4 (Disc 2).rvz"), "");
        touch(&r.join("Ico.cue"), "FILE \"Ico.bin\" BINARY\n");
        touch(&r.join("Ico.bin"), "");
        let dir = |extensions: &str| RomDirectory {
            id: "d4".into(),
            path: r.to_path_buf(),
            platform: "X".into(),
            recursive: true,
            extensions: parse_extensions(extensions),
            folder_marker: None,
        };
        assert_eq!(
            titles(&dir(".rvz,.bin")),
            ["Ico", "RE4 (Disc 1)", "RE4 (Disc 2)"]
        );
        assert_eq!(titles(&dir(".rvz,.bin,.m3u,.cue")), ["Ico", "RE4"]);
    }

    #[test]
    fn folder_games() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        touch(
            &r.join("Demon's Souls [BLUS30443]/PS3_GAME/USRDIR/EBOOT.BIN"),
            "",
        );
        touch(
            &r.join("Demon's Souls [BLUS30443]/PS3_GAME/USRDIR/data.pkg"),
            "",
        );
        touch(&r.join("Loose/thing.pkg"), "");
        let dir = RomDirectory {
            id: "d2".into(),
            path: r.to_path_buf(),
            platform: "PS3".into(),
            recursive: true,
            extensions: parse_extensions(".pkg"),
            folder_marker: Some("PS3_GAME/USRDIR/EBOOT.BIN".into()),
        };
        // The game folder is one entry; files inside it are not scanned.
        assert_eq!(titles(&dir), ["Demon's Souls", "thing"]);
    }

    #[test]
    fn switch_games_without_their_updates_and_add_ons() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        for name in [
            "Hades [0100535012974000][v0].nsp",
            "Hades [0100535012974800][v196608].nsp",
            "Hades [0100535012975001][v0].nsp",
            "Celeste [UPD].nsp",
            "Celeste.xci",
            "Tetris (World) (En,Ja).nsp",
        ] {
            touch(&r.join(name), "");
        }
        let dir = RomDirectory {
            id: "d3".into(),
            path: r.to_path_buf(),
            platform: "Switch".into(),
            recursive: true,
            extensions: parse_extensions(".nsp,.xci,.nro"),
            folder_marker: None,
        };
        assert_eq!(titles(&dir), ["Celeste", "Hades", "Tetris"]);
    }

    #[test]
    fn wii_u_games() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        let meta = |id: &str, name: &str| {
            format!(
                "<?xml version=\"1.0\"?>\n<menu type=\"complex\" access=\"777\">\n  \
                 <title_id type=\"hexBinary\" length=\"8\">{id}</title_id>\n  \
                 <longname_ja type=\"string\" length=\"512\"></longname_ja>\n  \
                 <longname_en type=\"string\" length=\"512\">{name}</longname_en>\n</menu>"
            )
        };
        // Archives and disc images.
        touch(&r.join("Pikmin 3 (USA).wua"), "");
        touch(&r.join("Splatoon.wux"), "");
        // Dumped as a folder, with a second program and data files.
        touch(&r.join("Mario Kart 8 [AMKP01]/code/Turbo.rpx"), "");
        touch(&r.join("Mario Kart 8 [AMKP01]/code/Zz.rpx"), "");
        touch(&r.join("Mario Kart 8 [AMKP01]/content/a.iso.bin"), "");
        // Installed in Cemu: the folder is an ID, the name is in meta.xml.
        let title = r.join("mlc01/usr/title");
        for (kind, id) in [("00050000", "101c9500"), ("0005000e", "101c9500")] {
            touch(&title.join(kind).join(id).join("code/U-King.rpx"), "");
            touch(
                &title.join(kind).join(id).join("meta/meta.xml"),
                &meta(
                    &format!("{kind}{id}").to_uppercase(),
                    "The Legend of Zelda\nBreath of the Wild &amp; more",
                ),
            );
        }
        // An update without its meta.xml, and homebrew.
        touch(&r.join("Splatoon [UPDATE]/code/Gambit.rpx"), "");
        touch(&r.join("homebrew.rpx"), "");
        let dir = RomDirectory {
            id: "d5".into(),
            path: r.to_path_buf(),
            platform: "Wii U".into(),
            recursive: true,
            extensions: parse_extensions(".wua,.wud,.wux,.wuhb,.rpx,.iso"),
            folder_marker: None,
        };
        assert_eq!(
            titles(&dir),
            [
                "Mario Kart 8",
                "Pikmin 3",
                "Splatoon",
                "The Legend of Zelda Breath of the Wild & more",
                "homebrew"
            ]
        );
        let kart = scan(&dir, &norm)
            .unwrap()
            .into_iter()
            .find(|g| g.title == "Mario Kart 8")
            .unwrap();
        assert!(kart.launch_target.unwrap().ends_with("Turbo.rpx"));
    }

    #[test]
    fn xml_values() {
        assert_eq!(
            xml_text("<a_b>x</a_b><a t=\"1\"> y </a>", "a").as_deref(),
            Some("y")
        );
        assert_eq!(xml_text("<a></a>", "a"), None);
        assert_eq!(xml_text("<a/><b>x</b>", "a"), None);
        assert_eq!(xml_text("", "a"), None);
    }

    #[test]
    fn titles_lose_their_trailing_tags() {
        assert_eq!(
            clean_title("Chrono Trigger (USA) (Rev 1)"),
            "Chrono Trigger"
        );
        assert_eq!(clean_title("FF7 (Disc 1)"), "FF7 (Disc 1)");
        assert_eq!(clean_title("[BLUS30443]"), "[BLUS30443]");
        assert_eq!(clean_title("Odd ) name"), "Odd ) name");
    }

    #[test]
    fn extensions_parse() {
        assert_eq!(parse_extensions(".iso, .RVZ,gcm,,"), ["iso", "rvz", "gcm"]);
    }

    #[test]
    fn missing_directory_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = RomDirectory {
            id: "x".into(),
            path: tmp.path().join("gone"),
            platform: "X".into(),
            recursive: true,
            extensions: vec!["iso".into()],
            folder_marker: None,
        };
        assert!(scan(&dir, &norm).is_err());
    }
}
