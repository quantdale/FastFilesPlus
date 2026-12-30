//! The identity in `FastFiles.exe` that `FastFilesSetup` checks before it installs a package.

use std::path::Path;

use ff_setup::package_trust::{
    PACKAGE_MANIFEST_SCHEMA_V2, PackageManifest, PackageManifestEntry, PackageReleaseIdentity,
    package_component_role_for_file_name, serialize_package_manifest,
};
use ff_ui_win32::util::to_wide_null;
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows_core::PCWSTR;

fn version_string(exe: &str, key: &str) -> String {
    let path = to_wide_null(exe);
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    assert_ne!(size, 0, "{exe} has no version resource");
    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` holds `size` writable bytes.
    unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast()) }
        .expect("read version resource");

    let query = to_wide_null(&format!(r"\StringFileInfo\040904B0\{key}"));
    let mut value = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `data` is a complete version resource and `query` is NUL-terminated.
    let found = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(query.as_ptr()),
            &mut value,
            &mut len,
        )
    };
    assert!(found.as_bool() && len > 0, "{exe} has no {key}");
    // SAFETY: `value` points to `len` UTF-16 units inside `data`, the last one a NUL.
    let units = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), len as usize) };
    String::from_utf16_lossy(units)
        .trim_end_matches('\0')
        .to_owned()
}

/// A package manifest names one product for all its files, so `FastFiles.exe` must carry the
/// product name that the manifest format accepts.
#[test]
fn the_ui_program_fits_in_a_setup_package() {
    let exe = env!("CARGO_BIN_EXE_FastFiles");
    let name = Path::new(exe).file_name().unwrap().to_str().unwrap();
    let release = PackageReleaseIdentity {
        product_name: version_string(exe, "ProductName"),
        product_version: version_string(exe, "ProductVersion"),
        build_identity: version_string(exe, "PrivateBuild"),
        architecture: "x64".to_owned(),
    };
    let manifest = PackageManifest {
        schema_version: PACKAGE_MANIFEST_SCHEMA_V2,
        files: vec![PackageManifestEntry {
            file_name: name.to_owned(),
            component_role: package_component_role_for_file_name(name)
                .expect("known package file")
                .to_owned(),
            original_file_name: version_string(exe, "OriginalFilename"),
            internal_name: version_string(exe, "InternalName"),
            product_name: release.product_name.clone(),
            product_version: release.product_version.clone(),
            build_identity: release.build_identity.clone(),
            architecture: release.architecture.clone(),
            size_bytes: 1,
            sha256: [0; 32],
        }],
        release,
        ..Default::default()
    };
    assert!(
        serialize_package_manifest(&manifest).is_some(),
        "no valid manifest can describe {:?}",
        manifest.release
    );
}
