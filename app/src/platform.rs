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

pub use system::{foreground_is_ours, on_shortcut, tray_icon_size, work_area};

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
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::RECT,
        System::Threading::GetCurrentProcessId,
        UI::{
            Input::KeyboardAndMouse::{
                MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, VK_F1, VK_OEM_1, VK_OEM_2,
                VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD,
                VK_OEM_PLUS, VK_SPACE,
            },
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, SM_CXSMICON,
                SPI_GETWORKAREA, SW_SHOWNORMAL, SystemParametersInfoW, WM_HOTKEY,
            },
        },
    };

    pub fn open(url: &str) {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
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

    /// Runs `action` whenever the user presses the stored shortcut, in any app.
    pub fn on_shortcut(setting: &Value, action: impl Fn() + Send + 'static) {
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
        let Some(key) = setting["shortcutKey"].as_str().and_then(key) else { return };
        std::thread::spawn(move || {
            // SAFETY: the hotkey belongs to this thread, which reads its own messages; `message` is plain data.
            unsafe {
                if RegisterHotKey(ptr::null_mut(), 1, modifiers, key) == 0 {
                    log::error!("another app uses the shortcut");
                    return;
                }
                let mut message = std::mem::zeroed();
                while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                    if message.message == WM_HOTKEY {
                        action();
                    }
                }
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

    pub fn tray_icon_size() -> Option<i32> {
        None
    }

    pub fn work_area() -> Option<Area> {
        None
    }

    pub fn foreground_is_ours() -> bool {
        true
    }

    pub fn on_shortcut(_: &serde_json::Value, _: impl Fn() + Send + 'static) {}
}
