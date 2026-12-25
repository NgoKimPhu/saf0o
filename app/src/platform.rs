//! The few things Slint does not do: folders, links, the panel's place, the shortcut and focus.

use std::{env, path::PathBuf};

/// Where this app and the Electron app keep their profiles.
pub fn profile(name: &str) -> PathBuf {
    let home = || PathBuf::from(env::var_os("HOME").unwrap_or_default());
    let base = if cfg!(windows) {
        env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support")
    } else {
        env::var_os("XDG_CONFIG_HOME").map_or_else(|| home().join(".config"), PathBuf::from)
    };
    base.join(name)
}

/// The place of this app's own profile: a folder in the one of the Electron app, whose files stay as they are.
pub fn own_profile() -> PathBuf {
    profile("saf0o").join("native")
}

/// Opens a web page. The address can come from a network an app suggested, so only https is allowed.
pub fn open_link(url: &str) {
    if !url.starts_with("https://") || url.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return;
    }
    system::open(url);
}

#[cfg(not(windows))]
pub use panel::{
    clicked, clip, display_scale, foreground, foreground_is_ours, motion, mouse_at_edge, set_transparency, take_focus,
    use_shortcut, work_area,
};
#[cfg(all(test, windows))]
pub use system::is_key;
pub use system::{choose_file, notify, start_with_computer, tray_icon_size};
#[cfg(windows)]
pub use system::{
    clicked, clip, display_scale, foreground, foreground_is_ours, motion, mouse_at_edge, set_transparency, take_focus,
    use_shortcut, work_area,
};

pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[cfg(windows)]
mod system {
    use super::Area;
    use serde_json::Value;
    use std::{
        cell::Cell,
        ffi::OsString,
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        ptr,
        sync::{Mutex, mpsc},
        thread,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute},
        Graphics::Gdi::{CreateRectRgn, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, SetWindowRgn},
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            Controls::Dialogs::*,
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::*,
            Shell::*,
            WindowsAndMessaging::*,
        },
    };

    pub fn open(url: &str) {
        let (verb, url) = (wide("open"), wide(url));
        // SAFETY: both strings end with a zero and live until the call returns.
        unsafe {
            ShellExecuteW(ptr::null_mut(), verb.as_ptr(), url.as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL);
        }
    }

    /// Tray icon size in pixels at the primary display's scale, which is where the tray lives.
    // ponytail: read once at start; re-read on a DPI change if a stale size shows up.
    pub fn tray_icon_size() -> Option<i32> {
        // SAFETY: no pointers.
        Some(unsafe { GetSystemMetrics(SM_CXSMICON) })
    }

    /// The primary display without the taskbar, in physical pixels.
    pub fn work_area() -> Option<Area> {
        let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: this action writes one RECT.
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, ptr::from_mut(&mut area).cast(), 0) } != 0;
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        ok.then_some(Area { x: area.left, y: area.top, width, height })
    }

    /// The scale of the primary display. Known before the first window is.
    pub fn display_scale() -> Option<f32> {
        let (mut x, mut y) = (0, 0);
        // SAFETY: writes the two numbers; the flag makes the monitor always a valid one.
        let done = unsafe {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y)
        };
        (done == 0).then_some(x as f32 / 96.0)
    }

    pub fn foreground_is_ours() -> bool {
        let mut process = 0;
        // SAFETY: `process` is valid, and a null window only leaves it unchanged.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
    }

    /// The window the user works in, or 0.
    pub fn foreground() -> usize {
        // SAFETY: takes nothing.
        unsafe { GetForegroundWindow() as usize }
    }

    /// Gives the keyboard to the panel. The window library shows it without that. Windows refuses when the user did not
    /// just use the shortcut or the tray icon.
    pub fn take_focus() {
        // SAFETY: a window of this thread, or null, which does nothing.
        unsafe { SetForegroundWindow(own_window()) };
    }

    /// Whether the user pressed a mouse button since the last call, anywhere.
    pub fn clicked() -> bool {
        // SAFETY: takes plain numbers. Both buttons are asked, because each call also resets its button.
        [VK_LBUTTON, VK_RBUTTON].map(|button| unsafe { GetAsyncKeyState(button.into()) } != 0).contains(&true)
    }

    fn key(code: &str) -> Option<u32> {
        if let Some(letter) = code.strip_prefix("Key").or_else(|| code.strip_prefix("Digit")) {
            return letter.bytes().next().filter(|_| letter.len() == 1).map(u32::from);
        }
        if let Some(number) = code.strip_prefix('F').and_then(|number| number.parse::<u32>().ok()) {
            return (1..=24).contains(&number).then(|| u32::from(VK_F1) + number - 1);
        }
        Some(u32::from(match code {
            "Slash" => VK_OEM_2,
            "Backquote" => VK_OEM_3,
            "Backslash" => VK_OEM_5,
            "BracketLeft" => VK_OEM_4,
            "BracketRight" => VK_OEM_6,
            "Comma" => VK_OEM_COMMA,
            "Equal" => VK_OEM_PLUS,
            "Minus" => VK_OEM_MINUS,
            "Period" => VK_OEM_PERIOD,
            "Quote" => VK_OEM_7,
            "Semicolon" => VK_OEM_1,
            "Space" => VK_SPACE,
            _ => return None,
        }))
    }

    #[cfg(test)]
    pub fn is_key(code: &str) -> bool {
        key(code).is_some()
    }

    /// The thread that holds the shortcut now.
    static SHORTCUT: Mutex<Option<(u32, thread::JoinHandle<()>)>> = Mutex::new(None);

    /// Replaces the shortcut: `action` runs whenever the user presses it, in any app. `false` when another app
    /// has it, or when the setting makes no sense.
    pub fn use_shortcut(setting: &Value, action: impl Fn() + Send + 'static) -> bool {
        let mut current = SHORTCUT.lock().unwrap();
        if let Some((id, thread)) = current.take() {
            // SAFETY: no pointers. The thread has a message queue, because it reported its id after making one.
            unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
            let _ = thread.join();
        }
        if setting["enabled"] == false {
            return true;
        }
        let modifiers = setting["modifierKeys"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let modifiers = modifiers.fold(MOD_NOREPEAT, |all, name| {
            all | match name {
                "Meta" | "Super" => MOD_WIN,
                "Control" | "Ctrl" => MOD_CONTROL,
                "Alt" | "AltGr" => MOD_ALT,
                "Shift" => MOD_SHIFT,
                _ => 0,
            }
        });
        let Some(key) = setting["shortcutKey"].as_str().and_then(key).filter(|_| modifiers != MOD_NOREPEAT) else {
            return false;
        };
        let (report, ready) = mpsc::channel();
        let thread = thread::spawn(move || {
            // SAFETY: the hotkey belongs to this thread, which reads its own messages; `message` is plain data.
            unsafe {
                let mut message = std::mem::zeroed();
                PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_NOREMOVE);
                let registered = RegisterHotKey(ptr::null_mut(), 1, modifiers, key) != 0;
                let _ = report.send(registered.then(|| GetCurrentThreadId()));
                if !registered {
                    return;
                }
                while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                    if message.message == WM_HOTKEY {
                        action();
                    }
                }
                UnregisterHotKey(ptr::null_mut(), 1);
            }
        });
        let Ok(Some(id)) = ready.recv() else { return false };
        *current = Some((id, thread));
        true
    }

    /// Whether the mouse touches the side of the primary display where the panel opens.
    pub fn mouse_at_edge(left: bool) -> bool {
        let mut mouse = POINT { x: 0, y: 0 };
        // SAFETY: writes one POINT.
        if unsafe { GetCursorPos(&mut mouse) } == 0 {
            return false;
        }
        work_area().is_some_and(|area| {
            let edge = if left { area.x..area.x + 2 } else { area.x + area.width - 2..area.x + area.width };
            edge.contains(&mouse.x) && (area.y..area.y + area.height).contains(&mouse.y)
        })
    }

    /// Whether the user wants animations.
    pub fn motion() -> bool {
        let mut on = 1i32;
        // SAFETY: writes one BOOL.
        unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0) };
        on != 0
    }

    /// The background fades by itself, see `Theme.glass`.
    pub fn set_transparency(_: u8) {}

    /// Shows only this part of the window, from the left, or all of it. The window keeps its size when a panel opens, because
    /// Windows shows a wrong picture for a moment while it resizes one.
    pub fn clip(part: Option<(i32, i32)>) -> bool {
        // Each cut makes Windows paint the window again, so do it only for a change.
        type Cut = (isize, Option<(i32, i32)>);
        thread_local!(static CUT: Cell<Option<Cut>> = const { Cell::new(None) });
        let window = own_window();
        if !window.is_null() && CUT.replace(Some((window as isize, part))) != Some((window as isize, part)) {
            // SAFETY: a window of this thread. The system owns the region after the call.
            unsafe {
                SetWindowSubclass(window, Some(without_title_bar), 1, 0);
                // The app slides by itself, and the zoom of Windows would play over it.
                let (off, attribute) = (1i32, DWMWA_TRANSITIONS_FORCEDISABLED as u32);
                DwmSetWindowAttribute(window, attribute, (&raw const off).cast(), 4);
                // Makes the system ask for the style once more, now through `without_title_bar`.
                SetWindowLongPtrW(window, GWL_STYLE, GetWindowLongPtrW(window, GWL_STYLE));
                let region = part.map_or(ptr::null_mut(), |(x, width)| CreateRectRgn(x, 0, x + width, i16::MAX.into()));
                SetWindowRgn(window, region, 1);
            }
        }
        true
    }

    /// The window library gives a window without a frame the style of one with a title bar. Windows paints that bar, in the
    /// look of Windows 95, over a window that is cut to a shape. The library sets the style again each time it shows the
    /// window, so take the title bar out of every change, and never let Windows paint a frame.
    unsafe extern "system" fn without_title_bar(
        window: HWND,
        message: u32,
        wide: WPARAM,
        long: LPARAM,
        id: usize,
        _: usize,
    ) -> LRESULT {
        // SAFETY: with this message `long` points to the styles, which the receiver may change.
        unsafe {
            match message {
                WM_STYLECHANGING if wide as i32 == GWL_STYLE => {
                    (*(long as *mut STYLESTRUCT)).styleNew &= !(WS_CAPTION | WS_THICKFRAME | WS_SYSMENU);
                }
                WM_NCPAINT => return 0,
                // -1 stands for: do not paint the frame.
                WM_NCACTIVATE => return DefSubclassProc(window, message, wide, -1),
                WM_NCDESTROY => _ = RemoveWindowSubclass(window, Some(without_title_bar), id),
                _ => {}
            }
            DefSubclassProc(window, message, wide, long)
        }
    }

    /// The window of the app: the one with its title that stays on top. The clipboard and the input method have windows too,
    /// and Slint gives the tray icon a hidden one with the name of the program as its title, which is also "Saf0o".
    fn own_window() -> HWND {
        unsafe extern "system" fn check(window: HWND, found: LPARAM) -> i32 {
            // SAFETY: `found` is the reference below.
            unsafe {
                let mut title = [0; 8];
                let length = GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32);
                let on_top = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
                if on_top && String::from_utf16_lossy(&title[..length as usize]) == "Saf0o" {
                    *(found as *mut HWND) = window;
                }
            }
            1
        }
        let mut found = ptr::null_mut();
        // SAFETY: the callback matches the expected type and runs only during the call.
        unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(check), (&raw mut found) as LPARAM) };
        found
    }

    /// Asks for a file: a new one to write when `name` is set, or else one to read. Blocks until the user answers.
    pub fn choose_file(title: &str, name: Option<&str>) -> Option<PathBuf> {
        let (title, filter) = (wide(title), wide("All files\0*.*\0"));
        let mut path = vec![0u16; 4096];
        for (to, from) in path.iter_mut().zip(name.unwrap_or_default().encode_utf16()) {
            *to = from;
        }
        // SAFETY: the structure is plain data. Its strings end with a zero and live until the call returns, and
        // `nMaxFile` is the real size of the buffer.
        let chosen = unsafe {
            let mut ask: OPENFILENAMEW = std::mem::zeroed();
            ask.lStructSize = size_of::<OPENFILENAMEW>() as u32;
            ask.lpstrTitle = title.as_ptr();
            ask.lpstrFilter = filter.as_ptr();
            ask.lpstrFile = path.as_mut_ptr();
            ask.nMaxFile = path.len() as u32;
            // Without NOCHANGEDIR the dialog changes the folder of the whole process.
            ask.Flags = OFN_NOCHANGEDIR | OFN_EXPLORER;
            match name {
                Some(_) => {
                    ask.Flags |= OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
                    GetSaveFileNameW(&mut ask)
                }
                None => {
                    ask.Flags |= OFN_FILEMUSTEXIST;
                    GetOpenFileNameW(&mut ask)
                }
            }
        };
        let end = path.iter().position(|unit| *unit == 0)?;
        (chosen != 0).then(|| OsString::from_wide(&path[..end]).into())
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn start_with_computer(on: bool) -> std::io::Result<()> {
        let (path, name) = (wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run"), wide("Saf0o"));
        let command = wide(&format!("\"{}\"", std::env::current_exe()?.display()));
        // SAFETY: the strings end with a zero and live until the calls return; the size is in bytes.
        let code = unsafe {
            if on {
                let size = (command.len() * 2) as u32;
                RegSetKeyValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr(), REG_SZ, command.as_ptr().cast(), size)
            } else {
                RegDeleteKeyValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr())
            }
        };
        match code {
            0 | ERROR_FILE_NOT_FOUND => Ok(()),
            code => Err(std::io::Error::from_raw_os_error(code as i32)),
        }
    }

    const FROM_ICON: u32 = WM_APP + 1;

    unsafe extern "system" fn icon_window(window: HWND, message: u32, wide: WPARAM, long: LPARAM) -> LRESULT {
        // SAFETY: plain calls with the values the system gave.
        unsafe {
            match (message, long as u32) {
                (FROM_ICON, NIN_BALLOONUSERCLICK) => PostQuitMessage(1),
                (FROM_ICON, NIN_BALLOONTIMEOUT | NIN_BALLOONHIDE) | (WM_TIMER, _) => PostQuitMessage(0),
                _ => return DefWindowProcW(window, message, wide, long),
            }
        }
        0
    }

    /// Shows a notification for a while. `action` runs when the user clicks it. It needs a tray icon of its own,
    /// because Slint keeps its icon private.
    pub fn notify(text: &str, action: impl FnOnce() + Send + 'static) {
        let text = wide(text);
        thread::spawn(move || {
            let class = wide("Saf0oNotice");
            // SAFETY: every pointer is to a local that outlives its call, and the window belongs to this thread.
            let clicked = unsafe {
                let module = GetModuleHandleW(ptr::null());
                let mut kind: WNDCLASSW = std::mem::zeroed();
                kind.lpfnWndProc = Some(icon_window);
                (kind.hInstance, kind.lpszClassName) = (module, class.as_ptr());
                // Fails when an earlier notification registered it, which is as good.
                RegisterClassW(&kind);
                let window = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    module,
                    ptr::null(),
                );
                if window.is_null() {
                    return;
                }
                let mut icon: NOTIFYICONDATAW = std::mem::zeroed();
                icon.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                icon.hWnd = window;
                icon.uFlags = NIF_ICON | NIF_MESSAGE | NIF_INFO;
                icon.uCallbackMessage = FROM_ICON;
                // Resource 1 is the app's icon, see assets/icon.rc.
                icon.hIcon = LoadIconW(module, 1 as _);
                icon.dwInfoFlags = NIIF_USER | NIIF_RESPECT_QUIET_TIME;
                for (to, from) in icon.szInfoTitle.iter_mut().zip(wide("Saf0o")) {
                    *to = from;
                }
                let room = icon.szInfo.len() - 1;
                for (to, from) in icon.szInfo[..room].iter_mut().zip(text) {
                    *to = from;
                }
                let mut code = 0;
                if Shell_NotifyIconW(NIM_ADD, &icon) != 0 {
                    SetTimer(window, 1, 30_000, None);
                    let mut message = std::mem::zeroed();
                    while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                        DispatchMessageW(&message);
                    }
                    code = message.wParam;
                    Shell_NotifyIconW(NIM_DELETE, &icon);
                }
                DestroyWindow(window);
                code == 1
            };
            if clicked {
                action();
            }
        });
    }
}

// ponytail: a normal window without a global shortcut; a Mac panel needs AppKit calls and a Mac to try them on.
#[cfg(not(windows))]
mod system {
    pub fn open(url: &str) {
        let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = std::process::Command::new(program).arg(url).spawn();
    }

    /// `title` and `name` are ours, without quotes.
    pub fn choose_file(title: &str, name: Option<&str>) -> Option<std::path::PathBuf> {
        let mut command;
        if cfg!(target_os = "macos") {
            let ask = match name {
                Some(name) => format!("choose file name with prompt \"{title}\" default name \"{name}\""),
                None => format!("choose file with prompt \"{title}\""),
            };
            command = std::process::Command::new("osascript");
            command.args(["-e", &format!("POSIX path of ({ask})")]);
        } else {
            command = std::process::Command::new("zenity");
            command.args(["--file-selection", "--title", title]);
            if let Some(name) = name {
                command.args(["--save", "--confirm-overwrite", "--filename", name]);
            }
        }
        let output = command.output().ok().filter(|output| output.status.success())?;
        let path = String::from_utf8(output.stdout).ok()?;
        (!path.trim().is_empty()).then(|| path.trim_end_matches('\n').into())
    }

    pub fn tray_icon_size() -> Option<i32> {
        None
    }

    /// Clicks do nothing here: neither tool reports them.
    pub fn notify(text: &str, _: impl FnOnce() + Send + 'static) {
        let mut command = if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("osascript");
            // The text is one of ours, without quotes.
            command.args(["-e", &format!("display notification \"{text}\" with title \"Saf0o\"")]);
            command
        } else {
            let mut command = std::process::Command::new("notify-send");
            command.args(["Saf0o", text]);
            command
        };
        std::thread::spawn(move || command.status());
    }

    pub fn start_with_computer(on: bool) -> std::io::Result<()> {
        let program = std::env::current_exe()?.display().to_string();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let (file, text) = if cfg!(target_os = "macos") {
            let program = program.replace('&', "&amp;").replace('<', "&lt;");
            let text = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>saf0o</string>\
                 <key>ProgramArguments</key><array><string>{program}</string></array><key>RunAtLoad</key><true/></dict></plist>\n"
            );
            (home.join("Library/LaunchAgents/saf0o.plist"), text)
        } else {
            let text = format!("[Desktop Entry]\nType=Application\nName=Saf0o\nExec=\"{program}\"\n");
            (home.join(".config/autostart/saf0o.desktop"), text)
        };
        if on {
            std::fs::create_dir_all(file.parent().unwrap_or(&home))?;
            return std::fs::write(file, text);
        }
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod panel {
    use super::Area;

    pub fn work_area() -> Option<Area> {
        None
    }

    pub fn clip(_: Option<(i32, i32)>) -> bool {
        false
    }

    pub fn display_scale() -> Option<f32> {
        None
    }

    pub fn foreground() -> usize {
        0
    }

    pub fn clicked() -> bool {
        false
    }

    pub fn take_focus() {}

    pub fn foreground_is_ours() -> bool {
        true
    }

    pub fn use_shortcut(_: &serde_json::Value, _: impl Fn() + Send + 'static) -> bool {
        true
    }

    pub fn mouse_at_edge(_: bool) -> bool {
        false
    }

    pub fn motion() -> bool {
        true
    }

    pub fn set_transparency(_: u8) {}
}

/// The number macOS has for the place of a key. From `HIToolbox/Events.h`.
#[cfg(any(test, target_os = "macos"))]
fn mac_key(code: &str) -> Option<u32> {
    #[rustfmt::skip]
    const KEYS: [(&str, u32); 60] = [
        ("KeyA", 0), ("KeyS", 1), ("KeyD", 2), ("KeyF", 3), ("KeyH", 4), ("KeyG", 5), ("KeyZ", 6), ("KeyX", 7),
        ("KeyC", 8), ("KeyV", 9), ("KeyB", 11), ("KeyQ", 12), ("KeyW", 13), ("KeyE", 14), ("KeyR", 15),
        ("KeyY", 16), ("KeyT", 17), ("Digit1", 18), ("Digit2", 19), ("Digit3", 20), ("Digit4", 21), ("Digit6", 22),
        ("Digit5", 23), ("Equal", 24), ("Digit9", 25), ("Digit7", 26), ("Minus", 27), ("Digit8", 28),
        ("Digit0", 29), ("BracketRight", 30), ("KeyO", 31), ("KeyU", 32), ("BracketLeft", 33), ("KeyI", 34),
        ("KeyP", 35), ("KeyL", 37), ("KeyJ", 38), ("Quote", 39), ("KeyK", 40), ("Semicolon", 41), ("Backslash", 42),
        ("Comma", 43), ("Slash", 44), ("KeyN", 45), ("KeyM", 46), ("Period", 47), ("Space", 49), ("Backquote", 50),
        ("F5", 96), ("F6", 97), ("F7", 98), ("F3", 99), ("F8", 100), ("F9", 101), ("F11", 103), ("F10", 109),
        ("F12", 111), ("F4", 118), ("F2", 120), ("F1", 122),
    ];
    KEYS.iter().find(|(name, _)| *name == code).map(|(_, number)| *number)
}

#[cfg(all(test, not(windows)))]
pub fn is_key(code: &str) -> bool {
    mac_key(code).is_some()
}

// ponytail: type-checked on Linux only; nobody ran it on a Mac yet. See `NOTES.md`.
#[cfg(target_os = "macos")]
mod panel {
    use std::{cell::RefCell, ffi::c_void, ptr};

    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSEvent, NSScreen};
    use serde_json::Value;

    use super::{Area, mac_key};

    /// The screen with the menu bar.
    fn screen() -> Option<objc2::rc::Retained<NSScreen>> {
        NSScreen::screens(MainThreadMarker::new()?).firstObject()
    }

    /// That screen without the menu bar and the dock, in physical pixels from its top left.
    pub fn work_area() -> Option<Area> {
        let screen = screen()?;
        let (all, free, scale) = (screen.frame(), screen.visibleFrame(), screen.backingScaleFactor());
        // Apple counts from the bottom.
        let top = all.size.height - free.origin.y - free.size.height;
        let pixels = |points: f64| (points * scale) as i32;
        let (width, height) = (pixels(free.size.width), pixels(free.size.height));
        Some(Area { x: pixels(free.origin.x), y: pixels(top), width, height })
    }

    pub fn motion() -> bool {
        true
    }

    /// The window is as wide as what it shows.
    pub fn clip(_: Option<(i32, i32)>) -> bool {
        false
    }

    pub fn display_scale() -> Option<f32> {
        screen().map(|screen| screen.backingScaleFactor() as f32)
    }

    pub fn foreground() -> usize {
        0
    }

    pub fn clicked() -> bool {
        false
    }

    pub fn take_focus() {}

    pub fn foreground_is_ours() -> bool {
        MainThreadMarker::new().is_some_and(|main| NSApplication::sharedApplication(main).isActive())
    }

    /// Whether the mouse touches the side of the screen where the panel opens.
    pub fn mouse_at_edge(left: bool) -> bool {
        let mouse = NSEvent::mouseLocation();
        screen().is_some_and(|screen| {
            let (from, size) = (screen.frame().origin, screen.frame().size);
            let edge = if left { from.x..from.x + 2.0 } else { from.x + size.width - 2.0..from.x + size.width };
            edge.contains(&mouse.x) && (from.y..from.y + size.height).contains(&mouse.y)
        })
    }

    /// Fades the whole window, text too, so the highest setting stays readable.
    pub fn set_transparency(percent: u8) {
        let Some(main) = MainThreadMarker::new() else { return };
        for window in NSApplication::sharedApplication(main).windows() {
            // The icon in the menu bar has a window too, but no title.
            if window.title().length() > 0 {
                window.setAlphaValue(1.0 - f64::from(percent.min(100)) * 80.0 / 25_500.0);
            }
        }
    }

    #[repr(C)]
    struct KeyId {
        signature: u32,
        id: u32,
    }

    #[repr(C)]
    struct EventKind {
        class: u32,
        kind: u32,
    }

    type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn GetApplicationEventTarget() -> *mut c_void;
        fn InstallEventHandler(
            target: *mut c_void,
            handler: Handler,
            count: usize,
            kinds: *const EventKind,
            data: *mut c_void,
            installed: *mut *mut c_void,
        ) -> i32;
        fn RegisterEventHotKey(
            key: u32,
            modifiers: u32,
            id: KeyId,
            target: *mut c_void,
            options: u32,
            registered: *mut *mut c_void,
        ) -> i32;
        fn UnregisterEventHotKey(registered: *mut c_void) -> i32;
    }

    #[derive(Default)]
    struct Shortcut {
        registered: Option<*mut c_void>,
        action: Option<Box<dyn Fn()>>,
        listens: bool,
    }

    thread_local!(static SHORTCUT: RefCell<Shortcut> = RefCell::default());

    extern "C" fn pressed(_: *mut c_void, _: *mut c_void, _: *mut c_void) -> i32 {
        SHORTCUT.with_borrow(|shortcut| shortcut.action.iter().for_each(|action| action()));
        0
    }

    /// Replaces the shortcut: `action` runs whenever the user presses it, in any app. `false` when macOS refuses it, or
    /// when the setting makes no sense.
    pub fn use_shortcut(setting: &Value, action: impl Fn() + Send + 'static) -> bool {
        if MainThreadMarker::new().is_none() {
            return false;
        }
        SHORTCUT.with_borrow_mut(|shortcut| {
            if let Some(registered) = shortcut.registered.take() {
                // SAFETY: it came from RegisterEventHotKey and is given back once.
                unsafe { UnregisterEventHotKey(registered) };
            }
            if setting["enabled"] == false {
                return true;
            }
            let modifiers = setting["modifierKeys"].as_array().into_iter().flatten().filter_map(Value::as_str);
            let modifiers = modifiers.fold(0, |all, name| {
                all | match name {
                    "Meta" | "Super" => 1 << 8,
                    "Shift" => 1 << 9,
                    "Alt" | "AltGr" => 1 << 11,
                    "Control" | "Ctrl" => 1 << 12,
                    _ => 0,
                }
            });
            let Some(key) = setting["shortcutKey"].as_str().and_then(mac_key).filter(|_| modifiers != 0) else {
                return false;
            };
            // A pressed shortcut is event 5 of the keyboard class.
            let kind = EventKind { class: u32::from_be_bytes(*b"keyb"), kind: 5 };
            let id = KeyId { signature: u32::from_be_bytes(*b"sf0o"), id: 1 };
            let mut registered = ptr::null_mut();
            shortcut.action = Some(Box::new(action));
            // SAFETY: this is the main thread, the handler has the type Carbon wants and stays forever, and the pointers
            // live until the calls return.
            unsafe {
                let target = GetApplicationEventTarget();
                if !shortcut.listens {
                    let done = InstallEventHandler(target, pressed, 1, &kind, ptr::null_mut(), ptr::null_mut());
                    shortcut.listens = done == 0;
                }
                if !shortcut.listens || RegisterEventHotKey(key, modifiers, id, target, 0, &mut registered) != 0 {
                    return false;
                }
            }
            shortcut.registered = Some(registered);
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mac_key_has_its_own_number() {
        let codes = ('A'..='Z').map(|key| format!("Key{key}")).chain((0..10).map(|key| format!("Digit{key}")));
        let numbers: Vec<_> = codes.chain((1..=12).map(|key| format!("F{key}"))).map(|code| mac_key(&code)).collect();
        assert!(numbers.iter().all(Option::is_some));
        assert_eq!(numbers.iter().collect::<std::collections::HashSet<_>>().len(), numbers.len());
    }
}
