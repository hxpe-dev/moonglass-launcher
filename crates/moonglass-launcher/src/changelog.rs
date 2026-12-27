//! The changelog (spec 4.5): `CHANGELOG.md`, built into the program so it is
//! there without a connection. Shown once after an update, and any time from
//! Settings → System → What's new.

use crate::update::Version;

const TEXT: &str = include_str!("../../../CHANGELOG.md");

/// The version that last ran with this library, to tell an update.
pub const SETTING_LAST_VERSION: &str = "last_version";

/// One version's changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// "0.1.0-beta.3".
    pub version: String,
    /// As written in the file; may be empty.
    pub date: String,
    pub changes: Vec<String>,
}

/// Every released version, newest first.
pub fn all() -> Vec<Entry> {
    parse(TEXT)
}

/// Versions are `## <version> (<date>)` headings and changes are `- ` items,
/// which may continue on indented lines. Anything else, `## Unreleased` with
/// its items included, is left out.
fn parse(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    // Inside a version's part.
    let mut open = false;
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let (version, date) = heading.split_once(' ').unwrap_or((heading, ""));
            open = Version::parse(version).is_some();
            if open {
                out.push(Entry {
                    version: version.to_string(),
                    date: date.trim().trim_matches(['(', ')']).to_string(),
                    changes: Vec::new(),
                });
            }
        } else if let Some(entry) = out.last_mut().filter(|_| open) {
            if let Some(change) = line.strip_prefix("- ") {
                entry.changes.push(change.trim().to_string());
            } else if line.starts_with("  ") && !line.trim().is_empty() {
                if let Some(last) = entry.changes.last_mut() {
                    last.push(' ');
                    last.push_str(line.trim());
                }
            }
        }
    }
    out
}

/// What to show when `current` starts for the first time on a library last
/// used by `previous`. `previous` is `None` for a library from before
/// versions were recorded: then only the current version's changes are
/// known to be new. Empty when this is not an update.
pub fn news(entries: Vec<Entry>, previous: Option<&str>, current: &str) -> Vec<Entry> {
    let Some(current) = Version::parse(current) else {
        return Vec::new();
    };
    let previous = previous.and_then(Version::parse);
    entries
        .into_iter()
        .filter(|e| {
            Version::parse(&e.version).is_some_and(|v| match &previous {
                Some(p) => v > *p && v <= current,
                None => v == current,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Changelog\n\nIntro.\n- not a change\n\n## Unreleased\n\n- Soon\n\n\
        ## 0.2.0 (2027-01-31)\n\n- One\r\n- Two goes\n  on here\n\n## 0.1.0-beta.10\n- Ten\n\n\
        ## 0.1.0-beta.9 (2026-12-01)\n- Nine\n";

    fn versions(e: &[Entry]) -> Vec<&str> {
        e.iter().map(|e| e.version.as_str()).collect()
    }

    #[test]
    fn reads_released_versions_only() {
        let e = parse(SAMPLE);
        assert_eq!(versions(&e), ["0.2.0", "0.1.0-beta.10", "0.1.0-beta.9"]);
        assert_eq!(e[0].date, "2027-01-31");
        assert_eq!(e[0].changes, ["One", "Two goes on here"]);
        assert_eq!(e[1].date, "");
    }

    #[test]
    fn shows_what_is_new_since_the_last_version() {
        let news = |prev, cur| {
            let e = news(parse(SAMPLE), prev, cur);
            e.into_iter().map(|e| e.version).collect::<Vec<_>>()
        };
        assert_eq!(news(Some("0.1.0-beta.10"), "0.2.0"), ["0.2.0"]);
        // Several versions skipped.
        assert_eq!(
            news(Some("0.1.0-beta.8"), "0.2.0"),
            ["0.2.0", "0.1.0-beta.10", "0.1.0-beta.9"]
        );
        // The same version again, or an older one.
        assert!(news(Some("0.2.0"), "0.2.0").is_empty());
        assert!(news(Some("0.2.0"), "0.1.0-beta.10").is_empty());
        // Never recorded, or unreadable.
        assert_eq!(news(None, "0.1.0-beta.10"), ["0.1.0-beta.10"]);
        assert_eq!(news(Some("?"), "0.2.0"), ["0.2.0"]);
    }

    /// Releasing without writing the changelog fails here.
    #[test]
    fn the_current_version_has_its_part() {
        let all = all();
        let e = all.first().expect("a released version");
        assert_eq!(e.version, crate::update::CURRENT, "newest version first");
        assert!(all.iter().all(|e| !e.changes.is_empty()));
    }
}
