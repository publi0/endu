//! The foreground application on Windows: the process that owns the
//! foreground window, told apart from a later process with a reused id by
//! its start time.

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use color_eyre::eyre::{Result, bail};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_FOREGROUND, EnumChildWindows, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, TranslateMessage,
    WINEVENT_OUTOFCONTEXT, WM_QUIT,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::util::{from_wide, wide};

/// A running process, identified by its id and start time.
#[derive(Clone, Debug, PartialEq)]
pub struct Application {
    pid: u32,
    started: u64,
    path: Option<PathBuf>,
}

struct Process(HANDLE);

impl Process {
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: Opens a query-only handle, closed on drop.
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .ok()
            .map(Self)
    }

    fn started(&self) -> Option<u64> {
        let mut created = FILETIME::default();
        let mut unused = [FILETIME::default(); 3];
        // SAFETY: A valid handle and writable FILETIMEs.
        unsafe {
            GetProcessTimes(
                self.0,
                &mut created,
                &mut unused[0],
                &mut unused[1],
                &mut unused[2],
            )
        }
        .ok()?;
        Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    fn path(&self) -> Option<PathBuf> {
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        // SAFETY: `buffer` holds `length` UTF-16 units.
        unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        }
        .ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buffer[..length as usize],
        )))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: The handle came from OpenProcess and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn window_process(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: Writes the owning process id.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// A Store app's frame belongs to ApplicationFrameHost; the app itself owns
/// a child window. Returns that child's process, if any.
fn hosted_app(frame: HWND, host: u32) -> Option<u32> {
    unsafe extern "system" fn visit(child: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` points to the `(host, found)` pair below.
        let search = unsafe { &mut *(found.0 as *mut (u32, Option<u32>)) };
        let pid = window_process(child);
        if pid != 0 && pid != search.0 {
            search.1 = Some(pid);
            return BOOL::from(false);
        }
        BOOL::from(true)
    }
    let mut search = (host, None);
    // SAFETY: The callback only runs during this call.
    let _ =
        unsafe { EnumChildWindows(Some(frame), Some(visit), LPARAM((&raw mut search) as isize)) };
    search.1
}

impl Application {
    pub fn capture() -> Result<Self> {
        // SAFETY: Reads the foreground window handle.
        let window = unsafe { GetForegroundWindow() };
        if window.is_invalid() {
            bail!("Windows did not report a foreground window");
        }
        let mut pid = window_process(window);
        if pid == 0 {
            bail!("Windows did not report the foreground process");
        }
        let mut process = Process::open(pid);
        let mut path = process.as_ref().and_then(Process::path);
        if path
            .as_ref()
            .and_then(|path| path.file_name())
            .is_some_and(|name| name.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
            && let Some(app) = hosted_app(window, pid)
        {
            pid = app;
            process = Process::open(pid);
            path = process.as_ref().and_then(Process::path);
        }
        let started = process.as_ref().and_then(Process::started).unwrap_or(0);
        Ok(Self { pid, started, path })
    }

    pub(crate) fn pid(&self) -> Option<i32> {
        i32::try_from(self.pid).ok().filter(|pid| *pid > 0)
    }

    pub fn current_process_id(&self) -> Option<i32> {
        if Self::capture().ok().as_ref() != Some(self) {
            return None;
        }
        self.pid()
    }

    /// The directory the executable is installed in.
    pub fn bundle_path(&self) -> Option<PathBuf> {
        self.path.as_ref()?.parent().map(PathBuf::from)
    }

    /// The executable's description ("Google Chrome"), else its file name.
    pub fn name(&self) -> Option<String> {
        let path = self.path.as_ref()?;
        file_description(path).or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
    }
}

fn file_description(path: &std::path::Path) -> Option<String> {
    let path = wide(&path.to_string_lossy());
    // SAFETY: Valid path; sizing call.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` holds `size` bytes.
    unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast()) }
        .ok()?;
    let query = |name: &str| -> Option<(*const u8, u32)> {
        let name = wide(name);
        let mut value = std::ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: `data` is the version block just read; the result points
        // inside it.
        unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                PCWSTR(name.as_ptr()),
                &mut value,
                &mut length,
            )
        }
        .as_bool()
        .then_some((value.cast_const().cast(), length))
    };
    let read_description = |language: u16, code_page: u16| -> Option<String> {
        let (text, length) = query(&format!(
            r"\StringFileInfo\{language:04x}{code_page:04x}\FileDescription"
        ))?;
        if length == 0 {
            return None;
        }
        // SAFETY: The string value holds `length` UTF-16 units inside `data`.
        let units = unsafe { std::slice::from_raw_parts(text.cast::<u16>(), length as usize) };
        let description = from_wide(units).trim().to_owned();
        (!description.is_empty()).then_some(description)
    };
    if let Some((translations, length)) = query(r"\VarFileInfo\Translation") {
        let count = (length as usize) / 4;
        for index in 0..count {
            // SAFETY: Each entry is a (language, code_page) pair of u16s inside `data`.
            let (language, code_page) = unsafe {
                let pair = translations.cast::<u16>().add(index * 2);
                (pair.read_unaligned(), pair.add(1).read_unaligned())
            };
            if let Some(description) = read_description(language, code_page) {
                return Some(description);
            }
        }
    }
    read_description(0x0409, 0x04b0)
}

thread_local! {
    static ON_ACTIVATE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    ON_ACTIVATE.with(|callback| {
        if let Some(callback) = callback.borrow().as_ref() {
            callback();
        }
    });
}

/// Calls back whenever another window becomes the foreground window, on a
/// thread of its own; unregisters on drop.
pub struct ActivationObserver {
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl ActivationObserver {
    pub fn start(callback: impl Fn() + Send + 'static) -> Self {
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("endu-foreground".into())
            .spawn(move || {
                let mut message = MSG::default();
                // Creates this thread's message queue before anyone posts to it.
                // SAFETY: A plain peek on the calling thread's queue.
                let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
                ON_ACTIVATE.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));
                // SAFETY: Out-of-context hook delivered to this thread's queue.
                let hook = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        None,
                        Some(foreground_changed),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    )
                };
                if hook.is_invalid() {
                    tracing::warn!("could not watch foreground window changes");
                }
                // SAFETY: Reads this thread's id.
                let _ = ready.send(unsafe { GetCurrentThreadId() });
                // SAFETY: The standard message loop for this thread's hook.
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                if !hook.is_invalid() {
                    // SAFETY: The hook was installed on this thread.
                    let _ = unsafe { UnhookWinEvent(hook) };
                }
                ON_ACTIVATE.with(|slot| slot.borrow_mut().take());
            });
        match worker {
            Ok(worker) => Self {
                thread_id: started.recv().unwrap_or(0),
                worker: Some(worker),
            },
            Err(error) => {
                tracing::warn!(%error, "could not start the foreground observer");
                Self {
                    thread_id: 0,
                    worker: None,
                }
            }
        }
    }
}

impl Drop for ActivationObserver {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: Ends the observer thread's message loop.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
