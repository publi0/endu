//! The foreground application through NSWorkspace.

use std::ptr::NonNull;

use block2::RcBlock;
use color_eyre::eyre::{Result, eyre};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

/// A retained application instance. NSRunningApplication's equality is the
/// SDK's supported identity comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct Application(Retained<NSRunningApplication>);

impl Application {
    pub fn capture() -> Result<Self> {
        autoreleasepool(|_| {
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(Self)
                .ok_or_else(|| eyre!("macOS did not report a foreground application"))
        })
    }

    pub fn current_process_id(&self) -> Option<i32> {
        autoreleasepool(|_| {
            if Self::capture().ok().as_ref() != Some(self) || self.0.isTerminated() {
                return None;
            }
            let pid = self.0.processIdentifier();
            (pid > 0).then_some(pid)
        })
    }

    /// The application's bundle directory. Reads only metadata macOS already
    /// holds.
    pub fn bundle_path(&self) -> Option<std::path::PathBuf> {
        autoreleasepool(|_| {
            self.0
                .bundleURL()?
                .path()
                .map(|path| path.to_string().into())
        })
    }

    pub fn name(&self) -> Option<String> {
        self.0.localizedName().map(|name| name.to_string())
    }
}

/// Calls back whenever another application becomes active; unregisters on
/// drop.
pub struct ActivationObserver {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl ActivationObserver {
    pub fn start(callback: impl Fn() + Send + 'static) -> Self {
        autoreleasepool(|_| {
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            // SAFETY: AppKit's notification name is an immutable static.
            let name = unsafe { NSWorkspaceDidActivateApplicationNotification };
            let callback = RcBlock::new(move |_: NonNull<NSNotification>| callback());
            // SAFETY: The observer is removed on Drop before the owner ends.
            let token = unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &callback)
            };
            Self { center, token }
        })
    }
}

impl Drop for ActivationObserver {
    fn drop(&mut self) {
        // SAFETY: The token came from this center's addObserver call.
        unsafe { self.center.removeObserver(self.token.as_ref()) };
    }
}
