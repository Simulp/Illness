use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

const DEBOUNCE: Duration = Duration::from_millis(75);

/// Owns the native directory watch and its callback worker.
pub struct ConfigWatcher {
    watcher: Option<RecommendedWatcher>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ConfigWatcher {
    pub fn new(
        path: &Path,
        mut on_change: impl FnMut(PathBuf) + Send + 'static,
    ) -> Result<ConfigWatcher> {
        let callback_path = path.to_path_buf();
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .context("resolving current directory for config watcher")?
                .join(path)
        };
        let file_name = absolute
            .file_name()
            .context("config path must name a file")?
            .to_os_string();
        let parent = absolute
            .parent()
            .context("config path must have a parent directory")?;
        let watched_parent = parent
            .canonicalize()
            .with_context(|| format!("resolving config directory {}", parent.display()))?;
        let watched_path = watched_parent.join(file_name);
        let initial_state = ConfigState::read(&watched_path);

        let (sender, receiver) = mpsc::channel();
        let event_path = watched_path.clone();
        let reconcile = sender.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            if event.paths.iter().any(|path| path == &event_path) {
                // The receiver also owns callback dispatch, so a slow UI event
                // handler cannot block notify's own platform thread.
                let _ = sender.send(());
            }
        })
        .context("creating config filesystem watcher")?;
        watcher
            .watch(&watched_parent, RecursiveMode::NonRecursive)
            .with_context(|| format!("watching config directory {}", watched_parent.display()))?;

        let state_path = watched_path;
        let worker = std::thread::Builder::new()
            .name("illness-config-watch".to_string())
            .spawn(move || {
                let mut previous = initial_state;
                let mut pending = false;
                loop {
                    if !pending {
                        match receiver.recv() {
                            Ok(()) => pending = true,
                            Err(_) => break,
                        }
                    }

                    match receiver.recv_timeout(DEBOUNCE) {
                        Ok(()) => {}
                        Err(RecvTimeoutError::Timeout) => {
                            pending = false;
                            let current = ConfigState::read(&state_path);
                            if current != previous {
                                previous = current;
                                on_change(callback_path.clone());
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .context("spawning config watcher worker")?;

        // Reconcile a modification that raced with native watch registration.
        // An unchanged snapshot is filtered out by the worker.
        let _ = reconcile.send(());
        Ok(Self {
            watcher: Some(watcher),
            worker: Some(worker),
        })
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        // Closing notify first disconnects the worker after any active callback.
        // Joining guarantees no detached callback can outlive its owner.
        drop(self.watcher.take());
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != std::thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigState {
    Missing,
    Contents(Vec<u8>),
    Unreadable(std::io::ErrorKind),
}

impl ConfigState {
    fn read(path: &Path) -> Self {
        const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.len() > MAX_CONFIG_BYTES
        {
            return Self::Unreadable(std::io::ErrorKind::InvalidData);
        }
        match std::fs::read(path) {
            Ok(contents) => Self::Contents(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(error) => Self::Unreadable(error.kind()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::ConfigWatcher;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "illness-watch-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create isolated watcher directory");
        dir
    }

    #[test]
    fn rename_signals_once_and_unchanged_content_does_not_notify() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let replacement = dir.join("replacement.toml");
        let original = "font_size = 12.0\n";
        let changed = "font_size = 18.0\n";
        std::fs::write(&path, original).expect("write original config");

        let (sender, receiver) = mpsc::channel();
        let watcher = ConfigWatcher::new(&path, move |changed_path| {
            sender.send(changed_path).expect("deliver change");
        })
        .expect("watch config parent");

        std::fs::write(&replacement, changed).expect("write replacement");
        std::fs::rename(&replacement, &path).expect("atomically replace config");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("rename notification"),
            path
        );
        assert!(
            receiver.recv_timeout(Duration::from_millis(300)).is_err(),
            "one replacement must coalesce to one notification"
        );

        std::fs::write(&path, changed).expect("rewrite unchanged bytes");
        assert!(
            receiver.recv_timeout(Duration::from_millis(300)).is_err(),
            "unchanged content must not reload the config"
        );

        let second_change = "font_size = 20.0\n";
        std::fs::write(&path, second_change).expect("write changed config");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("subsequent change notification"),
            path
        );
        assert_eq!(
            crate::Config::try_load_from(&path)
                .expect("valid changed config")
                .font_size,
            20.0
        );

        drop(watcher);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn removal_and_recreation_signal_without_replacing_live_config() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        std::fs::write(&path, "font_size = 17.0\n").expect("write original config");
        let live = crate::Config::try_load_from(&path).expect("load original config");
        let (sender, receiver) = mpsc::channel();
        let watcher = ConfigWatcher::new(&path, move |changed_path| {
            sender.send(changed_path).expect("deliver change");
        })
        .expect("watch config parent");

        std::fs::remove_file(&path).expect("remove watched config");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("removal notification"),
            path
        );
        assert!(crate::Config::try_load_from(&path).is_err());
        assert_eq!(
            live.font_size, 17.0,
            "failed reload cannot mutate live state"
        );

        std::fs::write(&path, "font_size = 22.0\n").expect("recreate watched config");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("recreation notification"),
            path
        );
        assert_eq!(
            crate::Config::try_load_from(&path)
                .expect("load recreated config")
                .font_size,
            22.0
        );

        drop(watcher);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_waits_for_an_active_callback() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        std::fs::write(&path, "font_size = 12.0\n").expect("write original config");
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let watcher = ConfigWatcher::new(&path, move |_| {
            entered_sender.send(()).expect("report callback entry");
            release_receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("release active callback");
        })
        .expect("watch config parent");
        std::fs::write(&path, "font_size = 18.0\n").expect("change watched config");
        entered_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("start changed-config callback");

        let (dropped_sender, dropped_receiver) = mpsc::channel();
        let dropper = std::thread::spawn(move || {
            drop(watcher);
            dropped_sender.send(()).expect("report watcher drop");
        });
        let returned_before_callback = dropped_receiver
            .recv_timeout(Duration::from_millis(150))
            .is_ok();
        release_sender.send(()).expect("release callback");
        if !returned_before_callback {
            dropped_receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("finish watcher drop");
        }
        dropper.join().expect("join watcher dropper");
        assert!(
            !returned_before_callback,
            "dropping the owner must not detach an in-flight callback"
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
