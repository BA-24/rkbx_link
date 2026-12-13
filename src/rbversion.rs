// Detect the version of the running Rekordbox, so the matching offsets can be
// picked without setting keeper.rekordbox_version.

use std::path::{Path, PathBuf};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

#[cfg(target_os = "windows")]
const PROCESS_NAME: &str = "rekordbox.exe";
#[cfg(target_os = "macos")]
const PROCESS_NAME: &str = "rekordbox";

pub enum Detected {
    Version(String),
    NotRunning,
    /// Running, but its version couldn't be read (path if known)
    Unknown(Option<PathBuf>),
}

pub fn running_version() -> Detected {
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    let Some(process) = sys.processes().values().find(|p| {
        p.name()
            .to_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(PROCESS_NAME))
    }) else {
        return Detected::NotRunning;
    };
    let Some(exe) = process.exe() else {
        return Detected::Unknown(None);
    };
    match exe_version(exe).or_else(|| folder_version(exe)) {
        Some(v) => Detected::Version(v),
        None => Detected::Unknown(Some(exe.to_path_buf())),
    }
}

/// "7.2.20" from an install folder like "C:\Program Files\rekordbox\rekordbox 7.2.20\rekordbox.exe"
fn folder_version(exe: &Path) -> Option<String> {
    let folder = exe.parent()?.file_name()?.to_str()?;
    folder
        .split(' ')
        .find(|w| {
            let parts: Vec<&str> = w.split('.').collect();
            parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_string)
}

/// Product version from the exe's version resource.
#[cfg(target_os = "windows")]
fn exe_version(exe: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use winapi::ctypes::c_void;
    use winapi::um::winver::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};

    let path: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let root: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(path.as_ptr(), 0, size, buf.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }
        let mut info: *mut c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(buf.as_ptr() as *const c_void, root.as_ptr(), &mut info, &mut len) == 0 || len < 52 {
            return None;
        }
        // VS_FIXEDFILEINFO: dwProductVersionMS at 16, dwProductVersionLS at 20
        let ffi = std::slice::from_raw_parts(info as *const u8, len as usize);
        let ms = u32::from_le_bytes(ffi[16..20].try_into().ok()?);
        let ls = u32::from_le_bytes(ffi[20..24].try_into().ok()?);
        let v = (ms >> 16, ms & 0xFFFF, ls >> 16);
        if v == (0, 0, 0) {
            return None;
        }
        Some(format!("{}.{}.{}", v.0, v.1, v.2))
    }
}

/// CFBundleShortVersionString from the app bundle's Info.plist (XML plists only).
#[cfg(target_os = "macos")]
fn exe_version(exe: &Path) -> Option<String> {
    // .../rekordbox.app/Contents/MacOS/rekordbox -> .../Contents/Info.plist
    let plist = std::fs::read_to_string(exe.parent()?.parent()?.join("Info.plist")).ok()?;
    let after_key = plist.split("<key>CFBundleShortVersionString</key>").nth(1)?;
    let v = after_key.split("<string>").nth(1)?.split("</string>").next()?.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// Sort key for version strings like "7.2.20" (numeric, not lexicographic).
pub fn version_key(v: &str) -> Vec<u32> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder() {
        let p = Path::new(r"C:\Program Files\rekordbox\rekordbox 7.2.20\rekordbox.exe");
        #[cfg(target_os = "windows")]
        assert_eq!(folder_version(p).as_deref(), Some("7.2.20"));
        assert_eq!(folder_version(Path::new("/x/rekordbox/rekordbox")), None);
    }

    #[test]
    fn ordering() {
        let mut v = vec!["7.2.9", "7.2.20", "6.8.5", "7.3.0"];
        v.sort_by_key(|x| version_key(x));
        assert_eq!(v, ["6.8.5", "7.2.9", "7.2.20", "7.3.0"]);
    }
}
