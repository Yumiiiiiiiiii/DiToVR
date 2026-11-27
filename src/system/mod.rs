use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::sleep;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    AllocConsole, AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

static CONSOLE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Check the current process token before loading local OpenVR code.
pub fn has_unelevated_token() -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token = std::ptr::null_mut();
    // SAFETY: The output pointer receives an owned token handle on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut written = 0;
    // SAFETY: The token is open and the output buffer matches TokenElevation.
    let ok = unsafe {
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        );
        CloseHandle(token);
        ok
    };
    ok != 0 && elevation.TokenIsElevated == 0
}

/// PlayAudio accepts a file URL, while SendNotification resolves built-in names in its UI.
/// Locate the running XSOverlay's own sound, without reading Steam or user configuration.
pub fn xsoverlay_sound_file(sound: &str) -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let file = match sound {
        "default" => "Notification_Default.ogg",
        "error" => "Notification_Error.ogg",
        "warning" => "Notification_Warning.ogg",
        _ => return None,
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                if String::from_utf16_lossy(&entry.szExeFile[..end])
                    .eq_ignore_ascii_case("XSOverlay.exe")
                {
                    let process =
                        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                    if !process.is_null() {
                        let mut buffer = vec![0u16; 32768];
                        let mut size = buffer.len() as u32;
                        if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size)
                            != 0
                        {
                            let executable = std::path::PathBuf::from(String::from_utf16_lossy(
                                &buffer[..size as usize],
                            ));
                            if let Some(directory) = executable.parent() {
                                let root = directory.join("XSOverlay_Data/StreamingAssets");
                                found = [
                                    root.join("Plugins/Applications/_UI/Default/Sounds")
                                        .join(file),
                                    root.join("Sounds").join(file),
                                ]
                                .into_iter()
                                .find(|path| path.is_file());
                            }
                        }
                        CloseHandle(process);
                    }
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        found
    }
}

pub fn attach_console() {
    CONSOLE_REQUESTED.store(true, Ordering::SeqCst);
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
            if stdout.is_null() || stdout == INVALID_HANDLE_VALUE {
                AllocConsole();
            }
        }
    }
}

pub fn init_display_scaling() {
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct VrProcessSnapshot {
    pub steamvr: bool,
    pub xsoverlay: bool,
}

impl VrProcessSnapshot {
    fn observe(&mut self, name: &[u16]) {
        let matches = |target: &[u8]| {
            name.len() == target.len()
                && name.iter().zip(target).all(|(&wide, &ascii)| {
                    wide <= 0x7f && (wide as u8).eq_ignore_ascii_case(&ascii)
                })
        };
        self.steamvr |= [
            b"vrserver.exe".as_slice(),
            b"vrmonitor.exe",
            b"vrcompositor.exe",
        ]
        .into_iter()
        .any(matches);
        self.xsoverlay |= matches(b"xsoverlay.exe");
    }
}

pub(crate) fn vr_process_snapshot() -> Option<VrProcessSnapshot> {
    if cfg!(test) {
        return None;
    }
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }

        let mut pe32: PROCESSENTRY32W = std::mem::zeroed();
        pe32.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snapshot, &mut pe32) == 0 {
            CloseHandle(snapshot);
            return None;
        }
        let mut processes = VrProcessSnapshot::default();
        loop {
            let len = pe32
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(pe32.szExeFile.len());
            processes.observe(&pe32.szExeFile[..len]);
            if (processes.steamvr && processes.xsoverlay)
                || Process32NextW(snapshot, &mut pe32) == 0
            {
                break;
            }
        }
        CloseHandle(snapshot);
        Some(processes)
    }
}

/// SteamVR's own process state, with `None` when process enumeration fails.
pub(crate) fn steamvr_process_running() -> Option<bool> {
    vr_process_snapshot().map(|processes| processes.steamvr)
}

/// SteamVR や XSOverlay のプロセスが現在起動しているか確認する
pub fn is_steamvr_running() -> bool {
    vr_process_snapshot().is_none_or(|processes| processes.steamvr || processes.xsoverlay)
}

/// SteamVR の終了を定期監視し、終了したと判断したらアプリ自動終了シグナルを送る
pub async fn steamvr_monitor_loop(shutdown_tx: tokio::sync::mpsc::Sender<()>) {
    let mut consecutive_not_running = 0;
    let mut steamvr_was_running = tokio::task::spawn_blocking(is_steamvr_running)
        .await
        .unwrap_or(true);

    loop {
        sleep(Duration::from_secs(3)).await;

        let running = tokio::task::spawn_blocking(is_steamvr_running)
            .await
            .unwrap_or(true);

        if running {
            steamvr_was_running = true;
            consecutive_not_running = 0;
        } else if steamvr_was_running {
            consecutive_not_running += 1;
            if consecutive_not_running >= 2 {
                println!("\n🛑 [SteamVR終了検知] SteamVR の終了を検知しました。アプリを自動終了します...");
                let _ = shutdown_tx.send(()).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VrProcessSnapshot;

    fn classify(names: &[&str]) -> VrProcessSnapshot {
        let mut processes = VrProcessSnapshot::default();
        for name in names {
            processes.observe(&name.encode_utf16().collect::<Vec<_>>());
        }
        processes
    }

    #[test]
    fn classifies_steamvr_and_xsoverlay_independently() {
        for name in ["VRSERVER.EXE", "vrmonitor.exe", "VrCompositor.Exe"] {
            let steamvr = classify(&[name]);
            assert!(steamvr.steamvr && !steamvr.xsoverlay);
            let both = classify(&["XSOverlay.exe", name]);
            assert!(both.steamvr && both.xsoverlay);
        }
        let overlay = classify(&["XSOverlay.ExE"]);
        assert!(!overlay.steamvr && overlay.xsoverlay);
        assert_eq!(
            classify(&["vrserver.exe.old", "XSOverlay", "vrſerver.exe", "Steam.exe"]),
            VrProcessSnapshot::default()
        );
    }
}
