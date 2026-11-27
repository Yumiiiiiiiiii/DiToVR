//! A native tray/message thread shared by the comparison hosts.
use std::{
    ptr::NonNull,
    sync::{Arc, mpsc},
    thread::JoinHandle,
    time::Duration,
};
use tray_icon::{
    Icon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};

/// Resource ID embedded by `desktop/build.rs` from `desktop/assets/icons/icon.ico`.
const APP_ICON_RESOURCE_ID: u16 = parse_resource_id(env!("DITOVR_APP_ICON_RESOURCE_ID"));
const _: () = assert!(APP_ICON_RESOURCE_ID == 1);

const fn parse_resource_id(raw: &str) -> u16 {
    let bytes = raw.as_bytes();
    assert!(
        !bytes.is_empty(),
        "DITOVR_APP_ICON_RESOURCE_ID must not be empty"
    );
    let mut value: u16 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        assert!(
            b.is_ascii_digit(),
            "DITOVR_APP_ICON_RESOURCE_ID must be an unsigned integer"
        );
        let digit = (b - b'0') as u16;
        let Some(scaled) = value.checked_mul(10) else {
            panic!("DITOVR_APP_ICON_RESOURCE_ID overflows u16");
        };
        let Some(next) = scaled.checked_add(digit) else {
            panic!("DITOVR_APP_ICON_RESOURCE_ID overflows u16");
        };
        value = next;
        i += 1;
    }
    value
}

fn system_small_icon_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON, SM_CYSMICON};
    // SAFETY: GetSystemMetrics takes well-defined system metric constants and no pointers.
    let width = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let height = unsafe { GetSystemMetrics(SM_CYSMICON) };
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(w), Ok(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

fn load_tray_icon(resource_id: u16) -> Result<Icon, String> {
    Icon::from_resource(resource_id, system_small_icon_size())
        .map_err(|_| "トレイアイコンを作成できません。".to_string())
}

#[derive(Clone, Copy)]
pub enum ShellEvent {
    Show,
    Quit,
}
pub fn is_visible(handle: usize) -> bool {
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(handle as _) != 0
            && windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(handle as _) == 0
    }
}
pub fn set_visible(handle: usize, visible: bool) {
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
            handle as _,
            if visible { 9 } else { 0 },
        );
        if visible {
            windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(handle as _);
        }
    }
}
pub struct TraySession {
    thread_id: u32,
    window: usize,
    thread: Option<JoinHandle<()>>,
    finished: mpsc::Receiver<()>,
}
impl Drop for TraySession {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            PostMessageW, PostThreadMessageW, WM_CANCELMODE, WM_QUIT,
        };
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Close an open tray menu so the outer message loop can receive WM_QUIT.
        // The tray window and its queue are created before the thread publishes readiness.
        unsafe {
            if !thread.is_finished() {
                if self.window != 0 {
                    PostMessageW(self.window as _, WM_CANCELMODE, 0, 0);
                }
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
        }
        if self.finished.recv_timeout(Duration::from_millis(500))
            != Err(mpsc::RecvTimeoutError::Timeout)
        {
            let _ = thread.join();
        } else {
            eprintln!("トレイの終了を確認できませんでした。");
        }
    }
}
pub fn tray(
    label: &str,
    callback: impl Fn(ShellEvent) + Send + Sync + 'static,
) -> Result<TraySession, String> {
    let callback = Arc::new(callback);
    let label = label.to_owned();
    let (tx, rx) = mpsc::sync_channel::<Result<(u32, usize), String>>(1);
    let (finished_tx, finished) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .spawn(move || {
            let show = MenuItem::new("表示する", true, None);
            let quit = MenuItem::new("終了", true, None);
            let menu = Menu::new();
            if menu.append(&show).is_err() || menu.append(&quit).is_err() {
                let _ = tx.send(Err("トレイメニューを作成できません。".into()));
                return;
            }
            let show_id = show.id().clone();
            let quit_id = quit.id().clone();
            let cb = callback.clone();
            MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
                if e.id == show_id {
                    cb(ShellEvent::Show);
                } else if e.id == quit_id {
                    cb(ShellEvent::Quit);
                }
            }));
            TrayIconEvent::set_event_handler(Some(move |e| {
                if matches!(e, TrayIconEvent::DoubleClick { .. }) {
                    callback(ShellEvent::Show);
                }
            }));
            let icon = match load_tray_icon(APP_ICON_RESOURCE_ID) {
                Ok(icon) => icon,
                Err(message) => {
                    let _ = tx.send(Err(message));
                    return;
                }
            };
            let tray = match TrayIconBuilder::new()
                .with_tooltip(label)
                .with_icon(icon)
                .with_menu(Box::new(menu))
                .build()
            {
                Ok(t) => t,
                Err(_) => {
                    let _ = tx.send(Err("トレイを作成できません。×でアプリを終了します。".into()));
                    return;
                }
            };
            let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
            if tx.send(Ok((id, tray.window_handle() as usize))).is_err() {
                return;
            }
            let mut msg = unsafe { std::mem::zeroed() };
            unsafe {
                while windows_sys::Win32::UI::WindowsAndMessaging::GetMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    0,
                    0,
                ) > 0
                {
                    windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
                }
            }
            drop(tray);
            let _ = finished_tx.send(());
        })
        .map_err(|_| "トレイ用スレッドを開始できません。".to_string())?;
    let (thread_id, window) = rx
        .recv()
        .map_err(|_| "トレイ用スレッドを開始できません。".to_string())??;
    Ok(TraySession {
        thread_id,
        window,
        thread: Some(thread),
        finished,
    })
}

pub const WINDOW_TITLE: &str = "DiToVR";

/// ウィンドウに付けるモード印（通常とプレビュー）。タイトルは両モードで同じため、
/// 再起動時に別モードのウィンドウを復帰しないよう、所有者が窓の属性として持つ。
const MODE_PROP: &str = "DiToVR.Mode";

fn mode_mark(preview: bool) -> isize {
    // 0 は「印なし」と区別できないため、1 起点にする。
    1 + preview as isize
}

fn prop_name() -> Vec<u16> {
    MODE_PROP.encode_utf16().chain(Some(0)).collect()
}

/// 自分のウィンドウにモード印を付ける。
pub fn tag_window(handle: usize, preview: bool) {
    let name = prop_name();
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetPropW(
            handle as _,
            name.as_ptr(),
            mode_mark(preview) as _,
        );
    }
}

/// 候補（ウィンドウ, 印）から、同じモードのウィンドウを選ぶ。印のないウィンドウ（印を付ける前や旧版）は
/// 同じモードの候補がないときだけ使い、別のモードの印があるものは使わない。
fn pick_window(candidates: &[(usize, isize)], preview: bool) -> Option<usize> {
    let mark = mode_mark(preview);
    candidates
        .iter()
        .find(|(_, m)| *m == mark)
        .or_else(|| candidates.iter().find(|(_, m)| *m == 0))
        .map(|(window, _)| *window)
}

fn find_instance_window(preview: bool) -> Option<usize> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetPropW, GetWindowTextW};
    unsafe extern "system" fn collect(window: HWND, lparam: LPARAM) -> i32 {
        let found = unsafe { &mut *(lparam as *mut Vec<(usize, isize)>) };
        let mut text = [0u16; 64];
        let length = unsafe { GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32) };
        if length > 0 && String::from_utf16_lossy(&text[..length as usize]) == WINDOW_TITLE {
            let mark = unsafe { GetPropW(window, prop_name().as_ptr()) } as isize;
            found.push((window as usize, mark));
        }
        1
    }
    let mut candidates = Vec::<(usize, isize)>::new();
    unsafe { EnumWindows(Some(collect), &mut candidates as *mut _ as LPARAM) };
    pick_window(&candidates, preview)
}

/// 単一起動の保持。Dropで解放する。
pub struct InstanceGuard(NonNull<std::ffi::c_void>);
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: The guard owns this non-null handle from CreateMutexW.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0.as_ptr()) };
    }
}

/// 最初の起動ならガードを返す。すでに起動中なら既存ウィンドウを復帰して None を返す。
/// プレビューは実利用中のアプリと干渉しないよう別名にする。
pub fn single_instance(preview: bool) -> Option<InstanceGuard> {
    let name = if preview {
        "Local\\DiToVR-App-Preview"
    } else {
        "Local\\DiToVR-App"
    };
    acquire_instance(name, || {
        if let Some(window) = find_instance_window(preview) {
            set_visible(window, true);
        }
    })
}

fn acquire_instance(name: &str, on_duplicate: impl FnOnce()) -> Option<InstanceGuard> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let status = unsafe { GetLastError() };
    let Some(handle) = NonNull::new(handle) else {
        if status == ERROR_ACCESS_DENIED {
            on_duplicate();
        } else {
            eprintln!("Cannot establish single-instance protection (Win32 error {status})");
        }
        return None;
    };
    if status == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle.as_ptr()) };
        on_duplicate();
        return None;
    }
    Some(InstanceGuard(handle))
}

/// 固定のhttps URLだけをブラウザーで開く。
pub fn open_url(url: &'static str) {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            wide(url).as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_loads_embedded_resource_one_and_rejects_missing_resource() {
        assert_eq!(APP_ICON_RESOURCE_ID, 1);
        assert_eq!(
            APP_ICON_RESOURCE_ID.to_string(),
            env!("DITOVR_APP_ICON_RESOURCE_ID")
        );
        let size = system_small_icon_size();
        assert!(matches!(size, Some((w, h)) if w > 0 && h > 0));
        assert!(
            load_tray_icon(APP_ICON_RESOURCE_ID).is_ok(),
            "embedded icon resource {APP_ICON_RESOURCE_ID} should load"
        );
        assert_eq!(
            load_tray_icon(u16::MAX).unwrap_err(),
            "トレイアイコンを作成できません。"
        );
    }

    #[test]
    fn duplicate_launch_requests_restore_until_the_last_instance_exits() {
        let name = format!("Local\\DiToVR-Test-Instance-{}", std::process::id());
        let unexpected_restore = || panic!("a fresh instance requested window restoration");
        let first = acquire_instance(&name, unexpected_restore).unwrap();
        let restored = std::cell::Cell::new(false);
        assert!(acquire_instance(&name, || restored.set(true)).is_none());
        assert!(restored.get());

        drop(first);
        let next = acquire_instance(&name, unexpected_restore).unwrap();
        drop(next);
    }

    #[test]
    fn mutex_creation_failure_prevents_startup() {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::CreateEventW};
        let name = format!("Local\\DiToVR-Test-NameCollision-{}", std::process::id());
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: a terminated name and null security attributes create an ordinary event.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, wide.as_ptr()) };
        assert!(!event.is_null());
        let restored = std::cell::Cell::new(false);
        let acquired = acquire_instance(&name, || restored.set(true));
        // SAFETY: the test owns the non-null event handle.
        unsafe { CloseHandle(event) };
        assert!(acquired.is_none());
        assert!(!restored.get());
    }

    #[test]
    fn relaunch_restores_only_the_window_of_the_same_mode() {
        let normal = mode_mark(false);
        let preview = mode_mark(true);
        assert_ne!(normal, preview);
        assert!(normal != 0 && preview != 0);
        // どちらの作成順でも、同じモードの窓を選ぶ。
        assert_eq!(pick_window(&[(1, preview), (2, normal)], false), Some(2));
        assert_eq!(pick_window(&[(1, normal), (2, preview)], false), Some(1));
        assert_eq!(pick_window(&[(1, normal), (2, preview)], true), Some(2));
        // 別モードの窓しかなければ、復帰しない。
        assert_eq!(pick_window(&[(1, preview)], false), None);
        assert_eq!(pick_window(&[(1, normal)], true), None);
        // 印のない窓（印を付ける前・旧版）は、同じモードの候補がないときだけ使う。
        assert_eq!(pick_window(&[(1, 0), (2, normal)], false), Some(2));
        assert_eq!(pick_window(&[(1, 0), (2, preview)], false), Some(1));
    }
}
