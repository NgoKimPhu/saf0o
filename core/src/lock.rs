//! Locks the signers when the user is away.
//!
//! The setting has the Electron app's values: `system` locks with the screen and on sleep, a number adds that
//! many idle minutes, and `never` turns all three off.

use std::{
    sync::{OnceLock, Weak},
    time::{Duration, SystemTime},
};

use serde_json::Value;

use crate::{Wallet, state::Main, wallet::Event};

const CHECK: Duration = Duration::from_secs(5);
static WALLET: OnceLock<Weak<Wallet>> = OnceLock::new();

fn setting(main: &Main) -> &Value {
    main.rest.get("hotSignerAutoLock").unwrap_or(&Value::Null)
}

fn should_lock(setting: &Value, slept: bool, screen_locked: bool, idle: Option<Duration>) -> bool {
    let limit = setting.as_u64().map(|minutes| Duration::from_secs(minutes * 60));
    setting != "never" && (slept || screen_locked || limit.is_some_and(|limit| idle.is_some_and(|idle| idle >= limit)))
}

impl Wallet {
    pub fn lock_signers(&self) {
        self.signers.lock(None);
        self.hardware.lock();
        self.emit(Event::Changed);
    }
}

pub(crate) async fn watch(wallet: Weak<Wallet>) {
    if WALLET.set(wallet.clone()).is_ok() {
        system::before_sleep(|| {
            // The keys must be gone before the memory is written to disk.
            if let Some(wallet) = WALLET.get().and_then(Weak::upgrade)
                && wallet.read(|main| setting(main) != "never")
            {
                wallet.lock_signers();
            }
        });
    }
    let mut last = SystemTime::now();
    loop {
        tokio::time::sleep(CHECK).await;
        let Some(wallet) = wallet.upgrade() else { return };
        // While the computer sleeps, only the clock on the wall goes on.
        let slept = last.elapsed().is_ok_and(|passed| passed > CHECK * 6);
        last = SystemTime::now();
        if slept {
            wallet.reconnect_chains();
        }
        let unlocked = wallet.signers.list().iter().any(|signer| !signer.locked);
        if unlocked && wallet.read(|main| should_lock(setting(main), slept, system::screen_locked(), system::idle())) {
            wallet.lock_signers();
        }
    }
}

#[cfg(windows)]
mod system {
    use std::{ffi::c_void, ptr, sync::OnceLock, time::Duration};
    use windows_sys::Win32::{
        System::{
            Power::{DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification},
            RemoteDesktop::{
                WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
                WTSSessionInfoEx,
            },
            SystemInformation::GetTickCount,
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMSUSPEND},
        },
    };

    pub fn idle() -> Option<Duration> {
        let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        // SAFETY: `info` is a valid structure with its size set.
        let ok = unsafe { GetLastInputInfo(&mut info) } != 0;
        // SAFETY: no arguments. Both counters wrap after 49 days, hence the wrapping subtraction.
        ok.then(|| Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(info.dwTime).into()))
    }

    pub fn screen_locked() -> bool {
        let mut buffer = ptr::null_mut();
        let mut length = 0;
        // SAFETY: on success the API returns a buffer of `length` bytes that the caller frees.
        unsafe {
            let ok = WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buffer,
                &mut length,
            );
            if ok == 0 || buffer.is_null() {
                return false;
            }
            let info = buffer.cast::<WTSINFOEXW>().read_unaligned();
            WTSFreeMemory(buffer.cast());
            // 0 is WTS_SESSIONSTATE_LOCK.
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == 0
        }
    }

    static BEFORE_SLEEP: OnceLock<fn()> = OnceLock::new();

    unsafe extern "system" fn notify(_: *const c_void, event: u32, _: *const c_void) -> u32 {
        if event == PBT_APMSUSPEND
            && let Some(run) = BEFORE_SLEEP.get()
        {
            run();
        }
        0
    }

    pub fn before_sleep(run: fn()) {
        let _ = BEFORE_SLEEP.set(run);
        // Windows keeps the pointer, so the parameters live forever.
        let parameters = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(notify),
            Context: ptr::null_mut(),
        }));
        let mut handle = ptr::null_mut();
        // SAFETY: the parameters and the callback are valid until the process ends.
        let error = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                ptr::from_mut(parameters).cast(),
                &mut handle,
            )
        };
        if error != 0 {
            log::error!("no notice before sleep: error {error}");
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::{ffi::c_void, time::Duration};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: *const c_void, text: *const i8, encoding: u32) -> *const c_void;
        fn CFDictionaryContainsKey(dictionary: *const c_void, key: *const c_void) -> u8;
        fn CFRelease(value: *const c_void);
    }

    pub fn idle() -> Option<Duration> {
        // SAFETY: no pointers. 0 is the combined session state, `u32::MAX` is any input event.
        Duration::try_from_secs_f64(unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) }).ok()
    }

    pub fn screen_locked() -> bool {
        // SAFETY: both objects are owned by us after a Create or Copy call, checked for null, and released once.
        unsafe {
            let session = CGSessionCopyCurrentDictionary();
            if session.is_null() {
                return false;
            }
            let key = CFStringCreateWithCString(std::ptr::null(), c"CGSSessionScreenIsLocked".as_ptr(), 0x0800_0100);
            // The key exists only while the screen is locked.
            let locked = !key.is_null() && CFDictionaryContainsKey(session, key) != 0;
            if !key.is_null() {
                CFRelease(key);
            }
            CFRelease(session);
            locked
        }
    }

    // ponytail: locks within 5 s after waking up; IORegisterForSystemPower would lock before the sleep.
    pub fn before_sleep(_: fn()) {}
}

#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    use std::time::Duration;

    pub fn idle() -> Option<Duration> {
        None
    }

    pub fn screen_locked() -> bool {
        false
    }

    pub fn before_sleep(_: fn()) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_setting_locks_when_it_says() {
        let idle = |minutes: u64| Some(Duration::from_secs(minutes * 60));
        // A missing or unknown setting is the safe default.
        for setting in [json!("system"), json!(null), json!("x"), json!(15)] {
            assert!(should_lock(&setting, true, false, None));
            assert!(should_lock(&setting, false, true, None));
            assert!(!should_lock(&setting, false, false, idle(14)));
        }
        assert!(should_lock(&json!(15), false, false, idle(15)));
        assert!(!should_lock(&json!("system"), false, false, idle(999)));
        assert!(!should_lock(&json!("never"), true, true, idle(999)));
    }

    #[test]
    #[cfg(windows)]
    fn windows_answers() {
        assert!(system::idle().is_some());
        system::screen_locked();
    }
}
