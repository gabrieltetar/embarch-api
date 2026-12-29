use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const ATLAS_BIN_ENV: &str = "EMBARCH_ATLAS_BIN";
pub const ATLAS_BIN: &str = "embarch-atlas";

pub fn atlas_dir_for(source: &Path) -> Option<PathBuf> {
    source
        .ancestors()
        .map(|dir| dir.join("embarch").join("atlas"))
        .find(|candidate| candidate.join("atlas.toml").is_file())
}

/// The output folder of a `static` project's build: the nearest one above the
/// artifact holding a `CMakeCache.txt` (west's default `build/`), else the
/// artifact's own. `None` for an artifact outside `source` or right at its
/// top, where no folder is the build's own.
pub fn static_build_dir(source: &Path, artifact: &Path) -> Option<PathBuf> {
    let source = source.canonicalize().ok()?;
    let artifact = artifact.canonicalize().ok()?;
    let dir = artifact.parent()?;
    let inside = |d: &&Path| d.starts_with(&source) && *d != source;
    dir.ancestors()
        .take_while(inside)
        .find(|d| d.join("CMakeCache.txt").is_file())
        .or_else(|| Some(dir).filter(inside))
        .map(Path::to_path_buf)
}

/// Leaves the record the atlas asks of a build folder in a `static`
/// project's, whose log and own record lie in the temp directory (decision
/// 102), and returns that folder. Nothing is written for a tree without an
/// atlas.
pub fn record_static(
    source: &Path,
    artifact: &Path,
    command: &[String],
    finished_at: u64,
) -> Option<PathBuf> {
    let atlas = atlas_dir_for(source)?;
    let dir = static_build_dir(source, artifact)?;
    // `<fw>/embarch/atlas`: the atlas compares the tree, not the folder the
    // command ran in.
    let tree = atlas.parent()?.parent()?;
    let record = serde_json::json!({
        "success": true,
        "memory": {},
        "finished_at": finished_at,
        "source_dir": tree,
        "command": command.join(" "),
    });
    let path = dir.join(crate::build::RECORD_NAME);
    match std::fs::write(&path, format!("{record}\n")) {
        Ok(()) => Some(dir),
        Err(e) => {
            tracing::warn!("no record for the atlas at {}: {e}", path.display());
            None
        }
    }
}

pub fn atlas_bin() -> PathBuf {
    std::env::var_os(ATLAS_BIN_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(ATLAS_BIN))
}

pub fn queue(source: &Path, build_dir: &Path) -> Option<String> {
    queue_with(&atlas_bin(), source, build_dir)
}

pub fn queue_with(bin: &Path, source: &Path, build_dir: &Path) -> Option<String> {
    let atlas = atlas_dir_for(source)?;
    let mut cmd = Command::new(bin);
    cmd.arg("--atlas-dir")
        .arg(&atlas)
        .arg("load")
        .arg("--build-dir")
        .arg(build_dir)
        .current_dir(source)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Some(format!(
                "queued: {} loads {} into {}",
                bin.display(),
                build_dir.display(),
                atlas.display()
            ))
        }
        Err(e) => Some(format!("not started: {}: {e}", bin.display())),
    }
}
