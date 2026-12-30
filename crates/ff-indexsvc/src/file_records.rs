//! Reads single file records and clusters of an NTFS volume for [`parse_mft_file`].
//!
//! [`parse_mft_file`]: ff_ntfs_parser::mft::parse_mft_file

use std::mem::{offset_of, size_of};

use ff_ntfs_parser::mft::{FixupResult, MftExtent, MftSource, apply_fixup_and_validate};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, ReadFile, SetFilePointerEx};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_FILE_RECORD, NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER,
    NTFS_VOLUME_DATA_BUFFER,
};

const K_MFT_SEGMENT_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Moves the file pointer of the volume handle, so other readers must seek before they read.
pub(crate) struct VolumeFileRecords {
    volume: HANDLE,
    record_size: usize,
    bytes_per_sector: u32,
    bytes_per_cluster: u64,
    output: Vec<u8>,
}

impl VolumeFileRecords {
    /// `volume` must stay open as long as this is used.
    pub(crate) fn new(volume: HANDLE, geometry: &NTFS_VOLUME_DATA_BUFFER) -> Self {
        let record_size = geometry.BytesPerFileRecordSegment as usize;
        let header = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
        Self {
            volume,
            record_size,
            bytes_per_sector: geometry.BytesPerSector,
            bytes_per_cluster: u64::from(geometry.BytesPerCluster),
            output: vec![0; header + record_size],
        }
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Option<()> {
        let offset = i64::try_from(offset).ok()?;
        let length = u32::try_from(buffer.len()).ok()?;
        let mut read = 0u32;
        // SAFETY: `volume` is open, and `buffer` is writable for the length passed.
        let ok = unsafe {
            SetFilePointerEx(self.volume, offset, std::ptr::null_mut(), FILE_BEGIN) != 0
                && ReadFile(
                    self.volume,
                    buffer.as_mut_ptr(),
                    length,
                    &raw mut read,
                    std::ptr::null_mut(),
                ) != 0
        };
        (ok && read == length).then_some(())
    }
}

impl MftSource for VolumeFileRecords {
    fn record(&mut self, segment: u64) -> Option<Vec<u8>> {
        let input = NTFS_FILE_RECORD_INPUT_BUFFER {
            FileReferenceNumber: i64::try_from(segment).ok()?,
        };
        let mut returned = 0u32;
        // SAFETY: `volume` is open; `input` and `output` match `FSCTL_GET_NTFS_FILE_RECORD`.
        let ok = unsafe {
            DeviceIoControl(
                self.volume,
                FSCTL_GET_NTFS_FILE_RECORD,
                (&raw const input).cast(),
                size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                self.output.as_mut_ptr().cast(),
                self.output.len() as u32,
                &raw mut returned,
                std::ptr::null_mut(),
            )
        } != 0;
        let number_at = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileReferenceNumber);
        let header = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
        let valid = self.output.get(..returned as usize).filter(|_| ok)?;
        let number = valid.get(number_at..)?.first_chunk::<8>()?;
        // If the record is not in use, the one before it is returned.
        if u64::from_le_bytes(*number) & K_MFT_SEGMENT_NUMBER_MASK != segment {
            return None;
        }
        let mut record = valid.get(header..header + self.record_size)?.to_vec();
        (apply_fixup_and_validate(&mut record, self.bytes_per_sector) == FixupResult::Ok)
            .then_some(record)
    }

    fn clusters(&mut self, extents: &[MftExtent], length: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for extent in extents {
            let missing = (length - out.len()) as u64;
            if missing == 0 {
                break;
            }
            let clusters = missing
                .div_ceil(self.bytes_per_cluster)
                .min(extent.cluster_count);
            let start = out.len();
            let bytes = usize::try_from(clusters.checked_mul(self.bytes_per_cluster)?).ok()?;
            out.resize(start + bytes, 0);
            let offset = extent.lcn.checked_mul(self.bytes_per_cluster)?;
            self.read_at(offset, &mut out[start..])?;
            out.truncate(length);
        }
        (out.len() == length).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;

    use super::*;

    #[test]
    fn clusters_are_joined_in_order_and_cut_to_the_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("volume");
        let bytes: Vec<u8> = (0..8u8).flat_map(|n| [n; 512]).collect();
        std::fs::write(&path, bytes).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let geometry = NTFS_VOLUME_DATA_BUFFER {
            BytesPerCluster: 512,
            BytesPerSector: 512,
            BytesPerFileRecordSegment: 1024,
            ..Default::default()
        };
        let mut records = VolumeFileRecords::new(file.as_raw_handle(), &geometry);
        let run = |lcn, cluster_count| MftExtent { lcn, cluster_count };
        let read = records.clusters(&[run(5, 2), run(1, 3)], 1100).unwrap();
        assert_eq!(read, [vec![5; 512], vec![6; 512], vec![1; 76]].concat());
        assert!(records.clusters(&[run(5, 1)], 1100).is_none());
        assert!(records.clusters(&[run(7, 2)], 1024).is_none());
    }
}
