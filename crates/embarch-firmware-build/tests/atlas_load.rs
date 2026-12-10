#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use embarch_firmware_build::atlas_load::{atlas_dir_for, queue_with};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::temp_dir().join(format!("atlas-load-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tree(tag: &str) -> (Tmp, PathBuf, PathBuf) {
    let tmp = Tmp::new(tag);
    let fw = tmp.path().join("fw");
    std::fs::create_dir_all(fw.join("embarch/atlas")).unwrap();
    std::fs::write(fw.join("embarch/atlas/atlas.toml"), "[project]\n").unwrap();
    std::fs::create_dir_all(fw.join("app/src")).unwrap();
    let build = tmp.path().join("build-lumen");
    std::fs::create_dir_all(&build).unwrap();
    (tmp, fw, build)
}

fn stub(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("embarch-atlas");
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn wait_for(p: &Path) -> String {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(10) {
        if let Ok(s) = std::fs::read_to_string(p) {
            if s.ends_with('\n') {
                return s;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the stub never ran");
}

#[test]
fn a_build_with_an_atlas_queues_its_load_with_the_build_dir() {
    let (tmp, fw, build) = tree("queue");
    let log = tmp.path().join("args.txt");
    let bin = stub(tmp.path(), &format!("echo \"$PWD $*\" > {}", log.display()));
    let got = queue_with(&bin, &fw.join("app"), &build).expect("an atlas exists");
    assert!(got.starts_with("queued: "), "{got}");
    let args = wait_for(&log);
    assert!(args.contains(&format!("--atlas-dir {} load --build-dir {}", fw.join("embarch/atlas").display(), build.display())), "{args}");
    assert!(args.starts_with(&fw.join("app").display().to_string()), "{args}");
}

#[test]
fn a_failing_stub_never_fails_the_build() {
    let (tmp, fw, build) = tree("fail");
    let bin = stub(tmp.path(), "exit 3");
    let got = queue_with(&bin, &fw, &build).expect("an atlas exists");
    assert!(got.starts_with("queued: "), "{got}");
    let missing = queue_with(&tmp.path().join("no-such-binary"), &fw, &build).expect("an atlas exists");
    assert!(missing.starts_with("not started: "), "{missing}");
}

#[test]
fn no_atlas_means_no_load() {
    let tmp = Tmp::new("none");
    let src = tmp.path().join("fw/app");
    std::fs::create_dir_all(&src).unwrap();
    assert_eq!(atlas_dir_for(&src), None);
    assert_eq!(queue_with(Path::new("/bin/true"), &src, tmp.path()), None);
}
