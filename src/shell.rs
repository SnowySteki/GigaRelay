use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};

use windows::{
    ApplicationModel::DataTransfer::{Clipboard, DataPackage},
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Shell::{
                FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
                IFileOpenDialog, SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::{
                GetCursorPos, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED, LoadImageW,
                SendMessageW, WM_SETICON,
            },
        },
    },
};
use windows_core::{HSTRING, PCWSTR, Result, w};

use crate::archive;

// Use only the usable area so the taskbar never covers the bottom controls.
pub fn cursor_work_area() -> Option<RECT> {
    let mut point = POINT::default();
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // Both output structures live until these synchronous calls return.
    unsafe {
        GetCursorPos(&mut point).ok()?;
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then_some(info.rcWork)
    }
}

pub fn set_icon(hwnd: HWND, scale: f64) -> Result<()> {
    // Resource 1 is app.ico. LR_SHARED keeps both icon sizes alive for WinUI.
    unsafe {
        let module = GetModuleHandleW(None)?;
        for (kind, size) in [(ICON_SMALL, 16.), (ICON_BIG, 32.)] {
            let px = (size * scale).round() as i32;
            let icon = LoadImageW(
                Some(module.into()),
                PCWSTR(std::ptr::without_provenance(1)),
                IMAGE_ICON,
                px,
                px,
                LR_SHARED,
            )?;
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(kind as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
    }
    Ok(())
}

pub fn pick(hwnd: HWND, multiple: bool) -> anyhow::Result<Vec<PathBuf>> {
    // Called from the window's STA. Shell strings belong to the caller and
    // are copied to owned paths before returning them to the COM allocator.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut options = dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM;
        if multiple {
            options |= FOS_ALLOWMULTISELECT;
            dialog.SetTitle(w!("Choose folders to upload"))?;
        } else {
            dialog.SetTitle(w!("Save ZIP to"))?;
        }
        dialog.SetOptions(options)?;
        if let Err(e) = dialog.Show(Some(hwnd)) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(vec![]);
            }
            return Err(e.into());
        }
        let items = dialog.GetResults()?;
        let count = items.GetCount()?;
        archive::check_folder_count(count as usize)?;
        let mut paths = Vec::new();
        for i in 0..count {
            let ptr = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = OsString::from_wide(ptr.as_wide());
            CoTaskMemFree(Some(ptr.0.cast()));
            paths.push(path.into());
        }
        Ok(paths)
    }
}

pub fn copy(text: &str) -> Result<()> {
    let package = DataPackage::new()?;
    package.SetText(&HSTRING::from(text))?;
    Clipboard::SetContent(&package)?;
    Clipboard::Flush()
}
