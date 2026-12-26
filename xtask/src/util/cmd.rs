use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

pub fn run_command(cmd: &mut Command, desc: &str) -> Result<()> {
    println!("==> {desc}");
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {desc}"))?;
    if !status.success() {
        bail!("{desc} failed with exit code: {:?}", status.code());
    }
    Ok(())
}

pub fn cargo_build_release_bins(root: &Path, target: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .arg("build")
        .arg("--workspace")
        .arg("--release")
        .arg("--bins");
    if let Some(t) = target {
        cmd.arg("--target").arg(t);
    }

    run_command(&mut cmd, "cargo build --workspace --release --bins")
}

/// Prepend `bin`'s parent directory to `cmd`'s `PATH` so child shells spawned
/// by `evp` always resolve sibling binaries (`evp_helper_tool`, `evp`).
pub fn prepend_bin_dir_to_path(cmd: &mut Command, bin: &Path) {
    let Some(bin_dir) = bin.parent() else {
        return;
    };
    let mut paths = vec![bin_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}
