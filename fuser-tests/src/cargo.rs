//! Cargo build utilities

use std::path::Path;
use std::path::PathBuf;

use anyhow::bail;

use crate::command_utils::command_success;
use crate::features::Feature;
use crate::features::features_to_flags;

/// Build a cargo example with optional features.
/// Returns the path to the built example executable.
pub(crate) async fn cargo_build_example(
    example: &str,
    features: &[Feature],
) -> anyhow::Result<PathBuf> {
    build_example(example, features, false).await
}

/// `cargo_build_example` in the release profile.
pub(crate) async fn cargo_build_example_release(
    example: &str,
    features: &[Feature],
) -> anyhow::Result<PathBuf> {
    build_example(example, features, true).await
}

/// A cargo target directory whose examples are already built. Set where the tree cannot be
/// built, such as the read-only tree of the `vm/` guest; the examples must have been built
/// with the features the tests ask for.
const PREBUILT_ENV: &str = "FUSER_TESTS_PREBUILT";

async fn build_example(
    example: &str,
    features: &[Feature],
    release: bool,
) -> anyhow::Result<PathBuf> {
    let profile = if release { "release" } else { "debug" };
    if let Some(target) = std::env::var_os(PREBUILT_ENV) {
        let exe = Path::new(&target)
            .join(profile)
            .join("examples")
            .join(example);
        if !exe.is_file() {
            bail!("{PREBUILT_ENV} is set but {} is missing", exe.display());
        }
        return Ok(exe);
    }

    let features_flag = features_to_flags(features);

    let mut build_args = vec!["cargo", "build", "--example", example];
    if release {
        build_args.push("--release");
    }
    build_args.extend(features_flag.as_deref());
    command_success(build_args).await?;

    let target = std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into());
    Ok(Path::new(&target)
        .join(profile)
        .join("examples")
        .join(example))
}
