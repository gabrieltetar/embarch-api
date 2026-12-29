#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use embarch_firmware_build::atlas_load::{atlas_dir_for, queue_with, record_static, static_build_dir};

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

#[test]
fn a_static_build_leaves_its_record_beside_the_artifact() {
    let (_tmp, fw, _) = tree("static");
    let out = fw.join("app/_build");
    std::fs::create_dir_all(&out).unwrap();
    let hex = out.join("app.hex");
    std::fs::write(&hex, "x").unwrap();
    let command = ["make".to_string(), "-j8".to_string()];
    let got = record_static(&fw.join("app"), &hex, &command, 1234).expect("an atlas exists");
    assert_eq!(got, out.canonicalize().unwrap());
    let said: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(out.join("embarch-build.json")).unwrap()).unwrap();
    assert_eq!(said["success"], true);
    assert_eq!(said["finished_at"], 1234);
    assert_eq!(said["command"], "make -j8");
    assert_eq!(said["source_dir"], fw.display().to_string());
}

#[test]
fn a_static_build_folder_is_west_s_own_and_never_the_source_tree() {
    let (tmp, fw, build) = tree("folder");
    let west = fw.join("build/zephyr");
    std::fs::create_dir_all(&west).unwrap();
    std::fs::write(west.join("zephyr.elf"), "x").unwrap();
    std::fs::write(fw.join("build/CMakeCache.txt"), "").unwrap();
    assert_eq!(static_build_dir(&fw, &west.join("zephyr.elf")), Some(fw.join("build").canonicalize().unwrap()));
    std::fs::write(fw.join("app.elf"), "x").unwrap();
    assert_eq!(static_build_dir(&fw, &fw.join("app.elf")), None);
    std::fs::write(build.join("app.elf"), "x").unwrap();
    assert_eq!(static_build_dir(&fw, &build.join("app.elf")), None);
    std::fs::remove_file(fw.join("embarch/atlas/atlas.toml")).unwrap();
    assert_eq!(record_static(&fw, &west.join("zephyr.elf"), &[], 1), None);
    assert!(!fw.join("build/embarch-build.json").exists());
    drop(tmp);
}
