//! Where local assets (the speech model, `.env`) are looked for: the app data directory first,
//! then the project root as a development fallback.

use std::path::{Path, PathBuf};

/// Directories to search, best first: the app data directory, then the project root.
pub fn search_dirs(data: &Path, root: &Path) -> Vec<PathBuf> {
    vec![data.to_path_buf(), root.to_path_buf()]
}

/// The first of `candidates` that contains `marker`, so an empty or half-copied directory is skipped.
pub fn first_with<'a>(candidates: &'a [PathBuf], marker: &str) -> Option<&'a PathBuf> {
    candidates.iter().find(|path| path.join(marker).exists())
}

/// `relative` joined to each directory, in order.
pub fn candidates(dirs: &[PathBuf], relative: &str) -> Vec<PathBuf> {
    dirs.iter().map(|dir| dir.join(relative)).collect()
}

/// The searched paths as one line for an error message.
pub fn listed(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("eng-cards-assets-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn with_marker(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("model.onnx"), b"x").unwrap();
    }

    #[test]
    fn first_with_prefers_the_earlier_one() {
        let (data, root) = (Dir::new(), Dir::new());
        let list = candidates(&search_dirs(&data.0, &root.0), "models");
        with_marker(&list[0]);
        with_marker(&list[1]);
        assert_eq!(first_with(&list, "model.onnx"), Some(&list[0]));
    }

    #[test]
    fn first_with_skips_a_dir_without_the_marker() {
        let (data, root) = (Dir::new(), Dir::new());
        let list = candidates(&search_dirs(&data.0, &root.0), "models");
        std::fs::create_dir_all(&list[0]).unwrap();
        with_marker(&list[1]);
        assert_eq!(first_with(&list, "model.onnx"), Some(&list[1]));
    }

    #[test]
    fn first_with_is_none_when_nothing_matches() {
        let (data, root) = (Dir::new(), Dir::new());
        let list = candidates(&search_dirs(&data.0, &root.0), "models");
        assert_eq!(first_with(&list, "model.onnx"), None);
    }
}
