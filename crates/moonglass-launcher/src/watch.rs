//! File-system watchers (spec 5.1): every Steam `steamapps` folder, the Epic
//! manifests folder (or Heroic's config folders on Linux, Epic and GOG), and every ROM
//! directory. Events are debounced by 2 seconds and collapsed into a single
//! "rescan" signal. The watched folders follow the library: [`run`] brings
//! them up to date when a ROM folder is added or removed. On Windows, the
//! registry keys that list GOG, Battle.net and Store games are watched too.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use moonglass_db::Db;
use moonglass_platform::{EpicSource, GogSource};
use notify_debouncer_mini::notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult, Debouncer};
use tokio::sync::Notify;

pub const DEBOUNCE: Duration = Duration::from_secs(2);
/// The debouncer reports each path once it has been quiet for [`DEBOUNCE`],
/// checking every quarter of that, so one burst over several files can
/// arrive as two batches. The signal waits until no batch has come for this
/// long.
const SETTLE: Duration = Duration::from_millis(750);

/// Keeps the watchers alive; drop it to stop watching.
pub struct LibraryWatcher {
    debouncer: Debouncer<notify_debouncer_mini::notify::RecommendedWatcher>,
    watched: HashMap<PathBuf, RecursiveMode>,
}

impl LibraryWatcher {
    /// Watches exactly `targets`: folders that are new to it are added, and
    /// those no longer listed are let go. True if anything changed.
    pub fn sync(&mut self, targets: Vec<(PathBuf, RecursiveMode)>) -> bool {
        let mut want: HashMap<PathBuf, RecursiveMode> = HashMap::new();
        for (path, mode) in targets {
            // Listed twice: the wider mode covers both.
            let m = want.entry(path).or_insert(mode);
            if mode == RecursiveMode::Recursive {
                *m = mode;
            }
        }
        let gone: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|(p, m)| want.get(*p) != Some(*m))
            .map(|(p, _)| p.clone())
            .collect();
        let mut changed = !gone.is_empty();
        for path in gone {
            // Fails when the folder itself is gone, which ends the watch too.
            let _ = self.debouncer.watcher().unwatch(&path);
            self.watched.remove(&path);
        }
        for (path, mode) in want {
            if self.watched.contains_key(&path) {
                continue;
            }
            match self.debouncer.watcher().watch(&path, mode) {
                Ok(()) => {
                    self.watched.insert(path, mode);
                    changed = true;
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "cannot watch folder")
                }
            }
        }
        changed
    }
}

/// Folders to watch and whether to recurse into them.
pub async fn watch_targets(db: &Db) -> anyhow::Result<Vec<(PathBuf, RecursiveMode)>> {
    let mut out = Vec::new();
    if let Some(root) = crate::library::steam_root(db).await? {
        for lib in moonglass_scan::steam::library_paths(&root).unwrap_or_default() {
            // Manifests sit directly in steamapps; recursing would also
            // watch every game's files while it downloads.
            out.push((lib.join("steamapps"), RecursiveMode::NonRecursive));
        }
    }
    match moonglass_platform::epic_source() {
        Some(EpicSource::EpicManifests(dir)) => out.push((dir, RecursiveMode::NonRecursive)),
        Some(EpicSource::Heroic { installed_json, .. }) => {
            if let Some(dir) = installed_json.parent() {
                out.push((dir.to_path_buf(), RecursiveMode::NonRecursive));
            }
        }
        None => {}
    }
    // GOG on Windows, Battle.net and the Microsoft Store live in the
    // registry, watched by `moonglass_platform::watch_registry_games`.
    if let Some(GogSource::Heroic { installed_json, .. }) = moonglass_platform::gog_source() {
        if let Some(dir) = installed_json.parent() {
            out.push((dir.to_path_buf(), RecursiveMode::NonRecursive));
        }
    }
    for d in db.rom_directories().await? {
        let mode = if d.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        out.push((d.path, mode));
    }
    out.retain(|(p, _)| p.is_dir());
    Ok(out)
}

/// Watches the library's folders until the program ends. `rescan` runs after
/// each burst of changes; `folders_changed` is told when the list of folders
/// may be different (a ROM folder was added), so it applies at once.
pub async fn run<F, Fut>(db: Db, folders_changed: Arc<Notify>, rescan: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    // One signal is enough however many bursts came during a rescan.
    let files_changed = Arc::new(Notify::new());
    let signal = files_changed.clone();
    moonglass_platform::watch_registry_games(move || {
        tracing::info!("a game was installed or removed");
        signal.notify_one();
    });
    let signal = files_changed.clone();
    let mut watcher = match start(move || signal.notify_one()) {
        Ok(w) => w,
        Err(e) => return tracing::warn!("file watching unavailable: {e:#}"),
    };
    loop {
        match watch_targets(&db).await {
            Ok(targets) => {
                if watcher.sync(targets) {
                    tracing::info!(folders = watcher.watched.len(), "watching library folders");
                }
            }
            Err(e) => tracing::warn!("cannot list the folders to watch: {e:#}"),
        }
        tokio::select! {
            () = folders_changed.notified() => {}
            () = files_changed.notified() => rescan().await,
        }
    }
}

/// Starts a watcher with no folders yet ([`LibraryWatcher::sync`] sets
/// them); `on_change` runs (on its own thread) once per burst of changes.
fn start(on_change: impl Fn() + Send + 'static) -> anyhow::Result<LibraryWatcher> {
    let (batch_tx, batch_rx) = mpsc::channel::<()>();
    // Ends when the debouncer, which owns the sender, is dropped.
    std::thread::Builder::new()
        .name("moonglass-watch".into())
        .spawn(move || {
            while batch_rx.recv().is_ok() {
                loop {
                    match batch_rx.recv_timeout(SETTLE) {
                        Ok(()) => {}
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                on_change();
            }
        })?;
    let debouncer = new_debouncer(DEBOUNCE, move |res: DebounceEventResult| match res {
        Ok(events) if !events.is_empty() => {
            let _ = batch_tx.send(());
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "file watcher error"),
    })?;
    Ok(LibraryWatcher {
        debouncer,
        watched: HashMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounces_bursts_into_one_signal() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut w = start(move || {
            let _ = tx.send(());
        })
        .unwrap();
        assert!(w.sync(vec![(tmp.path().to_path_buf(), RecursiveMode::Recursive)]));
        std::thread::sleep(Duration::from_millis(200));
        for i in 0..5 {
            std::fs::write(tmp.path().join(format!("appmanifest_{i}.acf")), "x").unwrap();
        }
        rx.recv_timeout(Duration::from_secs(10))
            .expect("one signal");
        assert!(
            rx.recv_timeout(Duration::from_millis(2500)).is_err(),
            "burst collapsed"
        );
    }

    #[test]
    fn follows_the_list_of_folders() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let target = |d: &tempfile::TempDir| (d.path().to_path_buf(), RecursiveMode::Recursive);
        let (tx, rx) = mpsc::channel();
        let mut w = start(move || {
            let _ = tx.send(());
        })
        .unwrap();
        assert!(w.sync(vec![target(&a)]));
        assert!(!w.sync(vec![target(&a)]), "nothing new");
        assert!(w.sync(vec![target(&b)]), "a replaced by b");
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(a.path().join("old.iso"), "x").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_secs(4)).is_err(),
            "a is no longer watched"
        );
        std::fs::write(b.path().join("new.iso"), "x").unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("b is");
    }

    /// A ROM folder added while Moonglass runs is watched without a restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rom_folder_added_later_is_watched_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let roms = tmp.path().join("roms");
        std::fs::create_dir(&roms).unwrap();
        let (db, _) = Db::open_checked(&tmp.path().join("test.db")).await.unwrap();
        db.upsert_emulator(&moonglass_db::Emulator {
            id: "dolphin".into(),
            name: "Dolphin".into(),
            executable_path: "dolphin.exe".into(),
            launch_template: "{rom}".into(),
            file_extensions: ".iso".into(),
            folder_marker: None,
        })
        .await
        .unwrap();

        let wake = Arc::new(Notify::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run(db.clone(), wake.clone(), move || {
            let tx = tx.clone();
            async move {
                let _ = tx.send(());
            }
        }));
        tokio::time::sleep(Duration::from_millis(500)).await;

        db.add_rom_directory("d1", &roms.to_string_lossy(), "dolphin", "GameCube", true)
            .await
            .unwrap();
        wake.notify_one();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Other folders of this computer may signal too: drop those.
        while rx.try_recv().is_ok() {}
        std::fs::write(roms.join("Game.iso"), "x").unwrap();
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the new folder's change is noticed");
        task.abort();
    }
}
