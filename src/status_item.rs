//! The menu bar (or system tray) item. The platform draws it; this module
//! holds the actions its menu sends to the app.

pub use crate::platform::status_item::{
    animate, handle_indicator, install, installed, is_animating, set_pending_update,
    set_ready_to_paste, set_stores,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatusItemAction {
    OpenSettings,
    OpenMicrophone,
    OpenProviders,
    OpenPostProcessing,
    OpenModels,
    OpenHud,
    OpenHistory,
    /// Opens one failed recording in History.
    OpenRecovery(String),
    OpenStatistics,
    PasteLast,
    SetLanguage(String),
    SetMicrophone(Option<String>),
    CopyRecentHistory(u64),
    RestartToUpdate,
    Quit,
}
