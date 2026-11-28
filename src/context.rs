//! The foreground application, recorded with each History entry.

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TrySendError};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::Duration;

use color_eyre::eyre::Result;
#[cfg(test)]
use color_eyre::eyre::eyre;

use crate::doorbell::Doorbell;
use crate::platform::foreground;

/// A specific running application instance, not just a display name or a
/// reusable process id; the platform defines what identifies it.
#[derive(Clone, Debug, PartialEq)]
pub enum ForegroundApplication {
    Native(foreground::Application),
    #[cfg(test)]
    Test(u64),
}

impl ForegroundApplication {
    fn capture() -> Result<Self> {
        foreground::Application::capture().map(Self::Native)
    }

    /// The process id, only while this instance is still the foreground
    /// application.
    pub fn current_process_id(&self) -> Option<i32> {
        match self {
            Self::Native(application) => application.current_process_id(),
            #[cfg(test)]
            Self::Test(_) => None,
        }
    }

    /// The application's install directory (its bundle on macOS), for
    /// inspecting the frameworks it embeds.
    pub fn bundle_path(&self) -> Option<std::path::PathBuf> {
        match self {
            Self::Native(application) => application.bundle_path(),
            #[cfg(test)]
            Self::Test(_) => None,
        }
    }

    fn name(&self) -> Option<String> {
        match self {
            Self::Native(application) => application.name(),
            #[cfg(test)]
            Self::Test(_) => Some("Test application".into()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextSnapshot {
    pub application: Option<String>,
    pub target: Option<ForegroundApplication>,
}

pub struct ContextMonitor {
    pub updates: Receiver<ContextSnapshot>,
    observer: Option<foreground::ActivationObserver>,
    #[cfg(test)]
    stop: Option<Arc<AtomicBool>>,
}

impl ContextMonitor {
    pub fn start(wake: Arc<Doorbell>) -> Self {
        let (sender, updates) = mpsc::sync_channel(8);
        let state = Arc::new(Mutex::new((None::<ContextSnapshot>, None::<String>)));
        let capture_and_publish = {
            let sender = sender.clone();
            let state = state.clone();
            let wake = wake.clone();
            move || {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                let (previous, previous_error) = &mut *guard;
                let context = match ContextSnapshot::capture() {
                    Ok(context) => {
                        *previous_error = None;
                        context
                    }
                    Err(error) => {
                        let error = error.to_string();
                        if previous_error.as_ref() != Some(&error) {
                            tracing::warn!(%error, "could not capture foreground context");
                            *previous_error = Some(error);
                        }
                        ContextSnapshot::default()
                    }
                };
                if publish_context_and_wake(&sender, previous, context, Some(&wake)) {
                    // Published or unchanged.
                }
            }
        };
        capture_and_publish();
        let observer = foreground::ActivationObserver::start(capture_and_publish);
        Self {
            updates,
            observer: Some(observer),
            #[cfg(test)]
            stop: None,
        }
    }

    #[cfg(test)]
    fn start_with_capture(
        mut capture: impl FnMut() -> Result<ContextSnapshot> + Send + 'static,
        poll_interval: Duration,
    ) -> Self {
        let (sender, updates) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        thread::spawn(move || {
            let mut previous = None;
            let mut previous_error = None;
            while !worker_stop.load(Ordering::Acquire) {
                let context = match capture() {
                    Ok(context) => {
                        previous_error = None;
                        context
                    }
                    Err(error) => {
                        let error = error.to_string();
                        if previous_error.as_ref() != Some(&error) {
                            tracing::warn!(%error, "could not capture foreground context");
                            previous_error = Some(error);
                        }
                        ContextSnapshot::default()
                    }
                };
                if !publish_context(&sender, &mut previous, context) {
                    break;
                }
                thread::sleep(poll_interval);
            }
        });
        Self {
            updates,
            observer: None,
            stop: Some(stop),
        }
    }
}

#[cfg(test)]
fn publish_context(
    sender: &mpsc::SyncSender<ContextSnapshot>,
    previous: &mut Option<ContextSnapshot>,
    context: ContextSnapshot,
) -> bool {
    publish_context_and_wake(sender, previous, context, None)
}

fn publish_context_and_wake(
    sender: &mpsc::SyncSender<ContextSnapshot>,
    previous: &mut Option<ContextSnapshot>,
    context: ContextSnapshot,
    wake: Option<&Doorbell>,
) -> bool {
    if previous.as_ref() == Some(&context) {
        return true;
    }
    match sender.try_send(context.clone()) {
        Ok(()) => {
            *previous = Some(context);
            if let Some(wake) = wake {
                wake.ring();
            }
        }
        Err(TrySendError::Full(_)) => {}
        Err(TrySendError::Disconnected(_)) => return false,
    }
    true
}

impl Drop for ContextMonitor {
    fn drop(&mut self) {
        // Dropping the observer unregisters it.
        self.observer.take();
        #[cfg(test)]
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Release);
        }
    }
}

impl ContextSnapshot {
    pub fn capture() -> Result<Self> {
        let target = ForegroundApplication::capture()?;
        Ok(Self {
            application: target.name(),
            target: Some(target),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn monitor_invalidates_stale_context_after_capture_failure() {
        let captured = ContextSnapshot {
            application: Some("Zed".into()),
            target: Some(ForegroundApplication::Test(1)),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let capture_calls = calls.clone();
        let expected = captured.clone();
        let monitor = ContextMonitor::start_with_capture(
            move || {
                if capture_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(captured.clone())
                } else {
                    Err(eyre!("capture failed"))
                }
            },
            Duration::from_millis(1),
        );

        assert_eq!(
            monitor
                .updates
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            expected
        );
        assert_eq!(
            monitor
                .updates
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            ContextSnapshot::default()
        );
    }
}
