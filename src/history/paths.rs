//! Locating the project's `.fermut/history.jsonl` under the project root.

use std::path::{Path, PathBuf};

/// Default history location: sibling of the cache file, anchored to the
/// project's `.fermut/` directory.
pub fn default_history_path(project_root: &Path) -> PathBuf {
    project_root.join(".fermut").join("history.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_history_path_uses_dot_fermut() {
        let p = default_history_path(Path::new("/proj"));
        assert!(p.ends_with(".fermut/history.jsonl"));
    }
}
