//! Recording audio behaviour on Windows: the default output endpoint's
//! volume, pausing media sessions the system media controls know, and a
//! system-required power request while dictating.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::core::{PCWSTR, PWSTR};

use super::util::{self, wide};
use crate::volume_fade::{VolumeDevice, VolumeState};

/// Keeps the system out of idle sleep while held.
pub struct PreventSleep {
    request: isize,
}

impl PreventSleep {
    pub fn start() -> std::io::Result<Self> {
        let mut reason = wide("Endu intentional recording");
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
        };
        // SAFETY: `context` and its string outlive the call; Windows copies them.
        let request = unsafe { PowerCreateRequest(&context) }.map_err(std::io::Error::other)?;
        // SAFETY: A request handle just created.
        if let Err(error) = unsafe { PowerSetRequest(request, PowerRequestSystemRequired) } {
            // SAFETY: Closes the handle created above.
            let _ = unsafe { CloseHandle(request) };
            return Err(std::io::Error::other(error));
        }
        Ok(Self {
            request: request.0 as isize,
        })
    }
}

impl Drop for PreventSleep {
    fn drop(&mut self) {
        let request = HANDLE(self.request as *mut _);
        // SAFETY: This guard owns the request and releases it once.
        unsafe {
            if let Err(error) = PowerClearRequest(request, PowerRequestSystemRequired) {
                tracing::warn!(%error, "could not release the power request");
            }
            let _ = CloseHandle(request);
        }
    }
}

fn default_render_device() -> Option<IMMDevice> {
    util::ensure_com();
    // SAFETY: Standard enumerator creation in the joined apartment.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    // SAFETY: A valid enumerator.
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: Windows allocates the id; it is freed below.
    let id = unsafe { device.GetId() }.ok()?;
    // SAFETY: `id` is a valid NUL-terminated string until freed.
    let text = unsafe { id.to_string() }.ok();
    // SAFETY: Frees the string GetId allocated.
    unsafe { CoTaskMemFree(Some(id.0.cast_const().cast())) };
    text
}

/// The default output endpoint, remembered by its id. The endpoint's
/// volume interface is opened per call, so this stays usable from whichever
/// thread fades it.
pub struct OutputVolume {
    id: String,
}

impl OutputVolume {
    pub fn default_output() -> Option<Self> {
        let id = device_id(&default_render_device()?)?;
        Some(Self { id })
    }

    fn endpoint(&self) -> Option<IAudioEndpointVolume> {
        util::ensure_com();
        let id = wide(&self.id);
        // SAFETY: Opens the remembered endpoint directly by ID so a mid-clip
        // default-output switch still restores this device's volume.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
        let device = unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr())) }.ok()?;
        unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }.ok()
    }
}

impl VolumeDevice for OutputVolume {
    fn is_current_output(&mut self) -> bool {
        default_render_device()
            .and_then(|device| device_id(&device))
            .is_some_and(|id| id == self.id)
    }

    fn read(&mut self) -> Option<VolumeState> {
        let endpoint = self.endpoint()?;
        // SAFETY: A valid endpoint volume interface.
        let volume = unsafe { endpoint.GetMasterVolumeLevelScalar() }.ok()?;
        // SAFETY: As above.
        let muted = unsafe { endpoint.GetMute() }
            .ok()
            .map(|muted| muted.as_bool());
        Some(VolumeState { volume, muted })
    }

    fn write(&mut self, volume: f32) -> bool {
        let Some(endpoint) = self.endpoint() else {
            return false;
        };
        // SAFETY: A valid endpoint volume interface; no event context.
        unsafe { endpoint.SetMasterVolumeLevelScalar(volume.clamp(0.0, 1.0), std::ptr::null()) }
            .is_ok()
    }
}

/// The media sessions Endu paused. A browser has one session per tab, so
/// they are kept themselves, never looked up again by app.
#[derive(Default)]
pub struct PausedMedia(Vec<windows::Media::Control::GlobalSystemMediaTransportControlsSession>);

impl std::fmt::Debug for PausedMedia {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PausedMedia({} sessions)", self.0.len())
    }
}

impl PausedMedia {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Bounds WinRT SMTC IPC waits so a stalled media app never hangs the
/// recording-environment worker or shutdown.
const SMTC_TIMEOUT: Duration = Duration::from_millis(1500);
const SMTC_WAIT_SLICE: Duration = Duration::from_millis(50);

fn wait_async<T: windows::core::RuntimeType>(
    operation: windows_future::IAsyncOperation<T>,
) -> Option<T> {
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let notify = Arc::clone(&signal);
    let handler = windows_future::AsyncOperationCompletedHandler::new(move |_, _| {
        let (done, cvar) = &*notify;
        *done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_one();
        Ok(())
    });
    if operation.SetCompleted(&handler).is_err() {
        return None;
    }
    let deadline = Instant::now() + SMTC_TIMEOUT;
    let (done, cvar) = &*signal;
    let mut guard = done.lock().unwrap_or_else(|e| e.into_inner());
    while !*guard {
        if crate::SHUTDOWN.load(Ordering::Relaxed) {
            let _ = operation.Cancel();
            return None;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = operation.Cancel();
            tracing::debug!("SMTC async operation timed out");
            return None;
        };
        let (next, _) = cvar
            .wait_timeout(guard, remaining.min(SMTC_WAIT_SLICE))
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
    }
    operation.GetResults().ok()
}

mod sessions {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession,
        GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus,
    };

    use super::{util, wait_async};

    pub(super) fn all() -> Option<Vec<GlobalSystemMediaTransportControlsSession>> {
        util::ensure_com();
        let operation = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?;
        let manager = wait_async(operation)?;
        Some(manager.GetSessions().ok()?.into_iter().collect())
    }

    pub(super) fn status(
        session: &GlobalSystemMediaTransportControlsSession,
    ) -> Option<GlobalSystemMediaTransportControlsSessionPlaybackStatus> {
        session
            .GetPlaybackInfo()
            .and_then(|info| info.PlaybackStatus())
            .ok()
    }

    pub(super) fn is_playing(session: &GlobalSystemMediaTransportControlsSession) -> bool {
        status(session) == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
    }

    pub(super) fn is_paused(session: &GlobalSystemMediaTransportControlsSession) -> bool {
        status(session) == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused)
    }
}

/// Pauses every session that is playing and keeps those sessions. Sessions
/// that were already paused stay out, so resuming never starts something
/// the user had stopped.
pub fn pause_media() -> PausedMedia {
    let Some(sessions) = sessions::all() else {
        tracing::debug!("media sessions are unavailable");
        return PausedMedia::default();
    };
    let paused = sessions
        .into_iter()
        .filter(sessions::is_playing)
        .filter(|session| {
            session
                .TryPauseAsync()
                .ok()
                .and_then(wait_async)
                .unwrap_or(false)
        })
        .collect();
    PausedMedia(paused)
}

/// Plays again the sessions Endu paused that are still paused: one the user
/// stopped or started meanwhile is left as it is.
pub fn resume_media(paused: &PausedMedia) {
    util::ensure_com();
    for session in paused
        .0
        .iter()
        .filter(|session| sessions::is_paused(session))
    {
        if let Ok(operation) = session.TryPlayAsync() {
            let _ = wait_async(operation);
        }
    }
}
