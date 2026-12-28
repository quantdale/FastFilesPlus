//! Asynchronous unprivileged preview pipeline (`PreviewController`) with 4
//! providers (WIC `Image`, pure-Rust `Archive`, `Text`, and `ShellThumbnail`
//! `SIIGBF_INCACHEONLY`), `FILE_FLAG_OPEN_NO_RECALL`, and
//! `CfGetPlaceholderStateFromAttributeTag` cloud-placeholder safety (`Preview.*`).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::{is_same_or_descendant_windows_path, windows_path_equal};
use ff_ui_core::preview_model::{
    K_MAX_ZIP_CD_BYTES, K_MAX_ZIP_ENTRIES_SHOWN, K_MAX_ZIP_EOCD_TAIL_BYTES, MatchResult,
    PreviewKind, PreviewResult, PreviewState, apply_exif_dimensions, decode_text_preview,
    exif_transform_for_orientation, format_zip_archive_listing, is_archive_preview_extension,
    is_cloud_placeholder_attributes, is_image_preview_extension, is_known_binary_extension,
    is_shell_thumbnail_preview_extension, is_text_extension_match, parse_zip_central_directory,
    parse_zip_eocd, scale_preview_dimensions, sniff_text_content, text_preview_byte_budget,
    validate_image_preview_dimensions,
};
use ff_ui_win32::extended_path::{
    extended_length_path, extended_length_path_wide, strip_extended_length_prefix,
};
use ff_ui_win32::guards::{CoInitGuard, OwnedHandle, OwnedHbitmap};
use ff_ui_win32::util::{from_wide, to_wide_null};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GENERIC_READ, GetLastError, HWND, INVALID_HANDLE_VALUE, LPARAM, SIZE,
    WPARAM,
};
use windows::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapDecoder,
    IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICBitmapTransformFlipHorizontal, WICBitmapTransformFlipVertical,
    WICBitmapTransformOptions, WICBitmapTransformRotate0, WICBitmapTransformRotate90,
    WICBitmapTransformRotate180, WICBitmapTransformRotate270, WICBitmapUsePremultipliedAlpha,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::CloudFilters::{
    CF_PLACEHOLDER_STATE_IN_SYNC, CF_PLACEHOLDER_STATE_INVALID, CF_PLACEHOLDER_STATE_PARTIAL,
    CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK, CF_PLACEHOLDER_STATE_PLACEHOLDER,
    CfGetPlaceholderStateFromAttributeTag,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_ATTRIBUTE_UNPINNED,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileAttributeTagInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, GetFileAttributesExW, GetFileExInfoStandard, GetFileInformationByHandleEx,
    GetFileSizeEx, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, WIN32_FILE_ATTRIBUTE_DATA,
    WIN32_FIND_DATAW,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadFile(
        hfile: *mut c_void,
        lpbuffer: *mut c_void,
        nnumberofbytestoread: u32,
        lpnumberofbytesread: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32;
}
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VT_UI2;
use windows::Win32::UI::Shell::{
    IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
    SIIGBF_INCACHEONLY, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows_core::{Interface, PCWSTR};

use crate::shell_bridge::{
    BridgeHwnd, BridgePreviewDescriptor, BridgePreviewKind, BridgePreviewResult,
    BridgePreviewState, PreviewHost,
};

const K_CLOUD_PLACEHOLDER_ATTRS: u32 = FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0;

pub type PreviewCompletion = Box<dyn Fn(u64, BridgePreviewResult) + Send + Sync>;

/// Checks cloud placeholder dehydration using `CfGetPlaceholderStateFromAttributeTag`.
/// Never treats `FILE_ATTRIBUTE_UNPINNED` alone as dehydrated/online-only.
#[must_use]
pub fn is_dehydrated_cloud_placeholder(attributes: u32, reparse_tag: u32) -> bool {
    if attributes == INVALID_FILE_ATTRIBUTES || (attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return false;
    }
    if (attributes & K_CLOUD_PLACEHOLDER_ATTRS) != 0 {
        return true;
    }
    if (attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 && reparse_tag != 0 {
        // SAFETY: `CfGetPlaceholderStateFromAttributeTag` inspects integer attribute + reparse tag values.
        let state = unsafe { CfGetPlaceholderStateFromAttributeTag(attributes, reparse_tag) };
        if state == CF_PLACEHOLDER_STATE_INVALID {
            return false;
        }
        if (state & CF_PLACEHOLDER_STATE_PLACEHOLDER) == CF_PLACEHOLDER_STATE_INVALID
            || (state.0 & CF_PLACEHOLDER_STATE_PLACEHOLDER.0) == 0
        {
            return false;
        }
        let partial = (state.0
            & (CF_PLACEHOLDER_STATE_PARTIAL.0 | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK.0))
            != 0;
        let not_in_sync_unpinned = (state.0 & CF_PLACEHOLDER_STATE_IN_SYNC.0) == 0
            && (attributes & FILE_ATTRIBUTE_UNPINNED.0) != 0;
        return partial || not_in_sync_unpinned;
    }
    false
}

/// Inspects `path` safely using `FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT`
/// to determine whether it is a dehydrated cloud placeholder.
#[must_use]
pub fn is_dehydrated_cloud_placeholder_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let ext_w = extended_length_path_wide(path);
    // SAFETY: Opening attributes-only handle with `FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT`.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(ext_w.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
    }
    .ok()
    .and_then(OwnedHandle::from_raw);

    if let Some(h) = handle {
        let mut tag_info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: `tag_info` is valid stack storage matching `FileAttributeTagInfo`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.as_raw(),
                FileAttributeTagInfo,
                (&raw mut tag_info).cast::<c_void>(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
            .is_ok()
        };
        if ok {
            return is_dehydrated_cloud_placeholder(tag_info.FileAttributes, tag_info.ReparseTag);
        }
    }

    let mut ffd = WIN32_FIND_DATAW::default();
    // SAFETY: `FindFirstFileExW` reads directory metadata without hydrating file content.
    if let Ok(fh) = unsafe {
        FindFirstFileExW(
            PCWSTR(ext_w.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            Default::default(),
        )
    } && fh != INVALID_HANDLE_VALUE
    {
        // SAFETY: Closing `FindFirstFileExW` handle.
        unsafe {
            let _ = FindClose(fh);
        }
        let reparse_tag = if (ffd.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            ffd.dwReserved0
        } else {
            0
        };
        return is_dehydrated_cloud_placeholder(ffd.dwFileAttributes, reparse_tag);
    }

    let mut attr_data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: Reading basic file attributes without opening file stream.
    if unsafe {
        GetFileAttributesExW(
            PCWSTR(ext_w.as_ptr()),
            GetFileExInfoStandard,
            (&raw mut attr_data).cast::<c_void>(),
        )
        .is_ok()
    } {
        return is_dehydrated_cloud_placeholder(attr_data.dwFileAttributes, 0);
    }

    false
}

fn is_directory_descriptor(desc: &BridgePreviewDescriptor) -> bool {
    if desc.is_directory
        || (desc.attributes != INVALID_FILE_ATTRIBUTES
            && (desc.attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0)
    {
        return true;
    }
    if desc.path.is_empty() {
        return false;
    }
    let ext_w = extended_length_path_wide(&desc.path);
    let mut attr_data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: Reading metadata-only directory attribute without opening or hydrating the path.
    if unsafe {
        GetFileAttributesExW(
            PCWSTR(ext_w.as_ptr()),
            GetFileExInfoStandard,
            (&raw mut attr_data).cast::<c_void>(),
        )
        .is_ok()
    } {
        return (attr_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    }
    false
}

fn is_cloud_placeholder_descriptor(desc: &BridgePreviewDescriptor) -> bool {
    if is_directory_descriptor(desc) {
        return false;
    }
    if is_cloud_placeholder_attributes(desc.attributes) {
        return true;
    }
    if !desc.path.is_empty() {
        return is_dehydrated_cloud_placeholder_path(&desc.path);
    }
    false
}

fn state_for_win32_error(err: u32) -> PreviewState {
    if err == ERROR_ACCESS_DENIED.0 {
        PreviewState::PermissionDenied
    } else {
        PreviewState::Unavailable
    }
}

fn open_read_no_recall(path: &str, sequential: bool) -> Result<OwnedHandle, PreviewState> {
    let ext_w = extended_length_path_wide(path);
    let mut flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_NO_RECALL;
    if sequential {
        flags |= FILE_FLAG_SEQUENTIAL_SCAN;
    }
    // SAFETY: Opening file read-only with `FILE_FLAG_OPEN_NO_RECALL` to prevent cloud hydration.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(ext_w.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    };
    match raw {
        Ok(h) => OwnedHandle::from_raw(h).ok_or_else(|| {
            // SAFETY: Capturing immediate Win32 error.
            state_for_win32_error(unsafe { GetLastError().0 })
        }),
        Err(_) => {
            // SAFETY: Capturing immediate Win32 error.
            Err(state_for_win32_error(unsafe { GetLastError().0 }))
        }
    }
}

pub trait PreviewProvider: Send + Sync {
    fn check_priority(&self, desc: &BridgePreviewDescriptor, cancelled: &AtomicBool)
    -> MatchResult;
    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult;
}

struct ImagePreviewProvider;

impl PreviewProvider for ImagePreviewProvider {
    fn check_priority(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> MatchResult {
        if cancelled.load(Ordering::Acquire)
            || is_directory_descriptor(desc)
            || desc.path.is_empty()
        {
            return MatchResult::NoMatch;
        }
        if is_image_preview_extension(&desc.path) {
            MatchResult::ExtensionMatch
        } else {
            MatchResult::NoMatch
        }
    }

    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult {
        if cancelled.load(Ordering::Acquire) {
            return PreviewResult::default();
        }
        if is_directory_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::Unsupported,
                ..Default::default()
            };
        }
        if is_cloud_placeholder_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::CloudPlaceholder,
                ..Default::default()
            };
        }

        // SAFETY: Creating `CLSID_WICImagingFactory` on MTA worker thread.
        let Ok(factory): windows_core::Result<IWICImagingFactory> =
            (unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) })
        else {
            return PreviewResult::default();
        };

        let file = match open_read_no_recall(&desc.path, false) {
            Ok(h) => h,
            Err(st) => {
                return PreviewResult {
                    state: st,
                    ..Default::default()
                };
            }
        };

        // SAFETY: `file` is a valid open `HANDLE` for `CreateDecoderFromFileHandle`.
        let decoder: IWICBitmapDecoder = match unsafe {
            factory.CreateDecoderFromFileHandle(
                file.as_raw().0 as usize,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )
        } {
            Ok(d) => d,
            Err(err) => {
                let code = err.code().0 as u32;
                let st = if (code >> 16) & 0x1FFF == 7 && (code & 0xFFFF) == ERROR_ACCESS_DENIED.0 {
                    PreviewState::PermissionDenied
                } else {
                    PreviewState::Unsupported
                };
                return PreviewResult {
                    state: st,
                    ..Default::default()
                };
            }
        };

        // SAFETY: Decoding frame 0 from WIC decoder.
        let Ok(frame) = (unsafe { decoder.GetFrame(0) }) else {
            return PreviewResult::default();
        };

        let mut width = 0u32;
        let mut height = 0u32;
        // SAFETY: Querying frame pixel dimensions.
        if unsafe { frame.GetSize(&raw mut width, &raw mut height) }.is_err() {
            return PreviewResult::default();
        }
        if let Err(st) = validate_image_preview_dimensions(width, height) {
            return PreviewResult {
                state: st,
                ..Default::default()
            };
        }

        let mut oriented_source: IWICBitmapSource = frame.clone().into();
        let (mut oriented_w, mut oriented_h) = (width, height);

        // SAFETY: Querying EXIF orientation tag `/app1/ifd/{ushort=274}` if metadata reader exists.
        if let Ok(meta) = unsafe { frame.GetMetadataQueryReader() } {
            let mut prop = PROPVARIANT::default();
            let query = to_wide_null("/app1/ifd/{ushort=274}");
            // SAFETY: Reading metadata property and freeing `PROPVARIANT` via `PropVariantClear`.
            let got = unsafe { meta.GetMetadataByName(PCWSTR(query.as_ptr()), &raw mut prop) };
            if got.is_ok() {
                // SAFETY: Reading `PROPVARIANT` VT_UI2 union field.
                let vt = unsafe { prop.Anonymous.Anonymous.vt };
                if vt == VT_UI2 {
                    // SAFETY: `vt == VT_UI2` guarantees `uiVal` is the active union variant.
                    let orient_val = unsafe { prop.Anonymous.Anonymous.Anonymous.uiVal };
                    let xform = exif_transform_to_wic(orient_val);
                    if xform != WICBitmapTransformRotate0 {
                        // SAFETY: Creating WIC flip-rotator via valid `IWICImagingFactory`.
                        let rotator_res = unsafe { factory.CreateBitmapFlipRotator() };
                        if let Ok(rotator) = rotator_res {
                            // SAFETY: Initializing WIC flip-rotator on valid `frame`.
                            let init_ok = unsafe { rotator.Initialize(&frame, xform) }.is_ok();
                            if init_ok {
                                let (ew, eh) = apply_exif_dimensions(width, height, orient_val);
                                let mut rw = 0u32;
                                let mut rh = 0u32;
                                // SAFETY: Querying rotated bitmap dimensions into stack locals.
                                if unsafe { rotator.GetSize(&raw mut rw, &raw mut rh) }.is_ok() {
                                    oriented_w = rw;
                                    oriented_h = rh;
                                } else {
                                    oriented_w = ew;
                                    oriented_h = eh;
                                }
                                oriented_source = rotator.into();
                            }
                        }
                    }
                }
            }
            // SAFETY: Always clear `PROPVARIANT`.
            unsafe {
                let _ = PropVariantClear(&raw mut prop);
            }
        }

        let (target_w, target_h) = scale_preview_dimensions(oriented_w, oriented_h, 1600);
        let mut source: IWICBitmapSource = oriented_source.clone();
        let mut final_w = oriented_w;
        let mut final_h = oriented_h;

        if target_w != oriented_w || target_h != oriented_h {
            // SAFETY: Downscaling oversized images with WIC Fant interpolation.
            if let Ok(scaler) = unsafe { factory.CreateBitmapScaler() }
                // SAFETY: `oriented_source` is valid and `target_w`/`target_h` are > 0.
                && unsafe {
                    scaler.Initialize(
                        &oriented_source,
                        target_w,
                        target_h,
                        WICBitmapInterpolationModeFant,
                    )
                }
                .is_ok()
            {
                source = scaler.into();
                final_w = target_w;
                final_h = target_h;
            }
        }

        // SAFETY: Converting decoded bitmap to `32bppPBGRA`.
        let Ok(converter) = (unsafe { factory.CreateFormatConverter() }) else {
            return PreviewResult::default();
        };
        // SAFETY: Initializing WIC format converter.
        if unsafe {
            converter.Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .is_err()
        {
            return PreviewResult::default();
        }

        let Some(byte_count) = u64::from(final_w)
            .checked_mul(u64::from(final_h))
            .and_then(|v| v.checked_mul(4))
        else {
            return PreviewResult {
                state: PreviewState::TooLarge,
                ..Default::default()
            };
        };
        if cancelled.load(Ordering::Acquire) {
            return PreviewResult::default();
        }
        if byte_count > 64 * 1024 * 1024 {
            return PreviewResult {
                state: PreviewState::TooLarge,
                ..Default::default()
            };
        }

        let mut pixels = vec![0u8; byte_count as usize];
        // SAFETY: Copying `32bppPBGRA` pixel buffer of size `byte_count`.
        if unsafe { converter.CopyPixels(std::ptr::null(), final_w * 4, &mut pixels) }.is_err()
            || cancelled.load(Ordering::Acquire)
        {
            return PreviewResult::default();
        }

        PreviewResult {
            kind: PreviewKind::Image,
            state: PreviewState::Ready,
            text: String::new(),
            pixels,
            width: final_w,
            height: final_h,
            source_width: oriented_w,
            source_height: oriented_h,
            truncated: false,
            is_archive_listing: false,
        }
    }
}

fn exif_transform_to_wic(orient_val: u16) -> WICBitmapTransformOptions {
    let xform = exif_transform_for_orientation(orient_val);
    match (
        xform.rotation_degrees,
        xform.flip_horizontal,
        xform.flip_vertical,
    ) {
        (0, true, false) => WICBitmapTransformFlipHorizontal,
        (180, false, false) => WICBitmapTransformRotate180,
        (0, false, true) => WICBitmapTransformFlipVertical,
        (90, true, false) => WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        (90, false, false) => WICBitmapTransformRotate90,
        (270, true, false) => WICBitmapTransformOptions(
            WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        (270, false, false) => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

struct ArchivePreviewProvider;

impl PreviewProvider for ArchivePreviewProvider {
    fn check_priority(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> MatchResult {
        if cancelled.load(Ordering::Acquire)
            || is_directory_descriptor(desc)
            || desc.path.is_empty()
        {
            return MatchResult::NoMatch;
        }
        if is_archive_preview_extension(&desc.path) {
            MatchResult::ExtensionMatch
        } else {
            MatchResult::NoMatch
        }
    }

    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult {
        if cancelled.load(Ordering::Acquire) {
            return PreviewResult::default();
        }
        if is_directory_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::Unsupported,
                ..Default::default()
            };
        }
        if is_cloud_placeholder_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::CloudPlaceholder,
                ..Default::default()
            };
        }

        let handle = match open_read_no_recall(&desc.path, false) {
            Ok(h) => h,
            Err(st) => {
                return PreviewResult {
                    state: st,
                    ..Default::default()
                };
            }
        };

        // SAFETY: Wrapping owned Win32 `HANDLE` into `std::fs::File` for safe buffered I/O.
        let mut file = unsafe { File::from_raw_handle(handle.into_raw().0) };
        let Ok(meta) = file.metadata() else {
            return PreviewResult::default();
        };
        let file_len = meta.len();
        if file_len < 22 {
            return PreviewResult::default();
        }
        let tail_size = file_len.min(K_MAX_ZIP_EOCD_TAIL_BYTES as u64) as usize;
        if file
            .seek(SeekFrom::Start(file_len - tail_size as u64))
            .is_err()
        {
            return PreviewResult::default();
        }
        let mut tail = vec![0u8; tail_size];
        if file.read_exact(&mut tail).is_err() {
            return PreviewResult::default();
        }
        let Some(eocd) = parse_zip_eocd(&tail) else {
            return PreviewResult::default();
        };
        let cd_len = (eocd.cd_size as usize).min(K_MAX_ZIP_CD_BYTES);
        if cd_len == 0
            || file
                .seek(SeekFrom::Start(u64::from(eocd.cd_offset)))
                .is_err()
        {
            return PreviewResult::default();
        }
        let mut cd = vec![0u8; cd_len];
        let mut read_total = 0usize;
        while read_total < cd_len {
            if cancelled.load(Ordering::Acquire) {
                return PreviewResult::default();
            }
            match file.read(&mut cd[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(_) => break,
            }
        }
        if read_total < 46 {
            return PreviewResult::default();
        }
        let entries = parse_zip_central_directory(&cd[..read_total], K_MAX_ZIP_ENTRIES_SHOWN);
        format_zip_archive_listing(eocd.entry_count, &entries)
    }
}

struct TextPreviewProvider;

impl PreviewProvider for TextPreviewProvider {
    fn check_priority(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> MatchResult {
        if cancelled.load(Ordering::Acquire)
            || is_directory_descriptor(desc)
            || desc.path.is_empty()
        {
            return MatchResult::NoMatch;
        }
        if is_text_extension_match(&desc.path) {
            return MatchResult::ExtensionMatch;
        }
        if is_known_binary_extension(&desc.path) || is_cloud_placeholder_descriptor(desc) {
            return MatchResult::NoMatch;
        }
        let Ok(handle) = open_read_no_recall(&desc.path, true) else {
            return MatchResult::NoMatch;
        };
        let mut sample = [0u8; 2048];
        let mut read = 0u32;
        // SAFETY: `sample` is a 2048-byte stack buffer; `handle` is open for `GENERIC_READ`.
        let ok = unsafe {
            ReadFile(
                handle.as_raw().0,
                sample.as_mut_ptr().cast(),
                sample.len() as u32,
                &raw mut read,
                std::ptr::null_mut(),
            ) != 0
        };
        if !ok || read == 0 || cancelled.load(Ordering::Acquire) {
            return MatchResult::NoMatch;
        }
        if sniff_text_content(&sample[..read as usize]) {
            MatchResult::ContentSniffMatch
        } else {
            MatchResult::NoMatch
        }
    }

    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult {
        if cancelled.load(Ordering::Acquire) {
            return PreviewResult::default();
        }
        if is_directory_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::Unsupported,
                ..Default::default()
            };
        }
        if is_cloud_placeholder_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::CloudPlaceholder,
                ..Default::default()
            };
        }
        let ceiling = text_preview_byte_budget(desc.max_bytes);
        let handle = match open_read_no_recall(&desc.path, true) {
            Ok(h) => h,
            Err(st) => {
                return PreviewResult {
                    state: st,
                    ..Default::default()
                };
            }
        };

        let mut file_size = 0i64;
        // SAFETY: `file_size` is valid stack storage for `GetFileSizeEx`.
        let got_size = unsafe { GetFileSizeEx(handle.as_raw(), &raw mut file_size).is_ok() };
        let to_read = if got_size && file_size >= 0 {
            (file_size as u64).min(ceiling as u64) as usize
        } else {
            ceiling
        };
        let mut bytes = vec![0u8; to_read];
        let mut total_read = 0usize;
        while total_read < to_read {
            if cancelled.load(Ordering::Acquire) {
                return PreviewResult::default();
            }
            let mut chunk_read = 0u32;
            // SAFETY: Reading bounded slice into `bytes`.
            let ok = unsafe {
                let slice = &mut bytes[total_read..];
                ReadFile(
                    handle.as_raw().0,
                    slice.as_mut_ptr().cast(),
                    slice.len() as u32,
                    &raw mut chunk_read,
                    std::ptr::null_mut(),
                ) != 0
            };
            if !ok {
                // SAFETY: Capturing Win32 read error.
                let err = unsafe { GetLastError().0 };
                return PreviewResult {
                    state: state_for_win32_error(err),
                    ..Default::default()
                };
            }
            if chunk_read == 0 {
                break;
            }
            total_read += chunk_read as usize;
        }
        bytes.truncate(total_read);
        let byte_truncated = got_size && file_size > ceiling as i64;

        // Check BOM-less invalid UTF-8 and decode via CP_ACP when appropriate.
        if !bytes.starts_with(&[0xFF, 0xFE])
            && !bytes.starts_with(&[0xFE, 0xFF])
            && !bytes.starts_with(&[0xEF, 0xBB, 0xBF])
            && !bytes.is_empty()
            && std::str::from_utf8(&bytes).is_err()
        {
            // SAFETY: Querying ANSI code-page conversion length for non-UTF-8 text files.
            let wide_len = unsafe { MultiByteToWideChar(CP_ACP, Default::default(), &bytes, None) };
            if wide_len > 0 {
                let mut wide = vec![0u16; wide_len as usize];
                // SAFETY: Converting ACP bytes into `wide`.
                let written = unsafe {
                    MultiByteToWideChar(CP_ACP, Default::default(), &bytes, Some(&mut wide))
                };
                if written > 0 {
                    let s = from_wide(&wide[..written as usize]);
                    let mut out = decode_text_preview(s.as_bytes(), byte_truncated);
                    out.state = PreviewState::Ready;
                    return out;
                }
            }
        }

        decode_text_preview(&bytes, byte_truncated)
    }
}

struct ShellThumbnailPreviewProvider;

impl PreviewProvider for ShellThumbnailPreviewProvider {
    fn check_priority(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> MatchResult {
        if cancelled.load(Ordering::Acquire)
            || is_directory_descriptor(desc)
            || desc.path.is_empty()
            || is_cloud_placeholder_descriptor(desc)
        {
            return MatchResult::NoMatch;
        }
        if is_shell_thumbnail_preview_extension(&desc.path) {
            MatchResult::ContentSniffMatch
        } else {
            MatchResult::NoMatch
        }
    }

    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult {
        if cancelled.load(Ordering::Acquire) {
            return PreviewResult::default();
        }
        if is_directory_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::Unsupported,
                ..Default::default()
            };
        }
        if is_cloud_placeholder_descriptor(desc) {
            return PreviewResult {
                state: PreviewState::CloudPlaceholder,
                ..Default::default()
            };
        }

        let clean = strip_extended_length_prefix(&desc.path);
        let clean_w = to_wide_null(&clean);
        // SAFETY: Parsing shell item from clean path, falling back to extended path.
        let item: IShellItem = match unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(clean_w.as_ptr()), None)
        } {
            Ok(i) => i,
            Err(_) => {
                let ext = extended_length_path(&desc.path);
                let ext_w = to_wide_null(&ext);
                // SAFETY: Fallback shell item parsing with extended-length path prefix.
                let Ok(i) = (unsafe {
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(ext_w.as_ptr()), None)
                }) else {
                    return PreviewResult::default();
                };
                i
            }
        };

        let Ok(factory) = item.cast::<IShellItemImageFactory>() else {
            return PreviewResult::default();
        };
        let size = SIZE { cx: 512, cy: 512 };
        // SAFETY: Passing `SIIGBF_INCACHEONLY` ensures Shell never hydrates cloud files or stalls on extractors.
        let Ok(raw_bmp) = (unsafe {
            factory.GetImage(
                size,
                SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK | SIIGBF_INCACHEONLY,
            )
        }) else {
            return PreviewResult::default();
        };
        let Some(hbmp) = OwnedHbitmap::from_raw(raw_bmp) else {
            return PreviewResult::default();
        };

        // SAFETY: Creating `CLSID_WICImagingFactory` to convert `HBITMAP` into `32bppPBGRA`.
        let Ok(wic): windows_core::Result<IWICImagingFactory> =
            (unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) })
        else {
            return PreviewResult::default();
        };
        // SAFETY: Converting owned `HBITMAP` to `IWICBitmap`.
        let Ok(wic_bmp): windows_core::Result<IWICBitmap> = (unsafe {
            wic.CreateBitmapFromHBITMAP(
                hbmp.as_raw(),
                windows::Win32::Graphics::Gdi::HPALETTE::default(),
                WICBitmapUsePremultipliedAlpha,
            )
        }) else {
            return PreviewResult::default();
        };

        let mut w = 0u32;
        let mut h = 0u32;
        // SAFETY: Querying WIC bitmap dimensions.
        if unsafe { wic_bmp.GetSize(&raw mut w, &raw mut h) }.is_err() || w == 0 || h == 0 {
            return PreviewResult::default();
        }

        // SAFETY: Converting to `32bppPBGRA`.
        let Ok(converter) = (unsafe { wic.CreateFormatConverter() }) else {
            return PreviewResult::default();
        };
        let src: IWICBitmapSource = wic_bmp.into();
        // SAFETY: Initializing WIC format converter.
        if unsafe {
            converter.Initialize(
                &src,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .is_err()
        {
            return PreviewResult::default();
        }

        let Some(byte_count) = u64::from(w)
            .checked_mul(u64::from(h))
            .and_then(|v| v.checked_mul(4))
        else {
            return PreviewResult::default();
        };
        let mut pixels = vec![0u8; byte_count as usize];
        // SAFETY: Reading `32bppPBGRA` bytes into `pixels`.
        if unsafe { converter.CopyPixels(std::ptr::null(), w * 4, &mut pixels) }.is_err()
            || cancelled.load(Ordering::Acquire)
        {
            return PreviewResult::default();
        }

        PreviewResult {
            kind: PreviewKind::Image,
            state: PreviewState::Ready,
            text: String::new(),
            pixels,
            width: w,
            height: h,
            source_width: w,
            source_height: h,
            truncated: false,
            is_archive_listing: false,
        }
    }
}

const K_DEFAULT_COALESCE_DELAY: Duration = Duration::from_millis(16);

/// Single completed preview payload owned by the receiver's [`PreviewDeliverySlot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDelivery {
    pub window_generation: u64,
    pub request_id: u64,
    pub target_path: String,
    pub content_revision: u64,
    pub result: BridgePreviewResult,
}

/// Counters for verifying bounded, balanced preview payload lifetime (H6/H7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewDeliveryMetrics {
    pub published: u64,
    pub delivered: u64,
    pub dropped_stale: u64,
    pub dropped_on_close: u64,
    pub coalesced_overwrites: u64,
    pub wake_posts: u64,
    pub wake_post_failures: u64,
    pub peak_pending_bytes: usize,
    pub current_pending_bytes: usize,
}

type WakePostHook = Arc<dyn Fn(u64) + Send + Sync>;

struct PreviewDeliverySlotInner {
    hwnd: BridgeHwnd,
    notify_msg: u32,
    window_generation: u64,
    active_request_id: u64,
    active_target_path: String,
    active_content_revision: u64,
    closed: bool,
    wake_posted: bool,
    pending: Option<PreviewDelivery>,
    post_wake_hook: Option<WakePostHook>,
}

/// Receiver-owned single-slot preview result mailbox paired with wake-only Win32 messages.
///
/// No heap pointer is ever placed into `LPARAM`: closing admission under the mutex
/// immediately releases any pending payload even if a wake message was posted just
/// before `DestroyWindow` or if the `HWND` value is subsequently reused (H4/H6).
pub struct PreviewDeliverySlot {
    inner: Mutex<PreviewDeliverySlotInner>,
    published: AtomicU64,
    delivered: AtomicU64,
    dropped_stale: AtomicU64,
    dropped_on_close: AtomicU64,
    coalesced_overwrites: AtomicU64,
    wake_posts: AtomicU64,
    wake_post_failures: AtomicU64,
    peak_pending_bytes: AtomicUsize,
}

impl Default for PreviewDeliverySlot {
    fn default() -> Self {
        Self::new_closed()
    }
}

impl PreviewDeliverySlot {
    #[must_use]
    pub fn new_closed() -> Self {
        Self {
            inner: Mutex::new(PreviewDeliverySlotInner {
                hwnd: BridgeHwnd(0),
                notify_msg: 0,
                window_generation: 0,
                active_request_id: 0,
                active_target_path: String::new(),
                active_content_revision: 0,
                closed: true,
                wake_posted: false,
                pending: None,
                post_wake_hook: None,
            }),
            published: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            dropped_stale: AtomicU64::new(0),
            dropped_on_close: AtomicU64::new(0),
            coalesced_overwrites: AtomicU64::new(0),
            wake_posts: AtomicU64::new(0),
            wake_post_failures: AtomicU64::new(0),
            peak_pending_bytes: AtomicUsize::new(0),
        }
    }

    #[must_use]
    pub fn new_open(hwnd: BridgeHwnd, notify_msg: u32, window_generation: u64) -> Self {
        let slot = Self::new_closed();
        slot.bind(hwnd, notify_msg, window_generation);
        slot
    }

    /// Rebinds this slot to a live window generation, dropping any stale pending payload.
    pub fn bind(&self, hwnd: BridgeHwnd, notify_msg: u32, window_generation: u64) {
        let mut inner = self.inner.lock();
        if inner.pending.take().is_some() {
            self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
        }
        inner.hwnd = hwnd;
        inner.notify_msg = notify_msg;
        inner.window_generation = window_generation;
        inner.active_request_id = 0;
        inner.active_target_path.clear();
        inner.active_content_revision = 0;
        inner.closed = false;
        inner.wake_posted = false;
    }

    /// Registers the active request identity and drops any superseded pending payload.
    pub fn set_active_request(&self, request_id: u64, target_path: &str) {
        self.set_active_request_with_revision(request_id, target_path, 0);
    }

    /// Registers the active request identity and content revision, dropping superseded payloads (H3).
    pub fn set_active_request_with_revision(
        &self,
        request_id: u64,
        target_path: &str,
        content_revision: u64,
    ) {
        let mut inner = self.inner.lock();
        if inner.closed {
            return;
        }
        inner.active_request_id = request_id;
        inner.active_target_path.clear();
        inner.active_target_path.push_str(target_path);
        inner.active_content_revision = content_revision;
        if inner.pending.take().is_some() {
            self.dropped_stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Revokes the active request identity before early exits and drops any pending payload.
    pub fn invalidate_request(&self) {
        let mut inner = self.inner.lock();
        inner.active_request_id = 0;
        inner.active_target_path.clear();
        inner.active_content_revision = 0;
        if inner.pending.take().is_some() {
            self.dropped_stale.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Closes admission permanently for this window generation and releases any pending payload.
    pub fn close(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner.hwnd = BridgeHwnd(0);
        inner.active_request_id = 0;
        inner.active_target_path.clear();
        inner.active_content_revision = 0;
        inner.wake_posted = false;
        if inner.pending.take().is_some() {
            self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Installs an optional hook invoked immediately after a successful wake `PostMessageW`
    /// (used in deterministic race tests to pause delivery before receiver destruction).
    pub fn set_post_wake_hook(&self, hook: Option<WakePostHook>) {
        self.inner.lock().post_wake_hook = hook;
    }

    #[must_use]
    pub fn window_generation(&self) -> u64 {
        self.inner.lock().window_generation
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    /// Publishes `delivery` if receiver admission is open and target/request/generation match.
    pub fn publish(&self, delivery: PreviewDelivery) -> bool {
        let req_id = delivery.request_id;
        let payload_bytes = delivery.result.pixels_bgra.len() + delivery.result.text.len();

        let (should_post, hwnd, notify_msg, win_gen, post_hook) = {
            let mut inner = self.inner.lock();
            if inner.closed || delivery.window_generation != inner.window_generation {
                self.dropped_stale.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if inner.active_request_id != 0
                && (delivery.request_id != inner.active_request_id
                    || (!inner.active_target_path.is_empty()
                        && !windows_path_equal(&delivery.target_path, &inner.active_target_path))
                    || (inner.active_content_revision != 0
                        && delivery.content_revision != inner.active_content_revision))
            {
                self.dropped_stale.fetch_add(1, Ordering::Relaxed);
                return false;
            }

            if inner.pending.replace(delivery).is_some() {
                self.coalesced_overwrites.fetch_add(1, Ordering::Relaxed);
            }
            self.published.fetch_add(1, Ordering::Relaxed);
            self.peak_pending_bytes
                .fetch_max(payload_bytes, Ordering::Relaxed);

            let should_post = !inner.wake_posted && inner.hwnd.0 != 0 && inner.notify_msg != 0;
            if should_post {
                inner.wake_posted = true;
            }
            (
                should_post,
                inner.hwnd,
                inner.notify_msg,
                inner.window_generation,
                inner.post_wake_hook.clone(),
            )
        };

        if should_post {
            let raw_hwnd = HWND(hwnd.0 as *mut c_void);
            // SAFETY: Wake-only notification (`LPARAM(0)`); receiver owns payload inside slot.
            let posted = unsafe {
                PostMessageW(
                    Some(raw_hwnd),
                    notify_msg,
                    WPARAM(win_gen as usize),
                    LPARAM(0),
                )
                .is_ok()
            };
            if !posted {
                self.wake_post_failures.fetch_add(1, Ordering::Relaxed);
                let mut inner = self.inner.lock();
                if inner.window_generation == win_gen {
                    inner.wake_posted = false;
                    if inner
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.request_id == req_id)
                    {
                        inner.pending = None;
                        self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
                    }
                }
                return false;
            }
            self.wake_posts.fetch_add(1, Ordering::Relaxed);
            if let Some(hook) = post_hook {
                hook(req_id);
            }
        }
        true
    }

    /// Takes the pending delivery only if open and matching window generation, request id, and target.
    #[must_use]
    pub fn take_ready(
        &self,
        expected_window_gen: u64,
        expected_request_id: u64,
        expected_target_path: &str,
    ) -> Option<PreviewDelivery> {
        self.take_ready_with_revision(
            expected_window_gen,
            expected_request_id,
            expected_target_path,
            0,
        )
    }

    /// Takes the pending delivery only if open and matching window generation, request id,
    /// target path, and optional content revision fingerprint (H3).
    #[must_use]
    pub fn take_ready_with_revision(
        &self,
        expected_window_gen: u64,
        expected_request_id: u64,
        expected_target_path: &str,
        expected_content_revision: u64,
    ) -> Option<PreviewDelivery> {
        let mut inner = self.inner.lock();
        inner.wake_posted = false;
        let pending = inner.pending.take()?;
        if inner.closed
            || pending.window_generation != expected_window_gen
            || expected_request_id == 0
            || pending.request_id != expected_request_id
            || (!expected_target_path.is_empty()
                && !windows_path_equal(&pending.target_path, expected_target_path))
            || (expected_content_revision != 0
                && pending.content_revision != expected_content_revision)
        {
            self.dropped_stale.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.delivered.fetch_add(1, Ordering::Relaxed);
        Some(pending)
    }

    /// Takes the latest pending delivery without filtering by request id (for simple test hosts).
    #[must_use]
    pub fn take_latest(&self) -> Option<PreviewDelivery> {
        let mut inner = self.inner.lock();
        inner.wake_posted = false;
        let pending = inner.pending.take()?;
        if inner.closed {
            self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.delivered.fetch_add(1, Ordering::Relaxed);
        Some(pending)
    }

    #[must_use]
    pub fn metrics(&self) -> PreviewDeliveryMetrics {
        let current_pending_bytes = self
            .inner
            .lock()
            .pending
            .as_ref()
            .map_or(0, |d| d.result.pixels_bgra.len() + d.result.text.len());
        PreviewDeliveryMetrics {
            published: self.published.load(Ordering::Relaxed),
            delivered: self.delivered.load(Ordering::Relaxed),
            dropped_stale: self.dropped_stale.load(Ordering::Relaxed),
            dropped_on_close: self.dropped_on_close.load(Ordering::Relaxed),
            coalesced_overwrites: self.coalesced_overwrites.load(Ordering::Relaxed),
            wake_posts: self.wake_posts.load(Ordering::Relaxed),
            wake_post_failures: self.wake_post_failures.load(Ordering::Relaxed),
            peak_pending_bytes: self.peak_pending_bytes.load(Ordering::Relaxed),
            current_pending_bytes,
        }
    }
}

struct PendingWorkItem {
    request_id: u64,
    path: String,
    cancellation: Arc<AtomicBool>,
    descriptor: BridgePreviewDescriptor,
    ready_at: Instant,
}

struct InFlightWorkItem {
    request_id: u64,
    path: String,
    cancellation: Arc<AtomicBool>,
}

struct SharedState {
    stopping: bool,
    pending_work: Option<PendingWorkItem>,
    in_flight: Vec<InFlightWorkItem>,
    active_cancellation: Option<Arc<AtomicBool>>,
    active_path: String,
    request_id: u64,
    alive_workers: usize,
}

struct BackgroundReaper {
    queue: Mutex<VecDeque<JoinHandle<()>>>,
    running: AtomicBool,
}

fn background_reaper() -> &'static BackgroundReaper {
    static REAPER: OnceLock<BackgroundReaper> = OnceLock::new();
    REAPER.get_or_init(|| BackgroundReaper {
        queue: Mutex::new(VecDeque::new()),
        running: AtomicBool::new(false),
    })
}

fn enqueue_retired_workers(handles: Vec<JoinHandle<()>>) {
    if handles.is_empty() {
        return;
    }
    let reaper = background_reaper();
    {
        let mut q = reaper.queue.lock();
        q.extend(handles);
    }
    if reaper
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let _ = thread::Builder::new()
            .name("ff-preview-reaper".to_owned())
            .spawn(|| {
                let reaper = background_reaper();
                loop {
                    let next = {
                        let mut q = reaper.queue.lock();
                        if let Some(h) = q.pop_front() {
                            Some(h)
                        } else {
                            reaper.running.store(false, Ordering::Release);
                            None
                        }
                    };
                    let Some(handle) = next else {
                        // Re-check once after clearing `running` to avoid a lost wakeup.
                        let has_more = !reaper.queue.lock().is_empty();
                        if has_more
                            && reaper
                                .running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            continue;
                        }
                        return;
                    };
                    let _ = handle.join();
                }
            });
    }
}

/// Asynchronous 2-worker preview controller implementing [`PreviewHost`].
pub struct PreviewController {
    providers: Arc<Vec<Box<dyn PreviewProvider>>>,
    delivery_slot: Option<Arc<PreviewDeliverySlot>>,
    coalesce_delay: Duration,
    provider_invocations: Arc<AtomicU64>,
    state: Arc<Mutex<SharedState>>,
    work_available: Arc<Condvar>,
    idle_cv: Arc<Condvar>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

fn default_providers() -> Vec<Box<dyn PreviewProvider>> {
    vec![
        Box::new(ImagePreviewProvider),
        Box::new(ArchivePreviewProvider),
        Box::new(TextPreviewProvider),
        Box::new(ShellThumbnailPreviewProvider),
    ]
}

impl PreviewController {
    /// Creates a `PreviewController` backed by a receiver-owned [`PreviewDeliverySlot`]
    /// that posts wake-only notifications (`LPARAM(0)`) to `(notify_hwnd, notify_msg)`.
    #[must_use]
    pub fn new(notify_hwnd: BridgeHwnd, notify_msg: u32) -> Self {
        let slot = Arc::new(PreviewDeliverySlot::new_open(notify_hwnd, notify_msg, 1));
        Self::with_delivery_slot(slot)
    }

    /// Creates a `PreviewController` delivering results into a caller-owned [`PreviewDeliverySlot`].
    #[must_use]
    pub fn with_delivery_slot(slot: Arc<PreviewDeliverySlot>) -> Self {
        Self::with_providers_and_slot(default_providers(), slot, K_DEFAULT_COALESCE_DELAY)
    }

    /// Creates a `PreviewController` with custom providers, a receiver-owned delivery slot,
    /// and an explicit pre-decode coalescing delay.
    #[must_use]
    pub fn with_providers_and_slot(
        providers: Vec<Box<dyn PreviewProvider>>,
        slot: Arc<PreviewDeliverySlot>,
        coalesce_delay: Duration,
    ) -> Self {
        let slot_for_worker = Arc::clone(&slot);
        let completion: Arc<dyn Fn(u64, String, u64, BridgePreviewResult) + Send + Sync> =
            Arc::new(move |req_id, path, content_revision, result| {
                let win_gen = slot_for_worker.window_generation();
                let _ = slot_for_worker.publish(PreviewDelivery {
                    window_generation: win_gen,
                    request_id: req_id,
                    target_path: path,
                    content_revision,
                    result,
                });
            });
        Self::build(providers, Some(slot), completion, coalesce_delay)
    }

    /// Creates a `PreviewController` with a custom completion callback.
    #[must_use]
    pub fn with_completion(completion: PreviewCompletion) -> Self {
        Self::with_providers_and_completion(
            default_providers(),
            completion,
            K_DEFAULT_COALESCE_DELAY,
        )
    }

    /// Creates a `PreviewController` with custom providers, callback, and pre-decode coalesce delay.
    #[must_use]
    pub fn with_providers_and_completion(
        providers: Vec<Box<dyn PreviewProvider>>,
        completion: PreviewCompletion,
        coalesce_delay: Duration,
    ) -> Self {
        let completion_arc: Arc<dyn Fn(u64, String, u64, BridgePreviewResult) + Send + Sync> =
            Arc::new(move |req_id, _path, _rev, result| completion(req_id, result));
        Self::build(providers, None, completion_arc, coalesce_delay)
    }

    fn build(
        providers: Vec<Box<dyn PreviewProvider>>,
        delivery_slot: Option<Arc<PreviewDeliverySlot>>,
        completion: Arc<dyn Fn(u64, String, u64, BridgePreviewResult) + Send + Sync>,
        coalesce_delay: Duration,
    ) -> Self {
        let providers = Arc::new(providers);
        let provider_invocations = Arc::new(AtomicU64::new(0));
        let state = Arc::new(Mutex::new(SharedState {
            stopping: false,
            pending_work: None,
            in_flight: Vec::new(),
            active_cancellation: None,
            active_path: String::new(),
            request_id: 0,
            alive_workers: 2,
        }));
        let work_available = Arc::new(Condvar::new());
        let idle_cv = Arc::new(Condvar::new());

        let mut handles = Vec::with_capacity(2);
        for _ in 0..2 {
            let p = Arc::clone(&providers);
            let c = Arc::clone(&completion);
            let s = Arc::clone(&state);
            let wa = Arc::clone(&work_available);
            let ic = Arc::clone(&idle_cv);
            let inv = Arc::clone(&provider_invocations);
            handles.push(thread::spawn(move || worker_loop(p, c, s, wa, ic, inv)));
        }

        Self {
            providers,
            delivery_slot,
            coalesce_delay,
            provider_invocations,
            state,
            work_available,
            idle_cv,
            workers: Mutex::new(handles),
        }
    }

    /// Returns the receiver-owned [`PreviewDeliverySlot`] when created with slot-based delivery.
    #[must_use]
    pub fn delivery_slot(&self) -> Option<Arc<PreviewDeliverySlot>> {
        self.delivery_slot.clone()
    }

    /// Number of times providers were actually invoked (excludes coalesced-away requests).
    #[must_use]
    pub fn provider_invocations(&self) -> u64 {
        self.provider_invocations.load(Ordering::Relaxed)
    }

    /// Retires this controller without blocking the UI thread on stuck providers (H4).
    ///
    /// Admission on the delivery slot is closed immediately and all queued/in-flight work is
    /// cancelled. Idle workers are joined inline within a short grace window so OS thread
    /// handles return to baseline promptly; any worker still blocked inside a slow provider
    /// is handed to the bounded background reaper.
    pub fn retire_nonblocking(self) {
        if let Some(slot) = self.delivery_slot.as_ref() {
            slot.close();
        }
        let had_in_flight = {
            let mut st = self.state.lock();
            st.stopping = true;
            if let Some(c) = st.active_cancellation.as_ref() {
                c.store(true, Ordering::Release);
            }
            for active in &st.in_flight {
                active.cancellation.store(true, Ordering::Release);
            }
            st.active_path.clear();
            st.pending_work = None;
            !st.in_flight.is_empty()
        };
        self.work_available.notify_all();
        self.idle_cv.notify_all();

        let handles: Vec<JoinHandle<()>> = self.workers.lock().drain(..).collect();
        if handles.is_empty() {
            return;
        }
        if !had_in_flight {
            let mut st = self.state.lock();
            let deadline = Instant::now() + Duration::from_millis(25);
            while st.alive_workers > 0 {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let _ = self.idle_cv.wait_for(&mut st, deadline - now);
            }
            if st.alive_workers == 0 {
                drop(st);
                for h in handles {
                    let _ = h.join();
                }
                return;
            }
        }
        enqueue_retired_workers(handles);
    }

    /// Evaluates providers synchronously (useful in unit tests and prechecks).
    #[must_use]
    pub fn evaluate_sync(&self, descriptor: &BridgePreviewDescriptor) -> BridgePreviewResult {
        let cancel = AtomicBool::new(false);
        let (res, file_size) = evaluate_with_metadata(&self.providers, descriptor, &cancel, None);
        to_bridge_result(res, file_size)
    }
}

fn to_bridge_result(res: PreviewResult, file_size_bytes: u64) -> BridgePreviewResult {
    BridgePreviewResult {
        kind: match res.kind {
            PreviewKind::None => BridgePreviewKind::None,
            PreviewKind::Text => BridgePreviewKind::Text,
            PreviewKind::Image => BridgePreviewKind::Image,
        },
        state: match res.state {
            PreviewState::Ready => BridgePreviewState::Ready,
            PreviewState::Unsupported => BridgePreviewState::Unsupported,
            PreviewState::TooLarge => BridgePreviewState::TooLarge,
            PreviewState::PermissionDenied => BridgePreviewState::PermissionDenied,
            PreviewState::Unavailable => BridgePreviewState::Unavailable,
            PreviewState::CloudPlaceholder => BridgePreviewState::CloudPlaceholder,
            PreviewState::Loading => BridgePreviewState::Loading,
            PreviewState::Disabled => BridgePreviewState::Disabled,
        },
        text: res.text,
        pixels_bgra: res.pixels,
        width: res.width,
        height: res.height,
        source_width: res.source_width,
        source_height: res.source_height,
        file_size_bytes,
        truncated: res.truncated,
        is_archive_listing: res.is_archive_listing,
    }
}

fn evaluate_with_metadata(
    providers: &[Box<dyn PreviewProvider>],
    descriptor: &BridgePreviewDescriptor,
    cancelled: &AtomicBool,
    invocations: Option<&AtomicU64>,
) -> (PreviewResult, u64) {
    if cancelled.load(Ordering::Acquire) {
        return (PreviewResult::default(), descriptor.size_bytes);
    }

    let mut effective_size = descriptor.size_bytes;
    let mut effective_attrs = descriptor.attributes;
    let mut effective_is_dir = descriptor.is_directory
        || (effective_attrs != INVALID_FILE_ATTRIBUTES
            && (effective_attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0);

    // Resolve slow path-dependent metadata off the UI thread when `enforce_max_bytes`
    // is enabled or attributes/size were not pre-populated (H7). Never opens file streams.
    if !descriptor.path.is_empty()
        && (descriptor.enforce_max_bytes || (effective_attrs == 0 && !effective_is_dir))
    {
        let ext_w = extended_length_path_wide(&descriptor.path);
        let mut attr_data = WIN32_FILE_ATTRIBUTE_DATA::default();
        // SAFETY: Metadata-only Win32 attribute query; never opens or hydrates cloud files.
        let got_attr = unsafe {
            GetFileAttributesExW(
                PCWSTR(ext_w.as_ptr()),
                GetFileExInfoStandard,
                (&raw mut attr_data).cast::<c_void>(),
            )
            .is_ok()
        };
        if got_attr {
            if effective_attrs == 0 {
                effective_attrs = attr_data.dwFileAttributes;
            }
            if (attr_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                effective_is_dir = true;
            }
            if effective_size == 0 {
                effective_size =
                    (u64::from(attr_data.nFileSizeHigh) << 32) | u64::from(attr_data.nFileSizeLow);
            }
        }
    }

    if effective_is_dir {
        return (
            PreviewResult {
                state: PreviewState::Unsupported,
                ..Default::default()
            },
            0,
        );
    }

    let mut enriched = descriptor.clone();
    enriched.attributes = effective_attrs;
    enriched.size_bytes = effective_size;
    enriched.is_directory = effective_is_dir;

    if is_cloud_placeholder_descriptor(&enriched) {
        return (
            PreviewResult {
                state: PreviewState::CloudPlaceholder,
                ..Default::default()
            },
            effective_size,
        );
    }

    if enriched.enforce_max_bytes && enriched.max_bytes > 0 && effective_size > enriched.max_bytes {
        return (
            PreviewResult {
                state: PreviewState::TooLarge,
                ..Default::default()
            },
            effective_size,
        );
    }

    if let Some(counter) = invocations {
        counter.fetch_add(1, Ordering::Relaxed);
    }
    let result = run_providers(providers, &enriched, cancelled);
    (result, effective_size)
}

fn run_providers(
    providers: &[Box<dyn PreviewProvider>],
    descriptor: &BridgePreviewDescriptor,
    cancelled: &AtomicBool,
) -> PreviewResult {
    if is_directory_descriptor(descriptor) {
        return PreviewResult {
            state: PreviewState::Unsupported,
            ..Default::default()
        };
    }
    if is_cloud_placeholder_descriptor(descriptor) {
        return PreviewResult {
            state: PreviewState::CloudPlaceholder,
            ..Default::default()
        };
    }

    for pass in [MatchResult::ExtensionMatch, MatchResult::ContentSniffMatch] {
        for provider in providers {
            if cancelled.load(Ordering::Acquire) {
                return PreviewResult::default();
            }
            if provider.check_priority(descriptor, cancelled) != pass {
                continue;
            }
            let mut result = provider.create_preview(descriptor, cancelled);
            if result.kind != PreviewKind::None || cancelled.load(Ordering::Acquire) {
                if result.kind != PreviewKind::None {
                    result.state = PreviewState::Ready;
                }
                return result;
            }
            if result.state != PreviewState::Unsupported {
                return result;
            }
        }
    }
    PreviewResult::default()
}

struct WorkerExitGuard {
    state: Arc<Mutex<SharedState>>,
    idle_cv: Arc<Condvar>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock();
        st.alive_workers = st.alive_workers.saturating_sub(1);
        self.idle_cv.notify_all();
    }
}

fn worker_loop(
    providers: Arc<Vec<Box<dyn PreviewProvider>>>,
    completion: Arc<dyn Fn(u64, String, u64, BridgePreviewResult) + Send + Sync>,
    state: Arc<Mutex<SharedState>>,
    work_available: Arc<Condvar>,
    idle_cv: Arc<Condvar>,
    provider_invocations: Arc<AtomicU64>,
) {
    let _exit_guard = WorkerExitGuard {
        state: Arc::clone(&state),
        idle_cv: Arc::clone(&idle_cv),
    };

    loop {
        let item = {
            let mut st = state.lock();
            loop {
                if st.stopping {
                    return;
                }
                let Some(ready_at) = st.pending_work.as_ref().map(|p| p.ready_at) else {
                    work_available.wait(&mut st);
                    continue;
                };
                // Pre-decode coalescing window (H7): wait until `ready_at` BEFORE popping
                // and decoding so rapid navigation bursts supersede obsolete targets cheaply.
                let now = Instant::now();
                if now < ready_at {
                    let _ = work_available.wait_for(&mut st, ready_at - now);
                    continue;
                }
                let Some(item) = st.pending_work.take() else {
                    continue;
                };
                if item.cancellation.load(Ordering::Acquire) {
                    continue;
                }
                st.in_flight.push(InFlightWorkItem {
                    request_id: item.request_id,
                    path: item.path.clone(),
                    cancellation: Arc::clone(&item.cancellation),
                });
                break item;
            }
        };

        let (result, file_size) = {
            let _com = CoInitGuard::mta();
            evaluate_with_metadata(
                &providers,
                &item.descriptor,
                &item.cancellation,
                Some(&provider_invocations),
            )
        };

        let still_current = {
            let mut st = state.lock();
            st.in_flight.retain(|e| e.request_id != item.request_id);
            let current = !st.stopping
                && st
                    .active_cancellation
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &item.cancellation))
                && st.request_id == item.request_id;
            idle_cv.notify_all();
            current
        };

        if still_current && !item.cancellation.load(Ordering::Acquire) {
            completion(
                item.request_id,
                item.path,
                item.descriptor.content_revision,
                to_bridge_result(result, file_size),
            );
        }
    }
}

impl PreviewHost for PreviewController {
    fn request(&self, descriptor: BridgePreviewDescriptor) -> u64 {
        let cancellation = Arc::new(AtomicBool::new(false));
        let ready_at = Instant::now() + self.coalesce_delay;
        let path_for_slot = descriptor.path.clone();
        let rev_for_slot = descriptor.content_revision;
        let req_id = {
            let mut st = self.state.lock();
            if let Some(prev) = st.active_cancellation.as_ref() {
                prev.store(true, Ordering::Release);
            }
            st.active_cancellation = Some(Arc::clone(&cancellation));
            st.active_path = descriptor.path.clone();
            st.request_id = st.request_id.wrapping_add(1).max(1);
            let id = st.request_id;
            if let Some(old) = st.pending_work.take() {
                old.cancellation.store(true, Ordering::Release);
            }
            st.pending_work = Some(PendingWorkItem {
                request_id: id,
                path: descriptor.path.clone(),
                cancellation,
                descriptor,
                ready_at,
            });
            if let Some(slot) = self.delivery_slot.as_ref() {
                slot.set_active_request_with_revision(id, &path_for_slot, rev_for_slot);
            }
            id
        };
        self.work_available.notify_one();
        req_id
    }

    fn clear(&self) {
        let mut st = self.state.lock();
        if let Some(prev) = st.active_cancellation.as_ref() {
            prev.store(true, Ordering::Release);
        }
        for active in &st.in_flight {
            active.cancellation.store(true, Ordering::Release);
        }
        st.active_path.clear();
        st.request_id = st.request_id.wrapping_add(1);
        if let Some(old) = st.pending_work.take() {
            old.cancellation.store(true, Ordering::Release);
        }
        if let Some(slot) = self.delivery_slot.as_ref() {
            slot.invalidate_request();
        }
    }

    fn cancel_and_wait_for_paths(&self, target_paths: &[String], timeout_ms: u32) {
        if target_paths.is_empty() {
            return;
        }
        let matches_any = |candidate: &str| -> bool {
            if candidate.is_empty() {
                return false;
            }
            target_paths
                .iter()
                .any(|target| is_same_or_descendant_windows_path(candidate, target))
        };

        let mut st = self.state.lock();
        if matches_any(&st.active_path) {
            if let Some(c) = st.active_cancellation.as_ref() {
                c.store(true, Ordering::Release);
            }
            st.active_path.clear();
            st.request_id = st.request_id.wrapping_add(1);
            if let Some(slot) = self.delivery_slot.as_ref() {
                slot.invalidate_request();
            }
        }
        if let Some(pending) = st.pending_work.as_ref()
            && matches_any(&pending.path)
        {
            pending.cancellation.store(true, Ordering::Release);
            st.pending_work = None;
        }
        for active in &st.in_flight {
            if matches_any(&active.path) {
                active.cancellation.store(true, Ordering::Release);
            }
        }

        let deadline = std::time::Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        while !st.stopping && st.in_flight.iter().any(|entry| matches_any(&entry.path)) {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = self.idle_cv.wait_for(&mut st, deadline - now);
        }
    }
}

impl Drop for PreviewController {
    fn drop(&mut self) {
        if let Some(slot) = self.delivery_slot.as_ref() {
            slot.close();
        }
        {
            let mut st = self.state.lock();
            st.stopping = true;
            if let Some(c) = st.active_cancellation.as_ref() {
                c.store(true, Ordering::Release);
            }
            for active in &st.in_flight {
                active.cancellation.store(true, Ordering::Release);
            }
            st.active_path.clear();
            st.pending_work = None;
        }
        self.work_available.notify_all();
        self.idle_cv.notify_all();
        let handles: Vec<JoinHandle<()>> = self.workers.lock().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_safety_never_treats_unpinned_alone_as_dehydrated() {
        assert!(!is_dehydrated_cloud_placeholder(
            FILE_ATTRIBUTE_UNPINNED.0,
            0
        ));
        assert!(is_dehydrated_cloud_placeholder(FILE_ATTRIBUTE_OFFLINE.0, 0));
        assert!(is_dehydrated_cloud_placeholder(
            FILE_ATTRIBUTE_RECALL_ON_OPEN.0,
            0
        ));
        assert!(is_dehydrated_cloud_placeholder(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0,
            0
        ));
    }

    #[test]
    fn preview_controller_handles_text_and_zip_and_cloud_placeholder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let txt_path = dir.path().join("notes.rs");
        std::fs::write(&txt_path, "fn main() {\n    println!(\"fast\");\n}\n").expect("write rs");

        let (tx, rx) = crossbeam_channel::unbounded();
        let ctrl = PreviewController::with_completion(Box::new(move |id, res| {
            let _ = tx.send((id, res));
        }));

        let id = ctrl.request(BridgePreviewDescriptor {
            path: txt_path.to_string_lossy().into_owned(),
            size_bytes: 38,
            ..Default::default()
        });
        let (got_id, res) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("recv preview");
        assert_eq!(got_id, id);
        assert_eq!(res.kind, BridgePreviewKind::Text);
        assert_eq!(res.state, BridgePreviewState::Ready);
        assert!(res.text.contains("println!"));

        // Cloud placeholder attribute short-circuits without reading file bytes.
        let cloud_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
            path: txt_path.to_string_lossy().into_owned(),
            attributes: FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0,
            ..Default::default()
        });
        assert_eq!(cloud_res.state, BridgePreviewState::CloudPlaceholder);
    }
}
