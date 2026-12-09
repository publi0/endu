//! Delivering a transcript into the destination application: the commit
//! points, foreground verification, clipboard preservation and restore,
//! the opt-in copy fallback, Enter-to-submit and sentence-aware joining of
//! contiguous dictation. The platform supplies the clipboard and posts the
//! paste shortcut, typed text and Return (`platform::paste`).

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, eyre};

use crate::platform::paste::{self, Clipboard, ClipboardSnapshot};
use crate::post_processing::Preferences as PostProcessing;
use crate::suppression::InputActivity;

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

/// Settle delay before the pre-paste clipboard is restored; the transcript
/// is readable by same-login apps until then.
const PASTE_RESTORE_DELAY: Duration = Duration::from_millis(250);
/// How long the target gets to read the clipboard after the paste shortcut.
const PASTE_SETTLE_DELAY: Duration = Duration::from_millis(100);

pub struct Paster {
    clipboard: Clipboard,
    activity: InputActivity,
    continuation: Option<Continuation>,
    clipboard_restore: Arc<Mutex<ClipboardRestore>>,
    prepared_clipboard: Option<PreparedClipboard>,
}

struct PreparedClipboard {
    change_count: isize,
    snapshot: ClipboardSnapshot,
    capture_ms: u128,
}

struct Continuation {
    revision: u64,
    target: Option<crate::context::ForegroundApplication>,
    inserted: String,
}

impl Continuation {
    fn applies_to(&self, revision: u64, target: &crate::context::ContextSnapshot) -> bool {
        self.revision == revision && self.target.is_some() && self.target == target.target
    }
}

struct ClipboardRestore<S = ClipboardSnapshot> {
    generation: u64,
    original: Option<S>,
    last_change_count: Option<isize>,
}

impl<S> Default for ClipboardRestore<S> {
    fn default() -> Self {
        Self {
            generation: 0,
            original: None,
            last_change_count: None,
        }
    }
}

impl<S> ClipboardRestore<S> {
    fn forget(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.original = None;
        self.last_change_count = None;
    }

    fn register(
        &mut self,
        previous: S,
        previous_change_count: isize,
        inserted_change_count: isize,
    ) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        if self.last_change_count != Some(previous_change_count) {
            self.original = Some(previous);
        }
        self.last_change_count = Some(inserted_change_count);
        self.generation
    }
}

impl Paster {
    pub fn new(activity: InputActivity) -> Self {
        Self {
            clipboard: Clipboard::system(),
            activity,
            continuation: None,
            clipboard_restore: Arc::new(Mutex::new(ClipboardRestore::default())),
            prepared_clipboard: None,
        }
    }

    pub fn prepare(&mut self) {
        // Linux clipboard change counters are process-local and do not observe
        // copies made in other applications; capture fresh at paste time so a
        // stale pre-recording snapshot can never overwrite a newer user copy.
        #[cfg(target_os = "linux")]
        {
            self.prepared_clipboard = None;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let change_count = self.clipboard.change_count();
            if self
                .prepared_clipboard
                .as_ref()
                .is_some_and(|prepared| prepared.change_count == change_count)
            {
                return;
            }
            self.prepared_clipboard = None;
            let _restore = self
                .clipboard_restore
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let started = Instant::now();
            match self.clipboard.capture() {
                Ok(snapshot) => {
                    self.prepared_clipboard = Some(PreparedClipboard {
                        change_count,
                        snapshot,
                        capture_ms: started.elapsed().as_millis(),
                    });
                }
                Err(error) => tracing::debug!(%error, "eager clipboard capture failed"),
            }
        }
    }

    /// Commit only after clipboard preparation, immediately before the first write.
    /// A rejected commit leaves both the clipboard and continuation unchanged.
    pub fn paste(
        &mut self,
        text: &str,
        target: &crate::context::ContextSnapshot,
        options: PasteOptions,
        commit: impl Fn() -> bool,
    ) -> Result<PasteOutcome> {
        let enabled = crate::app_settings::copy_on_paste_failure() || !paste::can_inject();
        let outcome = self.paste_attempt(text, target, options, &commit);
        fallback_after_attempt(outcome, enabled, &commit, || self.copy_fallback(text))
    }

    fn copy_fallback(&mut self, text: &str) -> Result<()> {
        let mut restore = self
            .clipboard_restore
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // This opt-in copy replaces the clipboard. Preserve it if possible so
        // a failed write can still be rolled back. No key event is posted.
        let previous_count = self.clipboard.change_count();
        let previous = self.clipboard.capture().ok();
        if self.clipboard.change_count() != previous_count {
            return Err(eyre!("clipboard changed while preparing the fallback copy"));
        }
        if let Err(error) = self.clipboard.write_text(text) {
            if let Some(previous) = previous
                && self.clipboard.restore(&previous).is_ok()
                && restore.last_change_count == Some(previous_count)
            {
                restore.last_change_count = Some(self.clipboard.change_count());
            }
            return Err(error);
        }
        // A restore scheduled by the failed paste must never erase this copy.
        restore.forget();
        self.prepared_clipboard = None;
        self.continuation = None;
        Ok(())
    }

    fn paste_attempt(
        &mut self,
        text: &str,
        target: &crate::context::ContextSnapshot,
        options: PasteOptions,
        commit: impl Fn() -> bool,
    ) -> Result<PasteOutcome> {
        let submit_after_paste = options.submit_after_paste;
        let revision = self.activity.revision();
        let text = self
            .continuation
            .as_ref()
            .filter(|continuation| continuation.applies_to(revision, target))
            .map_or_else(
                || text.to_string(),
                |continuation| {
                    join_with_case_policy(
                        &continuation.inserted,
                        text,
                        options.post_processing.controls_initial_case()
                            || options.preserve_name_case,
                    )
                },
            );
        // The bundle is inspected here, on the output worker, never on the
        // capture or shortcut threads.
        if target
            .target
            .as_ref()
            .and_then(crate::context::ForegroundApplication::bundle_path)
            .is_some_and(|install| paste::types_instead_of_pasting(&install))
        {
            tracing::debug!("typing instead of pasting into this application");
            let delivered = deliver_typed(
                &commit,
                || verified_target(&self.activity, target, submit_after_paste),
                |pid| paste::type_text(&text, pid),
                thread::sleep,
                |pid| {
                    submit_if_current(
                        submit_after_paste,
                        &commit,
                        || self.activity.interaction_revision(),
                        || {
                            target
                                .target
                                .as_ref()
                                .and_then(|target| target.current_process_id())
                                == Some(pid)
                        },
                        || paste::post_return(pid),
                    )
                },
            )?;
            let Some(submitted) = delivered else {
                return Ok(PasteOutcome::Deferred);
            };
            self.continuation = (!submitted).then_some(Continuation {
                revision,
                target: target.target.clone(),
                inserted: text,
            });
            return Ok(PasteOutcome::Pasted);
        }
        let generation = commit_targeted_paste(
            || {
                let restore = self
                    .clipboard_restore
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let previous_change_count = self.clipboard.change_count();
                let prepared = self.prepared_clipboard.take();
                let previous = if let Some(prepared) = prepared
                    && prepared.change_count == previous_change_count
                {
                    tracing::debug!(
                        clipboard_capture_ms = prepared.capture_ms,
                        "used eagerly captured clipboard"
                    );
                    prepared.snapshot
                } else {
                    let started = Instant::now();
                    let snapshot = self.clipboard.capture()?;
                    tracing::debug!(
                        clipboard_capture_ms = started.elapsed().as_millis(),
                        "captured clipboard at paste time"
                    );
                    snapshot
                };
                if self.clipboard.change_count() != previous_change_count {
                    return Err(eyre!("clipboard changed while Endu was preserving it"));
                }
                Ok((restore, previous, previous_change_count))
            },
            &commit,
            || verified_target(&self.activity, target, submit_after_paste),
            |(mut restore, previous, previous_change_count), pid| {
                if let Err(error) = self.clipboard.write_text(&text) {
                    if let Err(restore_error) = self.clipboard.restore(&previous) {
                        tracing::error!(%restore_error, "could not recover the clipboard after a failed write");
                    }
                    return Err(error);
                }
                let inserted_change_count = self.clipboard.change_count();
                Ok((
                    restore.register(previous, previous_change_count, inserted_change_count),
                    pid,
                ))
            },
        )?;

        let Some((generation, pid)) = generation else {
            return Ok(PasteOutcome::Deferred);
        };
        let clipboard_restore = self.clipboard_restore.clone();
        // The paste shortcut goes to the verified process only. It reports
        // no delivery result, so a silent failure in the recipient cannot be
        // detected here and still counts as Pasted.
        let submitted = complete_paste_with_submit(
            || paste::post_paste(pid),
            move || {
                thread::spawn(move || {
                    // The transcript sits on the shared pasteboard until the
                    // restore runs, so keep that window as short as the target
                    // app's paste handling allows.
                    thread::sleep(PASTE_RESTORE_DELAY);
                    let mut restore = clipboard_restore
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if restore.generation != generation {
                        return;
                    }
                    let clipboard = Clipboard::system();
                    if restore.last_change_count != Some(clipboard.change_count()) {
                        restore.original = None;
                        restore.last_change_count = None;
                        return;
                    }
                    let Some(previous) = restore.original.take() else {
                        return;
                    };
                    let result = clipboard.restore(&previous);
                    restore.last_change_count = None;
                    if let Err(error) = result {
                        tracing::warn!(%error, "could not restore clipboard after paste");
                    }
                });
            },
            thread::sleep,
            || {
                submit_if_current(
                    submit_after_paste,
                    &commit,
                    || self.activity.interaction_revision(),
                    || {
                        target
                            .target
                            .as_ref()
                            .and_then(|target| target.current_process_id())
                            == Some(pid)
                    },
                    || paste::post_return(pid),
                )
            },
        )?;
        self.continuation = (!submitted).then_some(Continuation {
            revision,
            target: target.target.clone(),
            inserted: text,
        });
        Ok(PasteOutcome::Pasted)
    }
}

/// The foreground-verified destination process, or None when the
/// destination moved or input since the shortcut voided Enter-to-submit.
fn verified_target(
    activity: &InputActivity,
    target: &crate::context::ContextSnapshot,
    submit_after_paste: Option<u64>,
) -> Option<i32> {
    if submit_after_paste.is_some_and(|expected| expected != activity.interaction_revision()) {
        return None;
    }
    target
        .target
        .as_ref()
        .and_then(|target| target.current_process_id())
}

/// Typed output for apps with the Chromium clipboard race. It never reads,
/// writes or restores the clipboard, so pending clipboard restores and the
/// eager snapshot are left alone and a failed attempt has nothing to roll
/// back. The rules match the clipboard path: commit first, then verify the
/// foreground destination, type into that process only, and send Return
/// only through `submit`, after the same settle delay. Returns None when the
/// destination is not current (deferred), or whether Return was sent.
fn deliver_typed(
    commit: impl FnOnce() -> bool,
    target: impl FnOnce() -> Option<i32>,
    type_text: impl FnOnce(i32) -> Result<()>,
    wait: impl FnOnce(Duration),
    submit: impl FnOnce(i32) -> bool,
) -> Result<Option<bool>> {
    let Some(pid) = commit_targeted_paste(|| Ok(()), commit, target, |(), pid| Ok(pid))? else {
        return Ok(None);
    };
    complete_paste_with_submit(|| type_text(pid), || {}, wait, || submit(pid)).map(Some)
}

/// The opt-in copy-on-paste-failure fallback. It copies the raw transcript
/// only on a detected failure or deferred output, never on cancellation or
/// shutdown (`commit` refuses those). Copying invalidates pending clipboard
/// restores, never records History and never counts as a paste.
fn fallback_after_attempt(
    outcome: Result<PasteOutcome>,
    enabled: bool,
    commit: &dyn Fn() -> bool,
    copy: impl FnOnce() -> Result<()>,
) -> Result<PasteOutcome> {
    if !enabled
        || matches!(
            outcome,
            Ok(PasteOutcome::Pasted | PasteOutcome::CopiedToClipboard)
        )
    {
        return outcome;
    }
    // Clipboard preparation can fail before the original output commit. Check
    // again here so cancellation/shutdown can still win before the fallback.
    if !commit() {
        return Err(eyre!("paste was cancelled"));
    }
    if let Err(error) = &outcome {
        tracing::warn!(%error, "automatic paste failed; copying the transcript instead");
    }
    copy().map_err(|error| {
        error.wrap_err("could not copy the transcript after automatic paste failed")
    })?;
    Ok(PasteOutcome::CopiedToClipboard)
}

pub(crate) fn commit_prepared_paste<P, T>(
    prepare: impl FnOnce() -> Result<P>,
    commit: impl FnOnce() -> bool,
    paste: impl FnOnce(P) -> Result<T>,
) -> Result<T> {
    let prepared = prepare()?;
    // Waiting for restoration and materializing promised clipboard data remain cancellable.
    // Once committed, even a failed first write may have changed the clipboard.
    if !commit() {
        return Err(eyre!("paste was cancelled"));
    }
    paste(prepared)
}

fn commit_targeted_paste<P, T>(
    prepare: impl FnOnce() -> Result<P>,
    commit: impl FnOnce() -> bool,
    target: impl FnOnce() -> Option<i32>,
    paste: impl FnOnce(P, i32) -> Result<T>,
) -> Result<Option<T>> {
    commit_prepared_paste(prepare, commit, |prepared| {
        target().map(|pid| paste(prepared, pid)).transpose()
    })
}

#[cfg(test)]
fn complete_paste(
    post_paste: impl FnOnce() -> Result<()>,
    schedule_restore: impl FnOnce(),
    wait: impl FnOnce(Duration),
) -> Result<()> {
    complete_paste_with_submit(post_paste, schedule_restore, wait, || false).map(|_| ())
}

fn complete_paste_with_submit(
    post_paste: impl FnOnce() -> Result<()>,
    schedule_restore: impl FnOnce(),
    wait: impl FnOnce(Duration),
    submit: impl FnOnce() -> bool,
) -> Result<bool> {
    let posted = post_paste();
    schedule_restore();
    posted?;
    // Keep the clipboard stable for the target's 100 ms consumption window.
    // This is not an acknowledgment; longer OS or application stalls can still lose a paste.
    wait(PASTE_SETTLE_DELAY);
    Ok(submit())
}

fn submit_if_current(
    intent: Option<u64>,
    output_allowed: impl FnOnce() -> bool,
    revision: impl FnOnce() -> u64,
    destination_is_current: impl FnOnce() -> bool,
    post: impl FnOnce() -> Result<()>,
) -> bool {
    let Some(expected) = intent else {
        return false;
    };
    if !output_allowed() || revision() != expected || !destination_is_current() {
        tracing::info!(
            "Return skipped after paste because output stopped, the destination changed, or user input intervened"
        );
        return false;
    }
    match post() {
        Ok(()) => true,
        Err(error) => {
            // Text was inserted, so retain normal paste/History success even if
            // Return could not be posted. Never repeat this through Paste Last.
            tracing::warn!(%error, "text pasted but Return could not be posted");
            false
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
impl Paster {
    /// A paster over `clipboard`, for platform clipboard tests.
    pub(crate) fn with_clipboard(clipboard: Clipboard, activity: InputActivity) -> Self {
        Self {
            clipboard,
            activity,
            continuation: None,
            clipboard_restore: Arc::new(Mutex::new(ClipboardRestore::default())),
            prepared_clipboard: None,
        }
    }

    /// The eagerly captured clipboard and the change count it was read at.
    pub(crate) fn prepared(&self) -> Option<(isize, &ClipboardSnapshot)> {
        self.prepared_clipboard
            .as_ref()
            .map(|prepared| (prepared.change_count, &prepared.snapshot))
    }
}

#[cfg(test)]
fn join(previous: &str, next: &str) -> String {
    join_with_preferences(previous, next, PostProcessing::default())
}

#[cfg(test)]
fn join_with_preferences(previous: &str, next: &str, preferences: PostProcessing) -> String {
    join_with_case_policy(previous, next, preferences.controls_initial_case())
}

fn join_with_case_policy(previous: &str, next: &str, preserve_case: bool) -> String {
    let sentence_start = ends_sentence(previous);
    let mut next = if preserve_case {
        next.to_owned()
    } else {
        set_initial_case(next, sentence_start)
    };
    let needs_space = previous
        .chars()
        .next_back()
        .is_some_and(|character| !character.is_whitespace() && !is_opening(character))
        && next
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace() && !is_closing(character));
    if needs_space {
        next.insert(0, ' ');
    }
    next
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(['\'', '"', ')', ']', '}'])
        .ends_with(['.', '?', '!'])
}

fn is_opening(character: char) -> bool {
    matches!(character, '(' | '[' | '{')
}

fn is_closing(character: char) -> bool {
    matches!(
        character,
        ',' | '.' | '?' | '!' | ';' | ':' | ')' | ']' | '}'
    )
}

fn set_initial_case(text: &str, uppercase: bool) -> String {
    let Some((index, character)) = text
        .char_indices()
        .find(|(_, character)| character.is_alphabetic())
    else {
        return text.to_string();
    };
    if uppercase && character.is_lowercase() {
        return replace_character(text, index, character.to_uppercase());
    }
    if !uppercase && character.is_uppercase() && sentence_initial_word(text, index) {
        return replace_character(text, index, character.to_lowercase());
    }
    text.to_string()
}

fn sentence_initial_word(text: &str, start: usize) -> bool {
    let word = text[start..]
        .split(|character: char| !character.is_alphabetic() && character != '\'')
        .next()
        .unwrap_or_default();
    matches!(
        word.to_ascii_lowercase().as_str(),
        "a" | "an"
            | "and"
            | "as"
            | "because"
            | "but"
            | "for"
            | "if"
            | "nor"
            | "or"
            | "so"
            | "the"
            | "then"
            | "though"
            | "to"
            | "when"
            | "while"
            | "yet"
    )
}

fn replace_character(text: &str, index: usize, replacement: impl Iterator<Item = char>) -> String {
    let character_length = text[index..].chars().next().unwrap().len_utf8();
    let mut output = String::with_capacity(text.len());
    output.push_str(&text[..index]);
    output.extend(replacement);
    output.push_str(&text[index + character_length..]);
    output
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[test]
    fn canonical_name_case_survives_continuation() {
        assert_eq!(
            join_with_case_policy("Next.", "nimbus-files", true),
            " nimbus-files"
        );
        assert_eq!(
            join_with_case_policy("Use", "OpenRouter", true),
            " OpenRouter"
        );
        assert_eq!(
            join_with_case_policy("Next.", "nimbus-files", false),
            " Nimbus-files"
        );
    }
    #[test]
    fn fallback_copies_only_detected_failures_when_enabled_and_committed() {
        use std::cell::Cell;
        for enabled in [false, true] {
            for cancelled in [false, true] {
                for error in [false, true] {
                    let copied = Cell::new(false);
                    let outcome = if error {
                        Err(eyre!("paste failure"))
                    } else {
                        Ok(PasteOutcome::Deferred)
                    };
                    let result = fallback_after_attempt(outcome, enabled, &|| !cancelled, || {
                        copied.set(true);
                        Ok(())
                    });
                    assert_eq!(copied.get(), enabled && !cancelled);
                    if copied.get() {
                        assert_eq!(result.unwrap(), PasteOutcome::CopiedToClipboard);
                    }
                }
            }
        }
        assert_eq!(
            fallback_after_attempt(
                Ok(PasteOutcome::Pasted),
                true,
                &|| panic!("already committed"),
                || panic!("successful paste must restore the clipboard normally")
            )
            .unwrap(),
            PasteOutcome::Pasted
        );
        assert!(
            fallback_after_attempt(Err(eyre!("paste failure")), true, &|| true, || Err(eyre!(
                "clipboard unavailable"
            )))
            .is_err()
        );
    }

    #[test]
    fn fallback_copy_invalidates_pending_clipboard_restoration() {
        let mut restore = ClipboardRestore::<()>::default();
        let original = ();
        let scheduled_generation = restore.register(original, 1, 2);
        restore.forget();
        assert_ne!(restore.generation, scheduled_generation);
        assert!(restore.original.is_none());
        assert!(restore.last_change_count.is_none());
    }

    #[test]
    fn typed_output_commits_then_verifies_the_destination_before_typing() {
        let steps = RefCell::new(Vec::new());
        let run = |committed: bool, target: Option<i32>, submit: bool| {
            steps.borrow_mut().clear();
            let result = deliver_typed(
                || {
                    steps.borrow_mut().push("commit".to_string());
                    committed
                },
                || {
                    steps.borrow_mut().push("verify".to_string());
                    target
                },
                |pid| {
                    steps.borrow_mut().push(format!("type {pid}"));
                    Ok(())
                },
                |delay| {
                    steps
                        .borrow_mut()
                        .push(format!("wait {}", delay.as_millis()))
                },
                |pid| {
                    steps.borrow_mut().push(format!("submit {pid}"));
                    submit
                },
            );
            (result, steps.borrow().clone())
        };

        let (result, order) = run(true, Some(42), true);
        assert_eq!(result.unwrap(), Some(true));
        assert_eq!(
            order,
            ["commit", "verify", "type 42", "wait 100", "submit 42"]
        );

        let (result, _) = run(true, Some(42), false);
        assert_eq!(result.unwrap(), Some(false));

        // A changed foreground defers without typing or sending Return.
        let (result, order) = run(true, None, true);
        assert_eq!(result.unwrap(), None);
        assert_eq!(order, ["commit", "verify"]);

        // Cancellation wins before the destination is even checked.
        let (result, order) = run(false, Some(42), true);
        assert!(result.is_err());
        assert_eq!(order, ["commit"]);
    }

    #[test]
    fn failed_typing_never_sends_return() {
        let submitted = Cell::new(false);
        let result = deliver_typed(
            || true,
            || Some(7),
            |_| Err(eyre!("could not create keyboard event")),
            |_| {},
            |_| {
                submitted.set(true);
                true
            },
        );
        assert!(result.is_err());
        assert!(!submitted.get());
    }

    #[test]
    fn return_follows_a_successful_paste_and_its_consumption_window() {
        let events = std::cell::RefCell::new(Vec::new());
        let sent = complete_paste_with_submit(
            || {
                events.borrow_mut().push("paste");
                Ok(())
            },
            || events.borrow_mut().push("restore scheduled"),
            |delay| {
                assert_eq!(delay, PASTE_SETTLE_DELAY);
                events.borrow_mut().push("wait");
            },
            || {
                submit_if_current(
                    Some(7),
                    || true,
                    || 7,
                    || true,
                    || {
                        events.borrow_mut().push("return");
                        Ok(())
                    },
                )
            },
        )
        .unwrap();
        assert!(sent);
        assert_eq!(
            *events.borrow(),
            ["paste", "restore scheduled", "wait", "return"]
        );
        assert!(
            complete_paste_with_submit(
                || Err(eyre!("paste failed")),
                || {},
                |_| panic!("no wait"),
                || panic!("no Return")
            )
            .is_err()
        );
    }

    #[test]
    fn return_is_not_sent_for_manual_paste_new_input_or_a_changed_destination() {
        for (intent, revision, same_target) in
            [(None, 7, true), (Some(7), 8, true), (Some(7), 7, false)]
        {
            assert!(!submit_if_current(
                intent,
                || true,
                || revision,
                || same_target,
                || panic!("must not send")
            ));
        }
        assert!(!submit_if_current(
            Some(7),
            || true,
            || 7,
            || true,
            || Err(eyre!("posting failed"))
        ));
    }

    #[test]
    fn shutdown_during_paste_settling_prevents_the_later_return() {
        let allowed = Cell::new(true);
        let submitted = complete_paste_with_submit(
            || Ok(()),
            || {},
            |_| allowed.set(false),
            || {
                submit_if_current(
                    Some(7),
                    || allowed.get(),
                    || 7,
                    || true,
                    || panic!("shutdown must not submit the pasted text"),
                )
            },
        )
        .unwrap();
        assert!(!submitted);
    }

    #[test]
    fn continuation_requires_the_same_application_and_input_revision() {
        use crate::context::{ContextSnapshot, ForegroundApplication};
        let target = ContextSnapshot {
            application: Some("Fixture A".into()),
            target: Some(ForegroundApplication::Test(1)),
        };
        let continuation = Continuation {
            revision: 7,
            target: target.target.clone(),
            inserted: "Previous dictation".into(),
        };
        assert!(continuation.applies_to(7, &target));
        assert!(!continuation.applies_to(8, &target));
        assert!(!continuation.applies_to(
            7,
            &ContextSnapshot {
                target: Some(ForegroundApplication::Test(2)),
                ..target.clone()
            }
        ));
        assert!(!continuation.applies_to(7, &ContextSnapshot::default()));
    }

    #[test]
    fn a_focus_change_during_clipboard_preparation_prevents_writes() {
        let current = Cell::new(10);
        let output = commit_targeted_paste(
            || {
                current.set(20);
                Ok("original clipboard")
            },
            || true,
            || (current.get() == 10).then_some(10),
            |_, _| -> Result<()> { panic!("changed target must not receive text") },
        )
        .unwrap();
        assert_eq!(output, None);
    }

    #[test]
    fn the_verified_process_is_kept_for_delivery_even_if_focus_moves_again() {
        let current = Cell::new(10);
        let routed = commit_targeted_paste(
            || Ok(()),
            || true,
            || {
                let verified = current.get();
                current.set(20);
                Some(verified)
            },
            |(), pid| Ok(pid),
        )
        .unwrap();
        assert_eq!(routed, Some(10));
        assert_eq!(current.get(), 20);
        assert!(
            commit_targeted_paste(
                || Ok(()),
                || false,
                || panic!("cancelled output must not inspect or deliver to a target"),
                |(), _| Ok(())
            )
            .is_err()
        );
    }

    #[test]
    fn rejected_commit_does_not_write_paste_or_restore() {
        let steps = RefCell::new(Vec::new());
        let result = commit_prepared_paste(
            || {
                steps.borrow_mut().push("prepare");
                Ok(())
            },
            || {
                steps.borrow_mut().push("commit");
                false
            },
            |()| {
                steps.borrow_mut().push("write");
                complete_paste(
                    || {
                        steps.borrow_mut().push("post");
                        Ok(())
                    },
                    || steps.borrow_mut().push("restore"),
                    |_| steps.borrow_mut().push("settle"),
                )
            },
        );

        assert_eq!(result.unwrap_err().to_string(), "paste was cancelled");
        assert_eq!(steps.into_inner(), ["prepare", "commit"]);
    }

    #[test]
    fn failed_preparation_does_not_commit_or_write() {
        let result = commit_prepared_paste(
            || Err::<(), _>(eyre!("snapshot failed")),
            || panic!("failed preparation must remain cancellable"),
            |()| -> Result<()> { panic!("failed preparation must not mutate the clipboard") },
        );

        assert_eq!(result.unwrap_err().to_string(), "snapshot failed");
    }

    #[test]
    fn sequential_pastes_settle_before_overwrite() {
        let clipboard = Cell::new("");
        let pending = Cell::new(false);
        let consumed = RefCell::new(Vec::new());
        let steps = RefCell::new(Vec::new());
        let paste = |text| {
            clipboard.set(text);
            complete_paste(
                || {
                    pending.set(true);
                    steps.borrow_mut().push("post");
                    Ok(())
                },
                || steps.borrow_mut().push("restore"),
                |delay| {
                    assert_eq!(delay, PASTE_SETTLE_DELAY);
                    assert!(pending.replace(false));
                    consumed.borrow_mut().push(clipboard.get());
                    steps.borrow_mut().push("settle");
                },
            )
        };

        paste("first").unwrap();
        assert_eq!(*consumed.borrow(), ["first"]);
        paste("second").unwrap();
        assert_eq!(*consumed.borrow(), ["first", "second"]);

        assert_eq!(
            steps.into_inner(),
            ["post", "restore", "settle", "post", "restore", "settle"]
        );
    }

    #[test]
    fn restoration_is_scheduled_after_a_stalled_post_completes() {
        let elapsed = Cell::new(Duration::ZERO);
        let restore_scheduled_at = Cell::new(None);

        complete_paste(
            || {
                elapsed.set(Duration::from_secs(1));
                assert_eq!(restore_scheduled_at.get(), None);
                Ok(())
            },
            || restore_scheduled_at.set(Some(elapsed.get())),
            |delay| elapsed.set(elapsed.get() + delay),
        )
        .unwrap();

        assert_eq!(restore_scheduled_at.get(), Some(Duration::from_secs(1)));
        assert_eq!(elapsed.get(), Duration::from_secs(1) + PASTE_SETTLE_DELAY);
    }

    #[test]
    fn failed_paste_still_schedules_restore_without_settling() {
        let steps = RefCell::new(Vec::new());
        let result = complete_paste(
            || {
                steps.borrow_mut().push("post");
                Err(eyre!("post failed"))
            },
            || steps.borrow_mut().push("restore"),
            |_| steps.borrow_mut().push("settle"),
        );

        assert_eq!(result.unwrap_err().to_string(), "post failed");
        assert_eq!(steps.into_inner(), ["post", "restore"]);
    }

    #[test]
    fn continuation_never_undoes_explicit_lowercase_preferences() {
        for preferences in [
            PostProcessing {
                lowercase: true,
                ..PostProcessing::default()
            },
            PostProcessing {
                lowercase_initial: true,
                ..PostProcessing::default()
            },
        ] {
            assert_eq!(
                join_with_preferences("Previous sentence.", "olá João", preferences),
                " olá João"
            );
        }
        assert_eq!(join("Previous sentence.", "olá João"), " Olá João");
    }

    #[test]
    fn joins_contiguous_dictation_with_sentence_aware_spacing() {
        assert_eq!(
            join("Because if I don't do that,", "And if you see it."),
            " and if you see it."
        );
        assert_eq!(
            join("And if you see it.", "well, that works."),
            " Well, that works."
        );
        assert_eq!(join("Already spaced. ", "Next sentence."), "Next sentence.");
        assert_eq!(join("Hello", ", world."), ", world.");
    }

    #[test]
    fn preserves_likely_proper_nouns_mid_sentence() {
        assert_eq!(join("Open", "GitHub next."), " GitHub next.");
        assert_eq!(join("Message", "Slack now."), " Slack now.");
    }

    #[test]
    fn rapid_pastes_keep_the_original_clipboard_for_the_latest_restore() {
        let mut restore = ClipboardRestore::<String>::default();
        let original = "original image".to_string();
        let first_insert = "first".to_string();

        let first = restore.register(original.clone(), 10, 12);
        let second = restore.register(first_insert, 12, 14);

        assert_ne!(first, second);
        assert_eq!(restore.original, Some(original));
        assert_eq!(restore.last_change_count, Some(14));
    }
}
