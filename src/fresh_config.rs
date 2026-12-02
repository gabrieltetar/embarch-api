use anyhow::Result;
use crate::config::Config;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

type Stamp = (Option<SystemTime>, u64);

type Slot = (Stamp, Option<PathBuf>, &'static Config);

fn stamp_of(path: &Path) -> Stamp {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.modified().ok(), meta.len()),
        Err(_) => (None, 0),
    }
}

pub fn load(path: &Path, worktree: Option<&Path>) -> Result<&'static Config> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Slot>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let stamp = stamp_of(path);
    let worktree = worktree.map(Path::to_path_buf);
    if let Some((seen, seen_worktree, config)) = cache.get(path) {
        if *seen == stamp && *seen_worktree == worktree {
            return Ok(config);
        }
    }
    let mut config = Config::load_from_path(path)?;
    if let Some(cwd) = &worktree {
        for note in crate::worktree::rebase_onto_worktree(&mut config, cwd)? {
            tracing::info!("{note}");
        }
    }
    let config: &'static Config = Box::leak(Box::new(config));
    cache.insert(path.to_path_buf(), (stamp, worktree, config));
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_text(source: &Path, variants: &[&str]) -> String {
        let mut text = format!(
            "[core]\nbase_url = \"http://127.0.0.1:1\"\ntoken = \"x\"\n\n[[projects]]\nname = \"fw\"\nsource_path = \"{}\"\nchip = \"x\"\nflash_format = \"hex\"\nbuild_command = [\"west\", \"build\"]\nartifact_path = \"build/a.hex\"\n",
            source.display()
        );
        for name in variants {
            text.push_str(&format!("\n[projects.build_variants.{name}]\ndefines = [\"X=1\"]\n"));
        }
        text
    }

    fn variant_error(config: &Config, name: &str) -> Option<String> {
        let choice = crate::resolve::BuildChoice { build_variant: Some(name), pristine: false };
        crate::resolve::resolve_build_with(config.project("fw").unwrap(), crate::resolve::Selection::default(), choice)
            .err()
            .map(|e| format!("{e:#}"))
    }

    #[test]
    fn a_variant_appended_to_the_file_is_found_by_the_next_load() {
        let dir = std::env::temp_dir().join(format!("api-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("embarch.toml");
        std::fs::write(&path, config_text(&dir, &["a"])).unwrap();

        let first = load(&path, None).unwrap();
        assert_eq!(variant_error(first, "a"), None);
        let missing = variant_error(first, "b").expect("b is not configured yet");
        assert!(missing.contains("no build variant 'b'") && missing.contains(&path.display().to_string()), "{missing}");

        std::fs::write(&path, config_text(&dir, &["a", "b"])).unwrap();
        let second = load(&path, None).unwrap();
        assert_eq!(variant_error(second, "b"), None);
        assert!(std::ptr::eq(second, load(&path, None).unwrap()), "an unchanged file is not parsed again");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
