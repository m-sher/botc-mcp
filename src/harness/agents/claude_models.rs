use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub(super) const FALLBACK: &[&str] = &[
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-sonnet-5",
    "claude-fable-5",
    "claude-haiku-4-5-20251001",
];

/// Model IDs in game results must identify a version.
pub(crate) fn valid_claude_id(id: &str) -> bool {
    id.strip_prefix("claude-").is_some_and(|suffix| {
        suffix.bytes().any(|b| b.is_ascii_digit())
            && suffix.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
    })
}

fn parse_entry(bytes: &[u8]) -> Option<(u64, Vec<String>)> {
    let data: Value = serde_json::from_slice(bytes).ok()?;
    let catalog = &data["catalog"];
    if catalog["surface"] != "cc" {
        return None;
    }
    let mut ids = Vec::new();
    for model in catalog["config"]["models"].as_array()? {
        if model["disabled"] == true || model["section"] == "deprecated" {
            continue;
        }
        if let Some(id) = model["id"].as_str() {
            if valid_claude_id(id) && !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
    }
    let fetched = data["fetchedAt"].as_u64()?;
    (!ids.is_empty()).then_some((fetched, ids))
}

fn cached_models(dir: &Path) -> Option<Vec<String>> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !name.ends_with(".json")
                || name.ends_with(".badges.json")
                || !entry.file_type().ok()?.is_file()
            {
                return None;
            }
            parse_entry(&fs::read(path).ok()?)
        })
        .max_by_key(|(time, _)| *time)
        .map(|(_, ids)| ids)
}

fn discover() -> Option<Vec<String>> {
    let root = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    cached_models(&root.join("cache/model-catalog"))
}

pub(super) fn catalog() -> (Vec<String>, bool) {
    match discover() {
        Some(ids) => (ids, true),
        None => (FALLBACK.iter().map(|id| id.to_string()).collect(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn newest_usable_catalog_preserves_order_and_excludes_unavailable_models() {
        let dir = std::env::temp_dir().join(format!("botc-catalog-{}", uuid::Uuid::new_v4()));
        assert!(cached_models(&dir).is_none());
        fs::create_dir(&dir).unwrap();
        let write = |name: &str, fetched: u64, surface: &str, models: Value| {
            let entry = json!({"fetchedAt":fetched,"catalog":{"surface":surface,"config":{"models":models}}});
            fs::write(dir.join(name), entry.to_string()).unwrap();
        };
        let other = json!([{"id":"claude-old-1"}]);
        fs::write(dir.join("broken.json"), "{").unwrap();
        write(
            "bad.json",
            8,
            "cc",
            json!([{"id":"sonnet"},{"id":"claude-sonnet-5","disabled":true}]),
        );
        write("other.json", 7, "web", other.clone());
        write("models.badges.json", 6, "cc", other.clone());
        assert!(cached_models(&dir).is_none());
        write("old.json", 1, "cc", other);
        write(
            "new.json",
            2,
            "cc",
            json!([
                {"id":"claude-opus-6"}, {"id":"claude-opus-6"},
                {"id":"claude-bad-6\n"}, {"id":"claude-old-2","section":"deprecated"},
                {"id":"claude-sonnet-6","disabled":true}, {"id":"claude-haiku-6-1"}
            ]),
        );
        assert_eq!(
            cached_models(&dir).unwrap(),
            ["claude-opus-6", "claude-haiku-6-1"]
        );
        fs::remove_dir_all(dir).unwrap();
        assert!(FALLBACK.iter().all(|id| valid_claude_id(id)));
    }
}
