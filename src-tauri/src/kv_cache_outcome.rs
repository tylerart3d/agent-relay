//! What the external cache adapter last did for each profile. Reports only
//! outcomes and times: never prompts, token content or paths.
use crate::domain::ModelProfile;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CacheOutcome {
    /// `saved`, `kept` (nothing new; the earlier snapshot is still valid),
    /// `skipped`, `failed` or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_at_ms: Option<u64>,
    /// `restored`, `none`, `failed` or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_at_ms: Option<u64>,
}

impl CacheOutcome {
    /// A save since `started_ms` left a snapshot the next load can restore.
    pub fn restorable_since(&self, started_ms: u64) -> bool {
        matches!(self.save.as_deref(), Some("saved" | "kept"))
            && self.save_at_ms.is_some_and(|at| at >= started_ms)
    }

    /// Drop values outside the fixed vocabulary; the file is external input.
    fn bounded(mut self) -> Self {
        let known = |value: &Option<String>, allowed: &[&str]| {
            value.as_deref().is_some_and(|v| allowed.contains(&v))
        };
        if !known(&self.save, &["saved", "kept", "skipped", "failed", "off"]) {
            self.save = None;
            self.save_at_ms = None;
        }
        if !known(&self.restore, &["restored", "none", "failed", "off"]) {
            self.restore = None;
            self.restore_at_ms = None;
        }
        self
    }
}

/// `~/.agentrelay/kv-cache-outcomes`, written by `runtime-cache/strata_cache.py` and `llama_cache.py`.
fn directory() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(
        Path::new(&home)
            .join(".agentrelay")
            .join("kv-cache-outcomes"),
    )
}

fn read_from(directory: &Path, model: &str) -> Option<CacheOutcome> {
    let path = directory.join(format!("{}.json", urlencoding::encode(model)));
    if std::fs::metadata(&path).ok()?.len() > 4096 {
        return None;
    }
    serde_json::from_slice::<CacheOutcome>(&std::fs::read(path).ok()?)
        .ok()
        .map(CacheOutcome::bounded)
}

pub fn read(model: &str) -> Option<CacheOutcome> {
    read_from(&directory()?, model)
}

pub fn read_all(models: &[ModelProfile]) -> BTreeMap<String, CacheOutcome> {
    let Some(directory) = directory().filter(|d| d.is_dir()) else {
        return BTreeMap::new();
    };
    models
        .iter()
        .filter_map(|m| Some((m.id.clone(), read_from(&directory, &m.id)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_are_bounded_and_only_a_fresh_save_counts() {
        let directory =
            std::env::temp_dir().join(format!("relay-outcome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let write = |text: &str| std::fs::write(directory.join("qwen.json"), text).unwrap();
        assert_eq!(read_from(&directory, "qwen"), None);
        write("not json");
        assert_eq!(read_from(&directory, "qwen"), None);
        write(r#"{"save":"some text","save_at_ms":9,"restore":"restored","restore_at_ms":5}"#);
        let outcome = read_from(&directory, "qwen").unwrap();
        assert_eq!((outcome.save.as_deref(), outcome.save_at_ms), (None, None));
        assert_eq!(outcome.restore.as_deref(), Some("restored"));
        for (save, expected) in [
            ("saved", true),
            ("kept", true),
            ("skipped", false),
            ("failed", false),
        ] {
            write(&format!(r#"{{"save":"{save}","save_at_ms":100}}"#));
            let outcome = read_from(&directory, "qwen").unwrap();
            assert_eq!(outcome.restorable_since(100), expected);
            assert!(
                !outcome.restorable_since(101),
                "an older save does not count"
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
