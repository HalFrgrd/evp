use std::path::{Path, PathBuf};

pub fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("cargo manifest dir parent")
        .to_path_buf()
}

pub fn cargo_target_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR")
        && !dir.is_empty()
    {
        let p = PathBuf::from(dir);
        if p.is_absolute() {
            return p;
        }
        return project_root().join(p);
    }
    project_root().join("target")
}

fn find_release_bin(bin_name: &str, target: Option<&str>) -> PathBuf {
    let root = project_root();
    let target_dirs = [cargo_target_dir(), root.join("target")];

    if let Some(triple) = target {
        for td in &target_dirs {
            let candidate = td.join(triple).join("release").join(bin_name);
            if candidate.exists() {
                return candidate;
            }
        }
    }

    for td in &target_dirs {
        let host_release = td.join("release").join(bin_name);
        if host_release.exists() {
            return host_release;
        }
        for triple in [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-freebsd",
        ] {
            let candidate = td.join(triple).join("release").join(bin_name);
            if candidate.exists() {
                return candidate;
            }
        }
    }

    // Fallback for containerized execution where xtask sits next to evp (e.g. /usr/local/bin).
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.exists() {
            return sibling;
        }
    }

    if let Some(triple) = target {
        cargo_target_dir()
            .join(triple)
            .join("release")
            .join(bin_name)
    } else {
        cargo_target_dir().join("release").join(bin_name)
    }
}

pub fn evp_bin_path(target: Option<&str>) -> PathBuf {
    find_release_bin("evp", target)
}

pub fn linux_helper_bin_path() -> Option<PathBuf> {
    let root = project_root();
    for td in [cargo_target_dir(), root.join("target")] {
        let musl = td.join("x86_64-unknown-linux-musl/release/evp_helper_tool");
        if musl.exists() {
            return Some(musl);
        }
        if cfg!(target_os = "linux") {
            let host = td.join("release/evp_helper_tool");
            if host.exists() {
                return Some(host);
            }
        }
    }
    None
}
