//! Local Kokoro speech; WAV files are cached on disk and indexed in the `cache` table. The model is loaded on first use.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use loqui_g2p::OovFallback;
use loqui_kokoro::{Blend, Device, Kokoro, KokoroModel, SAMPLE_RATE};

use crate::db::Db;
use crate::db::cache::{self, Entry};
use crate::{assets, lock, recording};

/// Version part of the cache key; change it when the model or the synthesis changes.
const VERSION: &str = "kokoro-rs-1.0";

pub struct Tts {
    /// Candidate directories for `model.onnx` and `voices/`, best first.
    models: Vec<PathBuf>,
    /// Directory of the cached WAV files.
    cache: PathBuf,
    kokoro: Option<Kokoro>,
    /// Whether files without a table row were already deleted from `cache`.
    swept: bool,
}

impl Tts {
    pub fn new(models: Vec<PathBuf>, cache: PathBuf) -> Self {
        Self {
            models,
            cache,
            kokoro: None,
            swept: false,
        }
    }

    /// Returns WAV bytes, synthesising only when this text, voice and speed are not cached.
    /// The first call also deletes cache files the table does not know (left by older versions).
    pub fn speak(
        &mut self,
        db: &Mutex<Db>,
        text: &str,
        voice: &str,
        speed: f32,
    ) -> Result<Vec<u8>> {
        if !self.swept {
            self.swept = true;
            sweep(db, &self.cache);
        }
        let key = cache::key(VERSION, &[voice, &speed.to_string(), text]);
        let Self {
            models,
            cache,
            kokoro,
            ..
        } = self;
        cached(db, cache, &key, || {
            let kokoro = match kokoro {
                Some(kokoro) => kokoro,
                empty => {
                    let dir = assets::first_with(models, "model.onnx").with_context(|| {
                        format!(
                            "не найдена модель озвучки (искали: {})",
                            assets::listed(models)
                        )
                    })?;
                    let model = KokoroModel::load(&dir.join("model.onnx"), Device::Cpu, None)
                        .with_context(|| {
                            format!("не удалось загрузить модель из {}", dir.display())
                        })?;
                    empty.insert(Kokoro::new(model, dir.join("voices"), OovFallback::Neural))
                }
            };
            let voice: Blend = voice.parse()?;
            wav(&kokoro.speak(text, &voice, speed)?)
        })
    }
}

/// The WAV under `key` from the cache, or the result of `synth`, stored in `dir`.
///
/// The database lock is held only for single table calls, never during file work or `synth`.
/// A cache failure is logged and never fails the call: it only costs a new synthesis.
fn cached(
    db: &Mutex<Db>,
    dir: &Path,
    key: &str,
    synth: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let hit = lock(db).cache_get(key);
    match hit {
        Ok(Some(Entry::File { name, .. })) => {
            if let Ok(wav) = cache::file_path(dir, &name).and_then(|p| Ok(std::fs::read(p)?)) {
                return Ok(wav);
            }
            // The file is gone or the name is bad: forget the row and make it again.
            if let Err(e) = lock(db).cache_remove(key) {
                eprintln!("cache: could not drop a stale entry: {e:#}");
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("cache: lookup failed, synthesising: {e:#}"),
    }
    let wav = synth()?;
    if let Err(e) = store(db, dir, key, &wav) {
        eprintln!("cache: could not store the speech: {e:#}");
    }
    Ok(wav)
}

/// Writes the file, records it and deletes the files the new entry evicted. On failure the
/// new file is deleted.
fn store(db: &Mutex<Db>, dir: &Path, key: &str, wav: &[u8]) -> Result<()> {
    let name = format!("{key}.wav");
    let path = cache::file_path(dir, &name)?;
    std::fs::create_dir_all(dir)?;
    // Write then rename, so an interrupted write never leaves a broken cache entry.
    let partial = path.with_extension("part");
    std::fs::write(&partial, wav)?;
    std::fs::rename(&partial, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })?;
    let entry = Entry::File {
        name,
        size: u64::try_from(wav.len())?,
    };
    let evicted = lock(db).cache_put(key, &entry);
    match evicted {
        Ok(evicted) => {
            for name in evicted {
                remove_cached(dir, &name);
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

/// Deletes one cached file; a missing file is fine.
fn remove_cached(dir: &Path, name: &str) {
    let removed = cache::file_path(dir, name).and_then(|p| Ok(std::fs::remove_file(p)?));
    if let Err(e) = removed
        && !e
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("cache: could not delete {name}: {e:#}");
    }
}

/// Deletes the `.wav` files in `dir` that have no row in the table, and all `.part` files.
/// Only plain files directly in `dir` are touched.
fn sweep(db: &Mutex<Db>, dir: &Path) {
    let known = match lock(db).cache_files() {
        Ok(known) => known,
        Err(e) => {
            eprintln!("cache: sweep skipped: {e:#}");
            return;
        }
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let stray = name.ends_with(".part") || (name.ends_with(".wav") && !known.contains(name));
        if stray && entry.file_type().is_ok_and(|t| t.is_file()) {
            remove_cached(dir, name);
        }
    }
}

/// 16-bit mono PCM with a WAV header.
fn wav(samples: &[f32]) -> Result<Vec<u8>> {
    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect();
    recording::wav(&pcm, SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory in the temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("eng-tts-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A cache directory and a database, both inside one temporary directory.
    fn setup() -> (TempDir, PathBuf, Mutex<Db>) {
        let root = TempDir::new();
        let dir = root.0.join("tts");
        let db = Db::open(&root.0.join("cards.db")).unwrap();
        (root, dir, Mutex::new(db))
    }

    #[test]
    fn the_second_call_is_served_from_the_cache() {
        let (_root, dir, db) = setup();
        assert_eq!(cached(&db, &dir, "k", || Ok(vec![1, 2])).unwrap(), [1, 2]);
        let again = cached(&db, &dir, "k", || panic!("synthesised again")).unwrap();
        assert_eq!(again, [1, 2]);
    }

    #[test]
    fn a_vanished_file_is_synthesised_again() {
        let (_root, dir, db) = setup();
        cached(&db, &dir, "k", || Ok(vec![1])).unwrap();
        std::fs::remove_file(dir.join("k.wav")).unwrap();
        assert_eq!(cached(&db, &dir, "k", || Ok(vec![2])).unwrap(), [2]);
        assert_eq!(std::fs::read(dir.join("k.wav")).unwrap(), [2]);
    }

    #[test]
    fn a_cache_failure_does_not_fail_the_speech() {
        let (_root, dir, db) = setup();
        // A file where the directory should be makes storing fail.
        let blocked = _root.0.join("blocked");
        std::fs::write(&blocked, b"x").unwrap();
        assert_eq!(cached(&db, &blocked, "k", || Ok(vec![7])).unwrap(), [7]);
        // A broken table makes lookup and put fail.
        lock(&db).cache_remove("k").unwrap();
        db_break(&db);
        assert_eq!(cached(&db, &dir, "k", || Ok(vec![8])).unwrap(), [8]);
        assert!(!dir.join("k.wav").exists());
        assert!(cached(&db, &dir, "k", || anyhow::bail!("no model")).is_err());
    }

    /// Drops the `cache` table, as a damaged database would behave.
    fn db_break(db: &Mutex<Db>) {
        lock(db).drop_cache_table_for_test();
    }

    #[test]
    fn sweep_deletes_only_unknown_wav_and_part_files() {
        let (_root, dir, db) = setup();
        cached(&db, &dir, "known", || Ok(vec![1])).unwrap();
        for stray in ["old.wav", "x.part", "known.part"] {
            std::fs::write(dir.join(stray), b"x").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        std::fs::create_dir(dir.join("sub.wav")).unwrap();
        sweep(&db, &dir);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["known.wav", "notes.txt", "sub.wav"]);
    }

    #[test]
    fn removing_a_cached_file_tolerates_a_missing_or_bad_name() {
        let root = TempDir::new();
        let dir = root.0.clone();
        std::fs::write(dir.join("a.wav"), b"x").unwrap();
        remove_cached(&dir, "a.wav");
        remove_cached(&dir, "a.wav");
        remove_cached(&dir, "../a.wav");
        assert!(!dir.join("a.wav").exists());
    }
}
