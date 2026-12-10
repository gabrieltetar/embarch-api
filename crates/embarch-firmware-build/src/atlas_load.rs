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
