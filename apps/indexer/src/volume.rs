//! Reading NTFS volumes: listing them, enumerating their MFT, and
//! tailing their change journals. Needs administrator rights (raw volume
//! handles), which is why this lives in the service.

use std::io;

use groveshell_search_core::index::Entry;
use groveshell_search_core::journal::JournalRecord;
use groveshell_search_core::protocol::VolumeInfo;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
    ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDriveTypeW, GetFileInformationByHandle,
    GetVolumeInformationW, GetVolumePathNamesForVolumeNameW, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL,
    FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0, READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::usn::{parse_records, to_journal};

/// `GetDriveTypeW`'s answer for a fixed disk.
const DRIVE_FIXED: u32 = 3;
const BUFFER: usize = 1 << 20;
/// How long a journal read blocks waiting for changes before returning
/// empty, so the caller can notice a stop request or a closed client.
const TAIL_TIMEOUT_SECS: u64 = 2;
const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// A handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value alone.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Opens `\\?\Volume{…}\` for raw access (the trailing backslash must go:
/// with it, the path names the root directory instead of the volume).
fn open_volume(volume_guid: &str) -> io::Result<Owned> {
    let path = wide(volume_guid.trim_end_matches('\\'));
    // SAFETY: `path` is nul-terminated and outlives the call.
    unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
        .map(Owned)
        .map_err(io::Error::from)
    }
}

fn query_journal(volume: &Owned) -> io::Result<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0u32;
    // SAFETY: the output buffer is a local struct of the size passed.
    let ok = unsafe {
        DeviceIoControl(
            volume.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut _),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut returned),
            None,
        )
    };
    match ok {
        Ok(()) => Ok(data),
        Err(e) if e.code() == ERROR_JOURNAL_NOT_ACTIVE.to_hresult() => {
            // No journal yet: create one (32 MB, grown in 8 MB steps),
            // which is what Windows itself does for most system volumes.
            let create = CREATE_USN_JOURNAL_DATA { MaximumSize: 32 << 20, AllocationDelta: 8 << 20 };
            // SAFETY: the input is a local struct of the size passed.
            unsafe {
                DeviceIoControl(
                    volume.0,
                    FSCTL_CREATE_USN_JOURNAL,
                    Some(&create as *const _ as *const _),
                    std::mem::size_of::<CREATE_USN_JOURNAL_DATA>() as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )?;
            }
            query_journal_no_create(volume)
        }
        Err(e) => Err(e.into()),
    }
}

fn query_journal_no_create(volume: &Owned) -> io::Result<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0u32;
    // SAFETY: as in `query_journal`.
    unsafe {
        DeviceIoControl(
            volume.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut _),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut returned),
            None,
        )?;
    }
    Ok(data)
}

/// The root directory's record number, from a handle on the mount point.
fn root_frn(mount: &str) -> io::Result<u64> {
    let path = wide(mount);
    // SAFETY: `path` outlives the call; the handle is closed by `Owned`.
    unsafe {
        let handle = Owned(CreateFileW(
            PCWSTR(path.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )?);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        GetFileInformationByHandle(handle.0, &mut info)?;
        Ok((((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64) & RECORD_NUMBER_MASK)
    }
}

/// Every fixed NTFS volume with a mount point, with its journal state.
/// Volumes that fail any step (no journal and creating one fails, no
/// mount point) are left out and logged.
pub fn ntfs_volumes() -> Vec<VolumeInfo> {
    let mut out = Vec::new();
    let mut name = [0u16; 64];
    // SAFETY: `name` is a local buffer of the length passed; the find
    // handle is closed below.
    let Ok(find) = (unsafe { FindFirstVolumeW(&mut name) }) else { return out };
    loop {
        let guid = from_wide(&name);
        match describe(&guid) {
            Ok(Some(info)) => out.push(info),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "skipping a volume"),
        }
        // SAFETY: as above.
        if unsafe { FindNextVolumeW(find, &mut name) }.is_err() {
            break;
        }
    }
    // SAFETY: `find` came from FindFirstVolumeW.
    unsafe {
        let _ = FindVolumeClose(find);
    }
    out
}

fn describe(guid: &str) -> io::Result<Option<VolumeInfo>> {
    let root = wide(guid);
    let mut fs = [0u16; 32];
    // SAFETY: `root` and the buffers outlive the calls.
    unsafe {
        if GetDriveTypeW(PCWSTR(root.as_ptr())) != DRIVE_FIXED {
            return Ok(None);
        }
        if GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, None, Some(&mut fs)).is_err() {
            return Ok(None);
        }
    }
    if from_wide(&fs) != "NTFS" {
        return Ok(None);
    }
    let mut paths = vec![0u16; 1024];
    let mut len = 0u32;
    // SAFETY: as above; `paths` holds `paths.len()` units.
    unsafe {
        GetVolumePathNamesForVolumeNameW(PCWSTR(root.as_ptr()), Some(&mut paths), &mut len)?;
    }
    let mounts: Vec<String> = paths[..(len as usize).min(paths.len())]
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    let Some(first) = mounts.first() else { return Ok(None) };
    let volume = open_volume(guid)?;
    let journal = query_journal(&volume)?;
    Ok(Some(VolumeInfo {
        volume_guid: guid.to_string(),
        root_frn: root_frn(first)?,
        mounts,
        journal_id: journal.UsnJournalID,
        next_usn: journal.NextUsn,
    }))
}

/// Streams every MFT record of the volume to `sink`, in batches. Returns
/// the journal id and the USN the enumeration is consistent with: tail
/// from there to see everything that changed during and after it.
pub fn enumerate(volume_guid: &str, mut sink: impl FnMut(Vec<Entry>)) -> io::Result<(u64, i64)> {
    let volume = open_volume(volume_guid)?;
    let journal = query_journal(&volume)?;
    // Every record, whatever its last USN: limiting to the journal's
    // position would leave out files changed while this runs.
    let mut request = MFT_ENUM_DATA_V0 { StartFileReferenceNumber: 0, LowUsn: 0, HighUsn: i64::MAX };
    let mut buf = vec![0u8; BUFFER];
    loop {
        let mut returned = 0u32;
        // SAFETY: input and output are local buffers of the sizes passed.
        let ok = unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_ENUM_USN_DATA,
                Some(&request as *const _ as *const _),
                std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if let Err(e) = ok {
            if e.code() == ERROR_HANDLE_EOF.to_hresult() {
                break;
            }
            return Err(e.into());
        }
        let returned = returned as usize;
        if returned < 8 {
            break;
        }
        request.StartFileReferenceNumber = u64::from_le_bytes(buf[..8].try_into().unwrap_or_default());
        let entries: Vec<Entry> = parse_records(&buf[8..returned]).into_iter().map(|(_, _, e)| e).collect();
        sink(entries);
    }
    Ok((journal.UsnJournalID, journal.NextUsn))
}

/// How [`tail`] ended.
#[derive(Debug, PartialEq, Eq)]
pub enum TailEnd {
    /// The sink asked to stop.
    Stopped,
    /// The journal was deleted, recreated, or has overwritten `from_usn`:
    /// the client must enumerate again.
    JournalReset,
}

/// Streams journal changes from `from_usn` on. Blocks for up to two
/// seconds at a time waiting for changes; `sink` is called with each
/// batch (possibly empty) and the next USN, and stops the tail by
/// returning `false`.
pub fn tail(
    volume_guid: &str,
    journal_id: u64,
    from_usn: i64,
    mut sink: impl FnMut(Vec<JournalRecord>, i64) -> bool,
) -> io::Result<TailEnd> {
    let volume = open_volume(volume_guid)?;
    let current = query_journal_no_create(&volume)?;
    if current.UsnJournalID != journal_id || from_usn < current.FirstUsn || from_usn > current.NextUsn {
        return Ok(TailEnd::JournalReset);
    }
    let mut request = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: from_usn,
        ReasonMask: u32::MAX,
        ReturnOnlyOnClose: 0,
        Timeout: TAIL_TIMEOUT_SECS,
        BytesToWaitFor: 1,
        UsnJournalID: journal_id,
    };
    let mut buf = vec![0u8; BUFFER];
    loop {
        let mut returned = 0u32;
        // SAFETY: input and output are local buffers of the sizes passed.
        let ok = unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_READ_USN_JOURNAL,
                Some(&request as *const _ as *const _),
                std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if let Err(e) = ok {
            let code = e.code();
            if [ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_NOT_ACTIVE]
                .iter()
                .any(|c| c.to_hresult() == code)
            {
                return Ok(TailEnd::JournalReset);
            }
            return Err(e.into());
        }
        let returned = returned as usize;
        if returned < 8 {
            continue;
        }
        let next = i64::from_le_bytes(buf[..8].try_into().unwrap_or_default());
        let records: Vec<JournalRecord> =
            parse_records(&buf[8..returned]).into_iter().filter_map(|(_, reason, e)| to_journal(reason, e)).collect();
        request.StartUsn = next;
        if !sink(records, next) {
            return Ok(TailEnd::Stopped);
        }
    }
}
