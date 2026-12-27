use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_version(root: &Path) -> (u16, u16, u16, String) {
    let version_path = root.join("VERSION");
    println!("cargo:rerun-if-changed={}", version_path.display());
    let raw = fs::read_to_string(&version_path).expect("failed to read workspace VERSION");
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "VERSION must be MAJOR.MINOR.PATCH, got {trimmed}"
    );
    let parse_part = |s: &str| -> u16 {
        assert!(
            !s.is_empty() && (s == "0" || !s.starts_with('0')),
            "VERSION component '{s}' must not have leading zeros"
        );
        s.parse::<u16>()
            .expect("VERSION component must fit in 0..=65535")
    };
    let maj = parse_part(parts[0]);
    let min = parse_part(parts[1]);
    let pat = parse_part(parts[2]);
    (maj, min, pat, format!("{maj}.{min}.{pat}"))
}

fn git_metadata(root: &Path) -> (String, String, String) {
    println!("cargo:rerun-if-env-changed=FASTFILES_BUILD_ID");
    let build_id = if let Ok(v) = env::var("FASTFILES_BUILD_ID") {
        let t = v.trim().to_ascii_lowercase();
        if !t.is_empty() {
            t
        } else {
            "0000000000000000000000000000000000000000".to_string()
        }
    } else {
        Command::new("git")
            .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|s| s.len() == 40)
            .unwrap_or_else(|| "0000000000000000000000000000000000000000".to_string())
    };

    let tree_state = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            if o.stdout.is_empty() {
                "clean"
            } else {
                "dirty"
            }
        })
        .unwrap_or("unbound")
        .to_string();

    let committed = Command::new("git")
        .args([
            "-C",
            &root.to_string_lossy(),
            "show",
            "-s",
            "--format=%cI",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unbound".to_string());

    (build_id, tree_state, committed)
}

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crate must live under <workspace>/crates/<name>");
    let (maj, min, pat, ver_str) = parse_version(root);
    let file_ver = format!("{ver_str}.0");
    let numeric_ver: u64 = ((maj as u64) << 48) | ((min as u64) << 32) | ((pat as u64) << 16);

    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let (build_id, tree_state, committed) = git_metadata(root);
    let build_special =
        format!("tree={tree_state};config={profile};arch=x64;committed={committed}");

    let manifest_path = root.join("assets").join("FastFilesCommon.manifest");
    let icon_path = root.join("assets").join("FastFiles.ico");
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-changed={}", icon_path.display());

    let mut flags =
        winresource::VersionInfo::VS_FF_PRIVATEBUILD | winresource::VersionInfo::VS_FF_SPECIALBUILD;
    if profile == "debug" {
        flags |= winresource::VersionInfo::VS_FF_DEBUG;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_language(0x0409)
        .set_version_info(winresource::VersionInfo::FILEVERSION, numeric_ver)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, numeric_ver)
        .set_version_info(winresource::VersionInfo::FILEFLAGS, flags)
        .set("CompanyName", "FastFiles Contributors")
        .set("FileDescription", "FastFiles Setup & Repair Utility")
        .set("FileVersion", &file_ver)
        .set("InternalName", "FastFilesSetup.exe")
        .set("LegalCopyright", "Copyright (c) FastFiles Contributors")
        .set("OriginalFilename", "FastFilesSetup.exe")
        .set("ProductName", "FastFiles")
        .set("ProductVersion", &ver_str)
        .set("PrivateBuild", &build_id)
        .set("SpecialBuild", &build_special)
        .set_icon_with_id(&icon_path.to_string_lossy(), "101")
        .set_manifest_file(&manifest_path.to_string_lossy());

    res.compile_for("FastFilesSetup")
        .expect("failed to compile Windows resources for FastFilesSetup");
    println!("cargo:rustc-link-arg-bin=FastFilesSetup=/MANIFEST:NO");
}
