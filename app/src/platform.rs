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

/// Opens a web page. The address can come from a network an app suggested, so only https is allowed.
pub fn open_link(url: &str) {
    if !url.starts_with("https://") || url.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return;
    }
    system::open(url);
}

#[cfg(test)]
pub use system::is_key;
pub use system::{
    choose_file, foreground_is_ours, mouse_at_edge, notify, set_transparency, start_with_computer, tray_icon_size,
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
        ffi::OsString,
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        ptr,
        sync::{Mutex, mpsc},
        thread,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{Controls::Dialogs::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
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

    pub fn foreground_is_ours() -> bool {
        let mut process = 0;
        // SAFETY: `process` is valid, and a null window only leaves it unchanged.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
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

    /// Fades the whole window, text too, so the highest setting stays readable. The Electron app could fade only
    /// the background.
    pub fn set_transparency(percent: u8) {
        unsafe extern "system" fn fade(window: HWND, alpha: LPARAM) -> i32 {
            // SAFETY: the system passes a window of this thread.
            unsafe {
                let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
                // The tray icon and the clipboard have windows too, but no title.
                if GetWindowTextLengthW(window) > 0 {
                    SetWindowLongPtrW(window, GWL_EXSTYLE, style | WS_EX_LAYERED as isize);
                    SetLayeredWindowAttributes(window, 0, alpha as u8, LWA_ALPHA);
                }
            }
            1
        }
        let alpha = 255 - isize::from(percent.min(100)) * 80 / 100;
        // SAFETY: the callback matches the expected type and uses only its arguments.
        unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(fade), alpha) };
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
    use super::Area;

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

    pub fn work_area() -> Option<Area> {
        None
    }

    pub fn foreground_is_ours() -> bool {
        true
    }

    pub fn use_shortcut(_: &serde_json::Value, _: impl Fn() + Send + 'static) -> bool {
        true
    }

    #[cfg(test)]
    pub fn is_key(_: &str) -> bool {
        true
    }

    pub fn mouse_at_edge(_: bool) -> bool {
        false
    }

    pub fn set_transparency(_: u8) {}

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
