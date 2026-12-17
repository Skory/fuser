//! Simple filesystem tests

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use tokio::fs::File;
use tokio::process::Command;

use crate::ansi::green;
use crate::canonical_temp_dir::CanonicalTempDir;
use crate::cargo::cargo_build_example;
use crate::command_utils::command_output;
use crate::fusermount::Fusermount;
use crate::unmount::Unmount;
use crate::unmount::kill_and_unmount;

pub(crate) async fn run_simple_tests() -> anyhow::Result<()> {
    // Create temp directories
    let data_dir = CanonicalTempDir::new()?;
    let mount_dir = CanonicalTempDir::new()?;

    eprintln!("Data dir: {:?}", data_dir.path());
    eprintln!("Mount dir: {:?}", mount_dir.path());

    let simple_exe = cargo_build_example("simple", &[]).await?;

    // Run the simple example
    eprintln!("Starting simple filesystem...");
    let fuse_process = Command::new(&simple_exe)
        .args([
            "-vvv",
            "--data-dir",
            data_dir.path().to_str().unwrap(),
            "--mount-point",
            mount_dir.path().to_str().unwrap(),
        ])
        .env(Fusermount::ENV_VAR, Fusermount::False.as_path())
        .kill_on_drop(true)
        .spawn()
        .context("Failed to start simple example")?;

    // Wait for mount to be ready
    eprintln!("Waiting for mount...");
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Check if FUSE was successfully mounted
    let mount_info = command_output(["mount"]).await?;
    if !mount_info.contains("fuser") {
        bail!("FUSE mount not found in mount output");
    }
    eprintln!("Mount verified successfully");

    // Test: touch files
    eprintln!("Testing touch file operations...");
    let file_a = mount_dir.path().join("a");
    let file_b = mount_dir.path().join("b");

    File::create(&file_a)
        .await
        .context("Failed to touch file 'a'")?;
    File::create(&file_b)
        .await
        .context("Failed to touch file 'b'")?;
    green!("OK touch file");

    kill_and_unmount(
        fuse_process,
        Unmount::Manual,
        mount_dir.path().to_str().unwrap(),
    )
    .await?;

    concurrent_creates(&simple_exe, &[]).await?;

    green!("All simple tests passed!");
    Ok(())
}

/// Writers of `concurrent_creates`, each in its own directory, and the files each creates.
const CREATORS: usize = 8;
const CREATES: usize = 200;

/// `simple --n-threads 4 <extra>` with `CREATORS` processes creating files at once, each in a
/// directory of its own, so that the kernel serializes none of them: every file must get an
/// inode number of its own.
pub(crate) async fn concurrent_creates(exe: &Path, extra: &[&str]) -> anyhow::Result<()> {
    let data_dir = CanonicalTempDir::new()?;
    let mount_dir = CanonicalTempDir::new()?;
    let fuse_process = Command::new(exe)
        .arg("--data-dir")
        .arg(data_dir.path())
        .arg("--mount-point")
        .arg(mount_dir.path())
        .args(["--n-threads", "4"])
        .args(extra)
        .env(Fusermount::ENV_VAR, Fusermount::False.as_path())
        .kill_on_drop(true)
        .spawn()
        .context("Failed to start simple")?;
    let mount_path = mount_dir
        .path()
        .to_str()
        .context("Mount path is not UTF-8")?;
    crate::mount_util::wait_for_fuse_mount(mount_dir.path()).await?;
    let creators: Vec<_> = (0..CREATORS)
        .map(|creator| {
            let dir = mount_dir.path().join(format!("creator{creator}"));
            tokio::task::spawn_blocking(move || create_files(&dir))
        })
        .collect();
    let mut inodes = HashSet::new();
    let mut outcome = Ok(());
    for creator in creators {
        match creator
            .await
            .context("creator panicked")
            .and_then(|done| done)
        {
            Ok(created) => inodes.extend(created),
            Err(err) => outcome = Err(err),
        }
    }
    kill_and_unmount(fuse_process, Unmount::Manual, mount_path).await?;
    outcome?;
    if inodes.len() != CREATORS * CREATES {
        bail!(
            "{} files created over --n-threads 4 {} have {} distinct inode numbers",
            CREATORS * CREATES,
            extra.join(" "),
            inodes.len()
        );
    }
    green!(
        "OK {CREATORS} concurrent creators over --n-threads 4 {}",
        extra.join(" ")
    );
    Ok(())
}

/// Creates `dir` and `CREATES` files in it; their inode numbers.
fn create_files(dir: &Path) -> anyhow::Result<Vec<u64>> {
    std::fs::create_dir(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    (0..CREATES)
        .map(|file| {
            let path = dir.join(file.to_string());
            std::fs::File::create(&path)
                .and_then(|created| created.metadata())
                .map(|meta| meta.ino())
                .with_context(|| format!("creating {}", path.display()))
        })
        .collect()
}
