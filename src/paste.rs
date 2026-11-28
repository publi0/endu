//! Delivering a transcript into the destination application. The platform
//! implements [`Paster`]; this module holds what every implementation shares.

use crate::post_processing::Preferences as PostProcessing;

pub use crate::platform::paste::Paster;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasteOutcome {
    Pasted,
    Deferred,
    CopiedToClipboard,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PasteOptions {
    pub submit_after_paste: Option<u64>,
    pub post_processing: PostProcessing,
    pub preserve_name_case: bool,
}
