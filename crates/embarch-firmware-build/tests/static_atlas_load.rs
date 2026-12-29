#![cfg(unix)]
//! One test, alone in its process: it sets the atlas's binary in the environment.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use embarch_firmware_build::build::{BuildLocks, BuildPlan};

#[test]
fn a_static_build_hands_its_output_folder_to_the_atlas() {
    let tmp = std::env::temp_dir().join(format!("static-atlas-{}", std::process::id()));
    let fw = tmp.join("fw");
    std::fs::create_dir_all(fw.join("embarch/atlas")).unwrap();
    std::fs::write(fw.join("embarch/atlas/atlas.toml"), "[project]\n").unwrap();
    let (bin, said) = (tmp.join("stub"), tmp.join("said.txt"));
    std::fs::write(&bin, format!("#!/bin/sh\ncat \"$5/embarch-build.json\" > {0}.part; mv {0}.part {0}\n", said.display())).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("EMBARCH_ATLAS_BIN", &bin);
    let plan = |script: &str| BuildPlan {
        lock_key: format!("static-atlas:{}", fw.display()),
        cwd: fw.clone(),
        command: vec!["sh".into(), "-c".into(), script.into()],
        artifact_path: fw.join("_build/app.hex"),
        timeout_secs: 60,
        env: Default::default(),
        manifest: None,
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let locks = BuildLocks::default();
    let failed = rt.block_on(locks.run_build(&plan("mkdir -p _build; exit 1"))).unwrap();
    assert_eq!(failed.atlas_load, None);
    let built = rt.block_on(locks.run_build(&plan("echo x > _build/app.hex"))).unwrap();
    assert!(built.atlas_load.unwrap().starts_with("queued: "));
    let t0 = Instant::now();
    while !said.is_file() && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let record: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&said).unwrap()).unwrap();
    assert_eq!(record["success"], true);
    assert_eq!(record["source_dir"], fw.display().to_string());
    std::fs::remove_dir_all(&tmp).unwrap();
}
