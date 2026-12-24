//! Finds hardware wallets and exchanges their 64-byte packets, through what the system itself offers.

use std::{io, time::Duration};

use super::Kind;

pub const PACKET: usize = 64;

/// A connection to one device.
pub trait Link: Send {
    fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()>;
    /// `None` when nothing came in time.
    fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>>;
}

#[cfg(any(windows, target_os = "linux"))]
const LEDGER: u16 = 0x2c97;

/// Opens every connected device of a kind.
pub fn open(kind: Kind) -> io::Result<Vec<Box<dyn Link>>> {
    #[cfg(debug_assertions)]
    if let Ok(address) = std::env::var("SAF0O_FAKE_DEVICE") {
        return Ok(vec![Box::new(Emulator::open(&address)?)]);
    }
    system::open(kind)
}

/// A Trezor emulator, or a test that acts as a device. Release builds do not contain this.
#[cfg(debug_assertions)]
struct Emulator(std::net::UdpSocket);

#[cfg(debug_assertions)]
impl Emulator {
    fn open(address: &str) -> io::Result<Self> {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
        socket.connect(address)?;
        Ok(Self(socket))
    }
}

#[cfg(debug_assertions)]
impl Link for Emulator {
    fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()> {
        self.0.send(packet).map(drop)
    }

    fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>> {
        self.0.set_read_timeout(Some(wait))?;
        let mut packet = [0; PACKET];
        match self.0.recv(&mut packet) {
            Ok(_) => Ok(Some(packet)),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(windows)]
mod system {
    use std::{io, mem, ptr, time::Duration};

    use windows_sys::{
        Win32::{
            Devices::{DeviceAndDriverInstallation::*, HumanInterfaceDevice::*, Usb::*},
            Foundation::*,
            Storage::FileSystem::*,
            System::{IO::*, Threading::CreateEventW},
        },
        core::GUID,
    };

    use super::{Kind, LEDGER, Link, PACKET};

    /// What the firmware tells Windows about itself: the newer models, and the Trezor One.
    const TREZOR: [GUID; 2] = [
        GUID::from_u128(0xc6c374a6_2285_4cb8_ab43_17647cea503d),
        GUID::from_u128(0x0263b512_88cb_4136_9613_5c8e109d8ef5),
    ];
    const LEDGER_USAGE_PAGE: u16 = 0xffa0;

    struct Handle(HANDLE);

    // SAFETY: a Windows handle may be used from any thread, and this one has a single owner.
    unsafe impl Send for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The paths of the connected devices with an interface of this class.
    fn paths(class: &GUID) -> Vec<Vec<u16>> {
        let mut found = vec![];
        // SAFETY: the structures have their sizes set, the buffer has the length Windows asked for and the alignment
        // of its header, and the list is destroyed once.
        unsafe {
            let list = SetupDiGetClassDevsW(class, ptr::null(), ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
            if list == INVALID_HANDLE_VALUE as HDEVINFO {
                return found;
            }
            for index in 0.. {
                let mut interface: SP_DEVICE_INTERFACE_DATA = mem::zeroed();
                interface.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
                if SetupDiEnumDeviceInterfaces(list, ptr::null(), class, index, &mut interface) == 0 {
                    break;
                }
                let mut size = 0;
                SetupDiGetDeviceInterfaceDetailW(list, &interface, ptr::null_mut(), 0, &mut size, ptr::null_mut());
                let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(2)];
                let detail = buffer.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                let empty = ptr::null_mut();
                if SetupDiGetDeviceInterfaceDetailW(list, &interface, detail, size, ptr::null_mut(), empty) != 0 {
                    let text = (&raw const (*detail).DevicePath).cast::<u16>();
                    let length = (0..size as usize / 2).take_while(|at| *text.add(*at) != 0).count();
                    let mut path = std::slice::from_raw_parts(text, length).to_vec();
                    path.push(0);
                    found.push(path);
                }
            }
            SetupDiDestroyDeviceInfoList(list);
        }
        found
    }

    fn open_path(path: &[u16]) -> io::Result<Handle> {
        // SAFETY: the path ends with a zero.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Handle(handle)) }
    }

    pub fn open(kind: Kind) -> io::Result<Vec<Box<dyn Link>>> {
        let mut links: Vec<Box<dyn Link>> = vec![];
        let mut problem = None;
        if kind == Kind::Ledger {
            // SAFETY: a plain out parameter.
            let class = unsafe {
                let mut class = mem::zeroed();
                HidD_GetHidGuid(&mut class);
                class
            };
            // Only the devices with the right maker in their path: others may be busy or slow to open.
            let maker: Vec<u16> = format!("vid_{LEDGER:04x}").encode_utf16().collect();
            for path in paths(&class) {
                let lower: Vec<u16> =
                    path.iter().map(|c| u8::try_from(*c).map_or(*c, |c| c.to_ascii_lowercase().into())).collect();
                if !lower.windows(maker.len()).any(|part| part == maker) {
                    continue;
                }
                match open_path(&path).and_then(Hid::new) {
                    Ok(Some(link)) => links.push(Box::new(link)),
                    Ok(None) => {}
                    Err(error) => problem = Some(error),
                }
            }
        } else {
            for path in TREZOR.iter().flat_map(paths) {
                match open_path(&path).and_then(WinUsb::new) {
                    Ok(link) => links.push(Box::new(link)),
                    Err(error) => problem = Some(error),
                }
            }
        }
        match problem {
            Some(error) if links.is_empty() => Err(error),
            _ => Ok(links),
        }
    }

    struct Hid {
        device: Handle,
        event: Handle,
    }

    impl Hid {
        /// `None` for the other interfaces of a Ledger, such as its security key.
        fn new(device: Handle) -> io::Result<Option<Self>> {
            // SAFETY: plain out parameters; the parsed data is freed once.
            unsafe {
                let (mut data, mut caps): (PHIDP_PREPARSED_DATA, HIDP_CAPS) = (mem::zeroed(), mem::zeroed());
                if !HidD_GetPreparsedData(device.0, &mut data) {
                    return Err(io::Error::last_os_error());
                }
                HidP_GetCaps(data, &mut caps);
                HidD_FreePreparsedData(data);
                if caps.UsagePage != LEDGER_USAGE_PAGE {
                    return Ok(None);
                }
                let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
                if event.is_null() {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(Some(Self { device, event: Handle(event) }))
                }
            }
        }

        /// Waits for a started transfer. `None` when it did not end in time; then it no longer runs.
        fn finish(&self, started: i32, state: &OVERLAPPED, wait: u32) -> io::Result<Option<u32>> {
            let mut count = 0;
            // SAFETY: `state` and the buffer of the transfer live in the caller until the transfer ended, because
            // this function waits for that even after a cancellation.
            unsafe {
                if started == 0 && GetLastError() != ERROR_IO_PENDING {
                    return Err(io::Error::last_os_error());
                }
                if GetOverlappedResultEx(self.device.0, state, &mut count, wait, 0) != 0 {
                    return Ok(Some(count));
                }
                let error = GetLastError();
                if !matches!(error, WAIT_TIMEOUT | ERROR_IO_INCOMPLETE) {
                    return Err(io::Error::from_raw_os_error(error.cast_signed()));
                }
                CancelIoEx(self.device.0, state);
                // It may have ended just before the cancellation.
                let ended = GetOverlappedResultEx(self.device.0, state, &mut count, u32::MAX, 0) != 0;
                Ok(ended.then_some(count))
            }
        }

        fn state(&self) -> OVERLAPPED {
            // SAFETY: zeros are a valid empty state.
            let mut state: OVERLAPPED = unsafe { mem::zeroed() };
            state.hEvent = self.event.0;
            state
        }
    }

    impl Link for Hid {
        fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()> {
            // The first byte is the number of the report, and these devices have only number 0.
            let mut report = [0; PACKET + 1];
            report[1..].copy_from_slice(packet);
            let mut state = self.state();
            // SAFETY: `finish` waits until the system no longer uses `report` and `state`.
            let started =
                unsafe { WriteFile(self.device.0, report.as_ptr(), report.len() as u32, ptr::null_mut(), &mut state) };
            let count = self.finish(started, &state, 5000)?;
            count.map(drop).ok_or_else(|| io::ErrorKind::TimedOut.into())
        }

        fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>> {
            let mut report = [0; PACKET + 1];
            let mut state = self.state();
            // SAFETY: like in `write`.
            let started = unsafe {
                ReadFile(self.device.0, report.as_mut_ptr(), report.len() as u32, ptr::null_mut(), &mut state)
            };
            let count = self.finish(started, &state, wait.as_millis() as u32)?;
            Ok(count.map(|_| report[1..].try_into().expect("64 bytes")))
        }
    }

    struct WinUsb {
        interface: WINUSB_INTERFACE_HANDLE,
        _device: Handle,
    }

    // SAFETY: like `Handle`.
    unsafe impl Send for WinUsb {}

    impl WinUsb {
        const IN: u8 = 0x81;
        const OUT: u8 = 0x01;

        fn new(device: Handle) -> io::Result<Self> {
            let mut interface = ptr::null_mut();
            // SAFETY: a plain out parameter.
            if unsafe { WinUsb_Initialize(device.0, &mut interface) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let link = Self { interface, _device: device };
            link.limit(Self::OUT, 5000);
            Ok(link)
        }

        fn limit(&self, pipe: u8, milliseconds: u32) {
            // SAFETY: the value is a u32, as this policy wants.
            unsafe {
                WinUsb_SetPipePolicy(self.interface, pipe, PIPE_TRANSFER_TIMEOUT, 4, (&raw const milliseconds).cast())
            };
        }
    }

    impl Drop for WinUsb {
        fn drop(&mut self) {
            // SAFETY: freed once, before the device handle.
            unsafe { WinUsb_Free(self.interface) };
        }
    }

    impl Link for WinUsb {
        fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()> {
            let mut count = 0;
            // SAFETY: without an overlapped state the call returns only after the transfer.
            let done = unsafe {
                WinUsb_WritePipe(self.interface, Self::OUT, packet.as_ptr(), PACKET as u32, &mut count, ptr::null())
            };
            if done == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }

        fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>> {
            self.limit(Self::IN, wait.as_millis() as u32);
            let (mut packet, mut count) = ([0; PACKET], 0);
            // SAFETY: like in `write`.
            let done = unsafe {
                WinUsb_ReadPipe(self.interface, Self::IN, packet.as_mut_ptr(), PACKET as u32, &mut count, ptr::null())
            };
            if done != 0 {
                return Ok((count > 0).then_some(packet));
            }
            // SAFETY: no arguments.
            match unsafe { GetLastError() } {
                ERROR_SEM_TIMEOUT => Ok(None),
                error => Err(io::Error::from_raw_os_error(error.cast_signed())),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::{
        ffi::{c_int, c_ulong, c_void},
        fs::{self, File, OpenOptions},
        io::{self, Read, Write},
        os::fd::AsRawFd,
        path::Path,
        time::Duration,
    };

    use super::{Kind, LEDGER, Link, PACKET};

    #[repr(C)]
    struct Poll {
        file: c_int,
        events: i16,
        happened: i16,
    }

    #[repr(C)]
    struct Bulk {
        endpoint: u32,
        length: u32,
        timeout: u32,
        data: *mut c_void,
    }

    unsafe extern "C" {
        fn poll(files: *mut Poll, count: c_ulong, timeout: c_int) -> c_int;
        fn ioctl(file: c_int, request: c_ulong, ...) -> c_int;
    }

    // From `linux/usbdevice_fs.h`, for 64-bit systems.
    const USBDEVFS_BULK: c_ulong = 0xc018_5502;
    const USBDEVFS_CLAIMINTERFACE: c_ulong = 0x8004_550f;

    /// The numbers and names in a `KEY=value` or plain file of the system.
    fn text(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default().trim().to_owned()
    }

    fn open_file(path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path)
    }

    pub fn open(kind: Kind) -> io::Result<Vec<Box<dyn Link>>> {
        let folder = if kind == Kind::Ledger { "/sys/class/hidraw" } else { "/sys/bus/usb/devices" };
        let mut links: Vec<Box<dyn Link>> = vec![];
        let mut problem = None;
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let place = entry.path();
            let link = if kind == Kind::Ledger {
                let ours = text(&place.join("device/uevent")).to_lowercase().contains(&format!(":0000{LEDGER:04x}:"));
                // The report description of the wallet's own interface starts with its usage page, 0xffa0.
                let page = fs::read(place.join("device/report_descriptor")).unwrap_or_default();
                if !ours || !page.starts_with(&[0x06, 0xa0, 0xff]) {
                    continue;
                }
                open_file(&Path::new("/dev").join(entry.file_name()))
                    .map(|file| Box::new(HidRaw(file)) as Box<dyn Link>)
            } else {
                if (text(&place.join("idVendor")).as_str(), text(&place.join("idProduct")).as_str()) != ("1209", "53c1")
                {
                    continue;
                }
                let number = |name: &str| text(&place.join(name)).parse::<u32>().unwrap_or_default();
                let path = format!("/dev/bus/usb/{:03}/{:03}", number("busnum"), number("devnum"));
                open_file(Path::new(&path)).and_then(Usb::new).map(|link| Box::new(link) as Box<dyn Link>)
            };
            match link {
                Ok(link) => links.push(link),
                Err(error) => problem = Some(error),
            }
        }
        match problem {
            Some(error) if links.is_empty() => Err(error),
            _ => Ok(links),
        }
    }

    struct HidRaw(File);

    impl Link for HidRaw {
        fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()> {
            // The first byte is the number of the report, and these devices have only number 0.
            let mut report = [0; PACKET + 1];
            report[1..].copy_from_slice(packet);
            self.0.write_all(&report)
        }

        fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>> {
            let mut file = Poll { file: self.0.as_raw_fd(), events: 1, happened: 0 };
            // SAFETY: one valid entry that lives during the call.
            match unsafe { poll(&mut file, 1, wait.as_millis() as c_int) } {
                0 => return Ok(None),
                count if count < 0 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            let mut packet = [0; PACKET];
            self.0.read_exact(&mut packet)?;
            Ok(Some(packet))
        }
    }

    struct Usb(File);

    impl Usb {
        fn new(file: File) -> io::Result<Self> {
            let interface: u32 = 0;
            // SAFETY: this request takes a pointer to an interface number. Closing the file releases it.
            let done = unsafe { ioctl(file.as_raw_fd(), USBDEVFS_CLAIMINTERFACE, &raw const interface) };
            if done < 0 { Err(io::Error::last_os_error()) } else { Ok(Self(file)) }
        }

        fn transfer(&self, endpoint: u32, packet: &mut [u8; PACKET], wait: Duration) -> io::Result<usize> {
            let (length, timeout) = (PACKET as u32, wait.as_millis() as u32);
            let mut bulk = Bulk { endpoint, length, timeout, data: packet.as_mut_ptr().cast() };
            // SAFETY: the buffer has the stated length and lives until the call returns.
            let count = unsafe { ioctl(self.0.as_raw_fd(), USBDEVFS_BULK, &raw mut bulk) };
            usize::try_from(count).map_err(|_| io::Error::last_os_error())
        }
    }

    impl Link for Usb {
        fn write(&mut self, packet: &[u8; PACKET]) -> io::Result<()> {
            self.transfer(0x01, &mut packet.clone(), Duration::from_secs(5)).map(drop)
        }

        fn read(&mut self, wait: Duration) -> io::Result<Option<[u8; PACKET]>> {
            let mut packet = [0; PACKET];
            match self.transfer(0x81, &mut packet, wait) {
                Ok(count) => Ok((count > 0).then_some(packet)),
                Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
                Err(error) => Err(error),
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod system {
    use super::{Kind, Link};

    // ponytail: no devices on macOS; that needs IOKit calls and a Mac to try them on.
    pub fn open(_: Kind) -> std::io::Result<Vec<Box<dyn Link>>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
