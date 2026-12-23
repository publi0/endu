//! The dictation pipeline: one transcription worker that sends each finished
//! clip to OpenRouter, and one output worker that pastes results in
//! submission order, records History, and answers "paste last".
//!
//! Capture never waits on this pipeline. Its queues are bounded, accepted
//! jobs keep their order, and a cancelled job never pastes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use color_eyre::eyre::Result;

use crate::context::ContextSnapshot;
use crate::dictation::DictationClip;
use crate::doorbell::Doorbell;
use crate::history::{History, HistoryDraft};
use crate::openrouter::StepReport;
use crate::paste::{PasteOptions, PasteOutcome, Paster};
use crate::suppression::InputActivity;

const MAX_PENDING_OUTPUTS: usize = 16;

pub enum WorkerEvent {
    ReadyToPaste {
        job_id: Option<DictationJobId>,
        copied_to_clipboard: bool,
    },
    Completed {
        job_id: DictationJobId,
        result: Result<String, String>,
    },
    /// The job left the queue and is being transcribed.
    Transcribing {
        job_id: DictationJobId,
    },
    /// The job's recording was very quiet.
    Quiet {
        job_id: DictationJobId,
    },
    Cancelled {
        job_id: DictationJobId,
    },
    Pasted {
        result: Result<String, String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DictationJobId(u64);

impl DictationJobId {
    pub const fn value(self) -> u64 {
        self.0
    }
}

struct TranscriptionJob {
    job_id: DictationJobId,
    control: Arc<JobControl>,
    submitted_at: Instant,
    clip: DictationClip,
    context: ContextSnapshot,
    options: PasteOptions,
    vocabulary: crate::vocabulary::Snapshot,
}

/// Pipeline timings carried from transcription through output.
#[derive(Clone, Copy)]
struct JobTimings {
    total_started: Instant,
    queue_ms: u128,
    audio_ms: u64,
    inference_ms: u128,
}

struct CompletedTranscript {
    options: PasteOptions,
    text: String,
    context: ContextSnapshot,
    timings: JobTimings,
    report: Option<StepReport>,
}

struct LastTranscript {
    completed: CompletedTranscript,
    has_pasted: bool,
    /// History's recovery copy of a transcript that was not pasted.
    recovered: Option<crate::recording_recovery::RecoveredText>,
}

enum OutputJob {
    PreparePaste,
    /// Wakes the blocked worker so it observes shutdown.
    Shutdown,
    Completed {
        job_id: DictationJobId,
        control: Arc<JobControl>,
        result: Box<Result<CompletedTranscript, String>>,
        /// Saved-audio cleanup, settled once the output outcome is known.
        /// Dropping it resolves the recording.
        recovery: Option<Box<crate::recording_recovery::PendingResolution>>,
    },
    Cancelled {
        job_id: DictationJobId,
    },
    PasteLast {
        sequence: u64,
        target: ContextSnapshot,
    },
}

impl OutputJob {
    fn sequence(&self) -> u64 {
        match self {
            Self::PreparePaste | Self::Shutdown => u64::MAX,
            Self::Completed { job_id, .. } | Self::Cancelled { job_id } => job_id.0,
            Self::PasteLast { sequence, .. } => *sequence,
        }
    }
}

const TRANSCRIPTION_QUEUE_CAPACITY: usize = 4;

struct TranscriptionQueue {
    inner: Mutex<(VecDeque<TranscriptionJob>, bool)>,
    available: Condvar,
}

impl TranscriptionQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new((VecDeque::with_capacity(TRANSCRIPTION_QUEUE_CAPACITY), false)),
            available: Condvar::new(),
        }
    }

    fn try_push(&self, job: TranscriptionJob) -> Result<(), (Box<TranscriptionJob>, &'static str)> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.1 {
            return Err((Box::new(job), "dictation worker is unavailable"));
        }
        if guard.0.len() >= TRANSCRIPTION_QUEUE_CAPACITY {
            return Err((Box::new(job), "dictation queue is full"));
        }
        guard.0.push_back(job);
        self.available.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<TranscriptionJob> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = guard.0.pop_front() {
                return Some(job);
            }
            if guard.1 {
                return None;
            }
            guard = self
                .available
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close_and_drain(&self) -> Vec<TranscriptionJob> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = true;
        let drained = guard.0.drain(..).collect();
        self.available.notify_all();
        drained
    }
}

const CANCEL_NONE: u8 = 0;
const CANCEL_DISCARD: u8 = 1;
const CANCEL_KEEP_FOR_RETRY: u8 = 2;
const CANCEL_SHUTDOWN: u8 = 3;

struct JobControl {
    cancelled: AtomicBool,
    cancel_mode: AtomicU8,
    output_started: Mutex<bool>,
    cancel_flag: Arc<AtomicBool>,
}

impl Default for JobControl {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            cancel_mode: AtomicU8::new(CANCEL_NONE),
            output_started: Mutex::new(false),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl JobControl {
    fn with_cancel_flag(cancel_flag: Arc<AtomicBool>) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            cancel_mode: AtomicU8::new(CANCEL_NONE),
            output_started: Mutex::new(false),
            cancel_flag,
        }
    }

    fn cancel_with_mode(&self, mode: u8) -> bool {
        let output_started = self
            .output_started
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *output_started {
            return false;
        }
        if self
            .cancel_mode
            .compare_exchange(CANCEL_NONE, mode, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.cancel_flag.store(true, Ordering::Release);
        self.cancelled.store(true, Ordering::Release);
        true
    }

    /// Cancel due to explicit user Escape unless output already began.
    /// Returns whether this call cancelled.
    fn cancel(&self) -> bool {
        self.cancel_with_mode(CANCEL_DISCARD)
    }

    /// Stop processing from the HUD without discarding saved audio, keeping
    /// the recording in History for manual retry.
    fn cancel_for_recovery(&self) -> bool {
        self.cancel_with_mode(CANCEL_KEEP_FOR_RETRY)
    }

    /// Cancel during app shutdown without marking the job as user-cancelled,
    /// so queued/in-flight audio is preserved in Recording Recovery.
    fn cancel_for_shutdown(&self) {
        let _ = self.cancel_with_mode(CANCEL_SHUTDOWN);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn is_user_cancelled(&self) -> bool {
        self.cancel_mode.load(Ordering::Acquire) == CANCEL_DISCARD
    }

    fn keep_for_recovery(&self) -> bool {
        self.cancel_mode.load(Ordering::Acquire) == CANCEL_KEEP_FOR_RETRY
    }

    fn recovery_cancel(&self) -> crate::recording_recovery::RecoveryCancel {
        match self.cancel_mode.load(Ordering::Acquire) {
            CANCEL_DISCARD => crate::recording_recovery::RecoveryCancel::Discard,
            CANCEL_KEEP_FOR_RETRY => crate::recording_recovery::RecoveryCancel::KeepForRetry,
            _ => crate::recording_recovery::RecoveryCancel::None,
        }
    }

    /// Commit to output; refused once cancelled.
    fn begin_output(&self) -> bool {
        let mut output_started = self
            .output_started
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.is_cancelled() {
            return false;
        }
        *output_started = true;
        true
    }
}

/// Releases outputs strictly in sequence order.
#[derive(Default)]
struct OrderedOutputs {
    waiting: BTreeMap<u64, OutputJob>,
    next_sequence: u64,
}

impl OrderedOutputs {
    fn push(&mut self, job: OutputJob) -> Vec<OutputJob> {
        if job.sequence() < self.next_sequence {
            preserve_output_job_for_shutdown(job);
            return Vec::new();
        }
        if let Some(replaced) = self.waiting.insert(job.sequence(), job) {
            preserve_output_job_for_shutdown(replaced);
        }
        let mut ready = Vec::new();
        while let Some(job) = self.waiting.remove(&self.next_sequence) {
            ready.push(job);
            self.next_sequence += 1;
        }
        ready
    }

    /// Preserves every still-waiting job when the output worker exits, so a
    /// completed transcript is never resolved (and its audio deleted) without
    /// having been pasted.
    fn drain_preserving_shutdown(&mut self) {
        for (_, job) in std::mem::take(&mut self.waiting) {
            preserve_output_job_for_shutdown(job);
        }
    }
}

/// Settles one output job that shutdown (or the output channel closing)
/// kept from reaching `finish_output`, mirroring the transcription worker:
/// a user discard resolves, a stopped job keeps its audio for Retry, and
/// anything else keeps its transcript (or audio without one) in recovery.
fn preserve_output_job_for_shutdown(job: OutputJob) {
    let OutputJob::Completed {
        control,
        result,
        recovery: Some(pending),
        ..
    } = job
    else {
        return;
    };
    let pending = *pending;
    if control.is_user_cancelled() {
        pending.finish();
    } else if control.keep_for_recovery() {
        pending.preserve_stopped();
    } else {
        let (text, report) = match *result {
            Ok(completed) => (
                (!completed.text.trim().is_empty()).then_some(completed.text),
                completed.report,
            ),
            Err(_) => (None, None),
        };
        pending.preserve_for_shutdown(text, report);
    }
}

pub struct DictationWorker {
    transcription_jobs: Arc<TranscriptionQueue>,
    output_jobs: Option<SyncSender<OutputJob>>,
    events: Receiver<WorkerEvent>,
    state: Arc<Mutex<WorkerState>>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
    transcription_worker: Option<thread::JoinHandle<()>>,
    output_worker: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct WorkerState {
    next_sequence: u64,
    jobs: BTreeMap<DictationJobId, Arc<JobControl>>,
    pending_pastes: usize,
    shutting_down: bool,
}

impl WorkerState {
    fn next_output_sequence(&self) -> Result<u64, &'static str> {
        if self.shutting_down {
            return Err("dictation worker is unavailable");
        }
        // Count accepted work even after it leaves a channel for ordered buffering.
        if self.jobs.len() + self.pending_pastes >= MAX_PENDING_OUTPUTS {
            return Err("dictation queue is full");
        }
        Ok(self.next_sequence)
    }

    fn cancel_latest(&self) -> Option<DictationJobId> {
        self.jobs
            .iter()
            .rev()
            .find_map(|(&job_id, control)| control.cancel().then_some(job_id))
    }

    fn cancel_current_for_recovery(&self) -> Option<DictationJobId> {
        self.jobs
            .iter()
            .find_map(|(&job_id, control)| control.cancel_for_recovery().then_some(job_id))
    }
}

/// Worker events for the listener. Each send rings its doorbell: the output
/// worker stops reporting busy just before its final event, and an idle
/// listener must still report that event at once.
#[derive(Clone)]
struct WorkerEvents {
    sender: mpsc::Sender<WorkerEvent>,
    wake: Arc<Doorbell>,
}

impl WorkerEvents {
    fn send(&self, event: WorkerEvent) -> Result<(), mpsc::SendError<WorkerEvent>> {
        self.sender.send(event)?;
        self.wake.ring();
        Ok(())
    }
}

impl DictationWorker {
    pub fn start(
        activity: InputActivity,
        history: Option<History>,
        recovery: crate::recording_recovery::RecordingRecovery,
        wake: Arc<Doorbell>,
    ) -> Self {
        let shutdown_recovery = recovery.clone();
        Self::start_with_recovery(
            wake,
            history,
            Some(shutdown_recovery),
            move |samples, context, vocabulary, live, preferences, control| {
                let cancel_flag = control.cancel_flag.clone();
                recovery.transcribe_original_with_cancel(
                    samples,
                    context.application.as_deref(),
                    preferences,
                    || control.recovery_cancel(),
                    |samples| {
                        crate::providers::batch::transcribe_cancellable(
                            samples,
                            vocabulary,
                            live,
                            Some(cancel_flag),
                        )
                    },
                )
            },
            move || {
                let mut paster = Paster::new(activity);
                Box::new(move |prepare_only, text, target, options, commit| {
                    if prepare_only {
                        paster.prepare();
                        Ok(PasteOutcome::Pasted)
                    } else {
                        paster.paste(text, target, options, commit)
                    }
                })
            },
        )
    }

    #[cfg(test)]
    fn start_with(
        wake: Arc<Doorbell>,
        history: Option<History>,
        mut transcribe: impl FnMut(
            &[f32],
            &ContextSnapshot,
            &crate::vocabulary::Snapshot,
            Option<crate::providers::streaming::PendingLive>,
            crate::post_processing::Preferences,
        ) -> Result<crate::openrouter::transcribe::Transcription>
        + Send
        + 'static,
        create_paste: impl FnOnce() -> Box<PasteFn<'static>> + Send + 'static,
    ) -> Self {
        Self::start_with_recovery(
            wake,
            history,
            None,
            move |samples, context, vocabulary, live, preferences, _control| {
                (
                    transcribe(samples, context, vocabulary, live, preferences),
                    None,
                )
            },
            create_paste,
        )
    }

    fn start_with_recovery(
        wake: Arc<Doorbell>,
        history: Option<History>,
        recovery: Option<crate::recording_recovery::RecordingRecovery>,
        transcribe: impl FnMut(
            &[f32],
            &ContextSnapshot,
            &crate::vocabulary::Snapshot,
            Option<crate::providers::streaming::PendingLive>,
            crate::post_processing::Preferences,
            &JobControl,
        ) -> (
            Result<crate::openrouter::transcribe::Transcription>,
            Option<crate::recording_recovery::PendingResolution>,
        ) + Send
        + 'static,
        create_paste: impl FnOnce() -> Box<PasteFn<'static>> + Send + 'static,
    ) -> Self {
        let transcription_jobs = Arc::new(TranscriptionQueue::new());
        let (output_jobs, output_receiver) = mpsc::sync_channel::<OutputJob>(8);
        let (event_sender, events) = mpsc::channel();
        let event_sender = WorkerEvents {
            sender: event_sender,
            wake,
        };
        let state = Arc::new(Mutex::new(WorkerState::default()));

        let output_worker = thread::spawn({
            let state = state.clone();
            let events = event_sender.clone();
            move || {
                let mut paste = create_paste();
                run_output_worker(output_receiver, &mut *paste, history, &state, &events)
            }
        });

        let transcription_worker = thread::spawn({
            let jobs = transcription_jobs.clone();
            let output = output_jobs.clone();
            let state = state.clone();
            let recovery = recovery.clone();
            move || {
                run_transcription_queue(jobs, &output, &event_sender, &state, recovery, transcribe);
            }
        });

        Self {
            transcription_jobs,
            output_jobs: Some(output_jobs),
            events,
            state,
            recovery,
            transcription_worker: Some(transcription_worker),
            output_worker: Some(output_worker),
        }
    }

    /// A worker with injected transcription and paste, for listener tests.
    #[cfg(test)]
    pub(crate) fn for_test(
        wake: Arc<Doorbell>,
        transcribe: impl FnMut(&[f32]) -> Result<crate::openrouter::transcribe::Transcription>
        + Send
        + 'static,
        mut paste: impl FnMut(&str, PasteOptions) -> Result<PasteOutcome> + Send + 'static,
    ) -> Self {
        let mut transcribe = transcribe;
        Self::start_with(
            wake,
            None,
            move |samples, _, _, _, _| transcribe(samples),
            move || {
                Box::new(move |prepare_only, text, _, options, commit| {
                    if prepare_only {
                        return Ok(PasteOutcome::Pasted);
                    }
                    assert!(commit());
                    paste(text, options)
                })
            },
        )
    }

    pub fn transcribe(
        &self,
        clip: DictationClip,
        context: ContextSnapshot,
        submit_after_paste: Option<u64>,
    ) -> Result<DictationJobId, &'static str> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let job_id = DictationJobId(state.next_output_sequence()?);
        let control = Arc::new(match clip.live.as_ref() {
            Some(live) => JobControl::with_cancel_flag(live.cancellation_flag()),
            None => JobControl::default(),
        });
        let vocabulary = clip
            .live
            .as_ref()
            .map_or_else(crate::vocabulary::Snapshot::current, |live| {
                live.vocabulary.clone()
            });
        let pushed = self.transcription_jobs.try_push(TranscriptionJob {
            job_id,
            control: control.clone(),
            submitted_at: Instant::now(),
            options: PasteOptions {
                submit_after_paste,
                post_processing: crate::post_processing::Preferences::current(),
                preserve_name_case: false,
            },
            clip,
            vocabulary,
            context,
        });
        match pushed {
            Ok(()) => {
                state.next_sequence += 1;
                state.jobs.insert(job_id, control);
                Ok(job_id)
            }
            Err((rejected, message)) => {
                // Never lose finished speech just because earlier dictations
                // are still transcribing: keep it for a manual Retry. The
                // save writes files, so it runs after the state lock drops.
                drop(state);
                if let Some(recovery) = &self.recovery {
                    let application = rejected.context.application.clone();
                    let samples = rejected.clip.into_transcription_samples();
                    if message == "dictation queue is full" {
                        recovery.save_queue_full(&samples, application.as_deref());
                    } else {
                        recovery.save_untranscribed(&samples, application.as_deref());
                    }
                }
                Err(message)
            }
        }
    }

    /// Capture the clipboard ahead of the first paste while nothing is queued.
    pub fn prepare_paste(&self) {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.shutting_down || !state.jobs.is_empty() || state.pending_pastes > 0 {
            return;
        }
        drop(state);
        if let Some(output_jobs) = &self.output_jobs {
            let _ = output_jobs.try_send(OutputJob::PreparePaste);
        }
    }

    pub fn paste_last(&self, target: ContextSnapshot) -> Result<(), &'static str> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let sequence = state.next_output_sequence()?;
        self.output_jobs
            .as_ref()
            .ok_or("dictation worker is unavailable")?
            .try_send(OutputJob::PasteLast { sequence, target })
            .map(|()| {
                state.next_sequence += 1;
                state.pending_pastes += 1;
            })
            .map_err(queue_error)
    }

    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.events.try_recv().ok()
    }

    pub fn is_busy(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        !state.jobs.is_empty() || state.pending_pastes > 0
    }

    pub fn pending_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .jobs
            .len()
    }

    pub fn cancel_latest(&self) -> Option<DictationJobId> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let job_id = state.cancel_latest()?;
        drop(state);
        let _ = self
            .output_jobs
            .as_ref()?
            .try_send(OutputJob::Cancelled { job_id });
        Some(job_id)
    }

    /// Stops the oldest active transcription job and keeps its saved audio in
    /// Recording Recovery so the user can retry it from History later.
    pub fn cancel_current_for_recovery(&self) -> Option<DictationJobId> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let job_id = state.cancel_current_for_recovery()?;
        drop(state);
        let _ = self
            .output_jobs
            .as_ref()?
            .try_send(OutputJob::Cancelled { job_id });
        Some(job_id)
    }

    fn shutdown(&mut self) {
        {
            // Output commits take this same lock. A pending clipboard write can
            // no longer begin once shutdown wins; an already committed paste finishes.
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.shutting_down = true;
            for control in state.jobs.values() {
                control.cancel_for_shutdown();
            }
            state.jobs.clear();
            state.pending_pastes = 0;
        }
        let queued = self.transcription_jobs.close_and_drain();
        if let Some(recovery) = &self.recovery {
            for job in queued {
                if job.control.keep_for_recovery() {
                    let samples = job.clip.into_transcription_samples();
                    recovery.save_stopped(&samples, job.context.application.as_deref());
                } else if !job.control.is_user_cancelled() {
                    let samples = job.clip.into_transcription_samples();
                    recovery.save_untranscribed(&samples, job.context.application.as_deref());
                }
            }
        }
        // A detached transcription worker can keep its sender alive, so the
        // output worker would not see a disconnect. If the queue is full, the
        // worker is not waiting and checks shutdown after its next job.
        if let Some(output_jobs) = self.output_jobs.take() {
            let _ = output_jobs.try_send(OutputJob::Shutdown);
        }
        join_worker(self.output_worker.take(), "dictation output");
        if let Some(worker) = self.transcription_worker.take()
            && worker.is_finished()
        {
            join_worker(Some(worker), "dictation transcription");
        }
        // Dropping an unfinished handle detaches the remote request. Its worker
        // checks shutdown before publishing the result or starting queued clips.
    }
}

impl Drop for DictationWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
fn run_transcription_worker(
    jobs: Receiver<TranscriptionJob>,
    output: &SyncSender<OutputJob>,
    events: &WorkerEvents,
    state: &Mutex<WorkerState>,
    mut transcribe: impl FnMut(
        &[f32],
        &ContextSnapshot,
        &crate::vocabulary::Snapshot,
        Option<crate::providers::streaming::PendingLive>,
        crate::post_processing::Preferences,
    ) -> Result<crate::openrouter::transcribe::Transcription>,
) {
    let queue = Arc::new(TranscriptionQueue::new());
    while let Ok(job) = jobs.recv() {
        let _ = queue.try_push(job);
    }
    {
        let mut guard = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = true;
    }
    run_transcription_queue(
        queue,
        output,
        events,
        state,
        None,
        move |samples, context, vocabulary, live, preferences, _control| {
            (
                transcribe(samples, context, vocabulary, live, preferences),
                None,
            )
        },
    );
}

fn run_transcription_queue(
    jobs: Arc<TranscriptionQueue>,
    output: &SyncSender<OutputJob>,
    events: &WorkerEvents,
    state: &Mutex<WorkerState>,
    recovery: Option<crate::recording_recovery::RecordingRecovery>,
    mut transcribe: impl FnMut(
        &[f32],
        &ContextSnapshot,
        &crate::vocabulary::Snapshot,
        Option<crate::providers::streaming::PendingLive>,
        crate::post_processing::Preferences,
        &JobControl,
    ) -> (
        Result<crate::openrouter::transcribe::Transcription>,
        Option<crate::recording_recovery::PendingResolution>,
    ),
) {
    prioritize_transcription_thread();
    while let Some(mut job) = jobs.pop() {
        if is_shutting_down(state) {
            if job.control.keep_for_recovery()
                && let Some(recovery) = &recovery
            {
                let samples = job.clip.into_transcription_samples();
                recovery.save_stopped(&samples, job.context.application.as_deref());
            } else if !job.control.is_user_cancelled()
                && let Some(recovery) = &recovery
            {
                let samples = job.clip.into_transcription_samples();
                recovery.save_untranscribed(&samples, job.context.application.as_deref());
            }
            break;
        }
        if job.control.keep_for_recovery() {
            if let Some(recovery) = &recovery {
                let samples = job.clip.into_transcription_samples();
                recovery.save_stopped(&samples, job.context.application.as_deref());
            }
            let _ = output.send(OutputJob::Cancelled { job_id: job.job_id });
            continue;
        }
        if job.control.is_user_cancelled() {
            let _ = output.send(OutputJob::Cancelled { job_id: job.job_id });
            continue;
        }
        let _ = events.send(WorkerEvent::Transcribing { job_id: job.job_id });
        let queue_ms = job.submitted_at.elapsed().as_millis();
        let audio_ms = job.clip.duration_ms();
        let input_description = job.clip.input.clone();
        let live = job.clip.live.take().map(|live| *live);
        let samples = job.clip.into_transcription_samples();
        if crate::microphone::record(&samples, input_description) {
            let _ = events.send(WorkerEvent::Quiet { job_id: job.job_id });
        }
        let started = Instant::now();
        let (result, pending_cleanup) = transcribe(
            &samples,
            &job.context,
            &job.vocabulary,
            live,
            job.options.post_processing,
            &job.control,
        );
        if is_shutting_down(state) {
            if let Some(pending) = pending_cleanup {
                if job.control.is_user_cancelled() {
                    pending.finish();
                } else if job.control.keep_for_recovery() {
                    pending.preserve_stopped();
                } else {
                    let (recovered_text, report) = match result {
                        Ok(transcription) => {
                            let restored = job.vocabulary.restore(transcription.text.trim());
                            let text = restored.text.trim().to_owned();
                            ((!text.is_empty()).then_some(text), transcription.report)
                        }
                        Err(_) => (None, None),
                    };
                    pending.preserve_for_shutdown(recovered_text, report);
                }
            }
            break;
        }
        if job.control.keep_for_recovery() {
            if let Some(pending) = pending_cleanup {
                pending.preserve_stopped();
            }
            if output
                .send(OutputJob::Cancelled { job_id: job.job_id })
                .is_err()
            {
                break;
            }
            continue;
        }
        let timings = JobTimings {
            total_started: job.submitted_at,
            queue_ms,
            audio_ms,
            inference_ms: started.elapsed().as_millis(),
        };
        let result = result
            .map(|transcription| {
                // Recovery already formatted once before resolving the saved audio.
                let restored = job.vocabulary.restore(transcription.text.trim());
                CompletedTranscript {
                    options: PasteOptions {
                        preserve_name_case: restored.preserve_initial_case,
                        ..job.options
                    },
                    text: restored.text.trim().to_owned(),
                    context: job.context,
                    timings,
                    report: transcription.report,
                }
            })
            .map_err(|error| format!("{error:#}"));
        // The output worker settles recovery after pasting, so its fsync never
        // delays the paste, and an unpasted transcript stays in History.
        let sent = output.send(OutputJob::Completed {
            job_id: job.job_id,
            control: job.control,
            result: Box::new(result),
            recovery: pending_cleanup.map(Box::new),
        });
        if sent.is_err() {
            break;
        }
    }
}

/// `paste(prepare_only, text, commit)` either captures the clipboard
/// ahead of time or pastes `text` once `commit` accepts.
type PasteFn<'a> = dyn FnMut(bool, &str, &ContextSnapshot, PasteOptions, &dyn Fn() -> bool) -> Result<PasteOutcome>
    + 'a;

fn run_output_worker(
    jobs: Receiver<OutputJob>,
    paste: &mut PasteFn<'_>,
    history: Option<History>,
    state: &Mutex<WorkerState>,
    events: &WorkerEvents,
) {
    let mut last_transcript = None;
    let mut ordered = OrderedOutputs::default();
    while !is_shutting_down(state) {
        // Blocks while idle: shutdown sends its own wake-up job.
        let Ok(job) = jobs.recv() else {
            break;
        };
        if is_shutting_down(state) || matches!(job, OutputJob::Shutdown) {
            preserve_output_job_for_shutdown(job);
            break;
        }
        if matches!(job, OutputJob::PreparePaste) {
            let _ = paste(
                true,
                "",
                &ContextSnapshot::default(),
                PasteOptions::default(),
                &|| true,
            );
            continue;
        }
        let mut ready = ordered.push(job).into_iter();
        while let Some(job) = ready.next() {
            if is_shutting_down(state) {
                preserve_output_job_for_shutdown(job);
                for job in ready {
                    preserve_output_job_for_shutdown(job);
                }
                ordered.drain_preserving_shutdown();
                return;
            }
            let event = finish_output(
                job,
                &mut |text, target, options, commit| paste(false, text, target, options, commit),
                &mut last_transcript,
                history.as_ref(),
                state,
            );
            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
            match &event {
                WorkerEvent::Completed { job_id, .. }
                | WorkerEvent::Cancelled { job_id }
                | WorkerEvent::ReadyToPaste {
                    job_id: Some(job_id),
                    ..
                } => {
                    state.jobs.remove(job_id);
                }
                WorkerEvent::Pasted { .. } | WorkerEvent::ReadyToPaste { job_id: None, .. } => {
                    state.pending_pastes = state.pending_pastes.saturating_sub(1);
                }
                WorkerEvent::Transcribing { .. } | WorkerEvent::Quiet { .. } => {}
            }
            drop(state);
            if events.send(event).is_err() {
                for job in ready {
                    preserve_output_job_for_shutdown(job);
                }
                ordered.drain_preserving_shutdown();
                return;
            }
        }
    }
    ordered.drain_preserving_shutdown();
}

fn is_shutting_down(state: &Mutex<WorkerState>) -> bool {
    state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .shutting_down
}

/// Serialize every clipboard commit, including Paste Last, against shutdown.
fn commit_output(state: &Mutex<WorkerState>, commit: &dyn Fn() -> bool) -> bool {
    let state = state.lock().unwrap_or_else(|error| error.into_inner());
    !state.shutting_down && commit()
}

/// `paste(text, commit)` pastes `text` once `commit` accepts.
type OutputPasteFn<'a> =
    dyn FnMut(&str, &ContextSnapshot, PasteOptions, &dyn Fn() -> bool) -> Result<PasteOutcome> + 'a;

fn finish_output(
    job: OutputJob,
    paste: &mut OutputPasteFn<'_>,
    last_transcript: &mut Option<LastTranscript>,
    history: Option<&History>,
    state: &Mutex<WorkerState>,
) -> WorkerEvent {
    match job {
        OutputJob::PreparePaste | OutputJob::Shutdown => {
            unreachable!("paste preparation and shutdown bypass ordered output")
        }
        OutputJob::Completed {
            job_id,
            control,
            result,
            recovery,
        } if !control.is_cancelled() => {
            let completed = match *result {
                Ok(completed) => completed,
                Err(error) => {
                    if !commit_output(state, &|| control.begin_output()) {
                        return WorkerEvent::Cancelled { job_id };
                    }
                    return WorkerEvent::Completed {
                        job_id,
                        result: Err(error),
                    };
                }
            };
            if completed.text.is_empty() {
                if !commit_output(state, &|| control.begin_output()) {
                    return WorkerEvent::Cancelled { job_id };
                }
                return WorkerEvent::Completed {
                    job_id,
                    result: Ok(String::new()),
                };
            }
            let paste_started = Instant::now();
            let commit = || commit_output(state, &|| control.begin_output());
            let outcome = paste(
                &completed.text,
                &completed.context,
                completed.options,
                &commit,
            );
            match outcome {
                Ok(PasteOutcome::Pasted) => {
                    if let Some(history) = history {
                        record_history(history, &completed);
                    }
                    tracing::info!(
                        audio_ms = completed.timings.audio_ms,
                        queue_ms = completed.timings.queue_ms,
                        inference_ms = completed.timings.inference_ms,
                        paste_ms = paste_started.elapsed().as_millis(),
                        total_ms = completed.timings.total_started.elapsed().as_millis(),
                        "dictation pipeline completed"
                    );
                    if let Some(recovery) = recovery {
                        recovery.finish();
                    }
                    let text = completed.text.clone();
                    *last_transcript = Some(LastTranscript {
                        completed,
                        has_pasted: true,
                        recovered: None,
                    });
                    WorkerEvent::Completed {
                        job_id,
                        result: Ok(text),
                    }
                }
                Ok(PasteOutcome::CopiedToClipboard) => {
                    // The clipboard write already passed the output commit gate.
                    // A later shutdown must not relabel that completed copy as cancelled.
                    let recovered = recovery
                        .and_then(|r| r.keep_unpasted(&completed.text, completed.report.clone()));
                    *last_transcript = Some(LastTranscript {
                        completed,
                        has_pasted: false,
                        recovered,
                    });
                    WorkerEvent::ReadyToPaste {
                        job_id: Some(job_id),
                        copied_to_clipboard: true,
                    }
                }
                outcome => {
                    // Reserving the final outcome also serializes retaining text
                    // against Escape/shutdown when clipboard preparation failed.
                    if !commit() {
                        return WorkerEvent::Cancelled { job_id };
                    }
                    let recovered = recovery
                        .and_then(|r| r.keep_unpasted(&completed.text, completed.report.clone()));
                    *last_transcript = Some(LastTranscript {
                        completed,
                        has_pasted: false,
                        recovered,
                    });
                    match outcome {
                        Ok(PasteOutcome::Deferred) => WorkerEvent::ReadyToPaste {
                            job_id: Some(job_id),
                            copied_to_clipboard: false,
                        },
                        Err(error) => WorkerEvent::Completed {
                            job_id,
                            result: Err(error.to_string()),
                        },
                        Ok(PasteOutcome::Pasted | PasteOutcome::CopiedToClipboard) => {
                            unreachable!()
                        }
                    }
                }
            }
        }
        OutputJob::Completed {
            job_id,
            control,
            recovery,
            ..
        } => {
            if control.keep_for_recovery()
                && let Some(pending) = recovery
            {
                pending.preserve_stopped();
            }
            WorkerEvent::Cancelled { job_id }
        }
        OutputJob::Cancelled { job_id } => WorkerEvent::Cancelled { job_id },
        OutputJob::PasteLast { target, .. } => {
            let Some(last) = last_transcript else {
                return WorkerEvent::Pasted {
                    result: Err("no previous transcript is available".into()),
                };
            };
            match paste(
                &last.completed.text,
                &target,
                PasteOptions {
                    submit_after_paste: None,
                    ..last.completed.options
                },
                &|| commit_output(state, &|| true),
            ) {
                Ok(result @ (PasteOutcome::Deferred | PasteOutcome::CopiedToClipboard)) => {
                    WorkerEvent::ReadyToPaste {
                        job_id: None,
                        copied_to_clipboard: result == PasteOutcome::CopiedToClipboard,
                    }
                }
                Ok(PasteOutcome::Pasted) => {
                    if !last.has_pasted {
                        last.completed.context = target;
                        if let Some(history) = history {
                            record_history(history, &last.completed);
                        }
                        if let Some(recovered) = last.recovered.take() {
                            recovered.discard();
                        }
                        last.has_pasted = true;
                    }
                    WorkerEvent::Pasted {
                        result: Ok(last.completed.text.clone()),
                    }
                }
                Err(error) => WorkerEvent::Pasted {
                    result: Err(error.to_string()),
                },
            }
        }
    }
}

/// Record one pasted result. History failures never fail the paste.
fn record_history(history: &History, completed: &CompletedTranscript) {
    let draft = HistoryDraft {
        text: completed.text.clone(),
        application: completed.context.application.clone(),
        audio_ms: completed.timings.audio_ms,
        inference_ms: completed.timings.inference_ms as u64,
        total_ms: completed.timings.total_started.elapsed().as_millis() as u64,
        transcription: completed.report.clone(),
    };
    if let Err(error) = history.record(draft) {
        tracing::warn!(%error, "could not record dictation history");
    }
}

fn join_worker(worker: Option<thread::JoinHandle<()>>, name: &str) {
    if let Some(worker) = worker
        && worker.join().is_err()
    {
        tracing::error!(worker = name, "worker panicked during shutdown");
    }
}

fn prioritize_transcription_thread() {
    crate::platform::app::prioritize_current_thread();
}

fn queue_error(error: TrySendError<impl Sized>) -> &'static str {
    match error {
        TrySendError::Full(_) => "dictation queue is full",
        TrySendError::Disconnected(_) => "dictation worker is unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    fn completed(job_id: u64, text: &str) -> OutputJob {
        completed_for(job_id, text, ContextSnapshot::default())
    }

    fn completed_for(job_id: u64, text: &str, context: ContextSnapshot) -> OutputJob {
        OutputJob::Completed {
            job_id: DictationJobId(job_id),
            control: Arc::new(JobControl::default()),
            result: Box::new(Ok(CompletedTranscript {
                options: PasteOptions::default(),
                text: text.into(),
                context,
                timings: JobTimings {
                    total_started: Instant::now(),
                    queue_ms: 0,
                    audio_ms: 1_000,
                    inference_ms: 0,
                },
                report: None,
            })),
            recovery: None,
        }
    }

    fn target(name: &str, instance: u64) -> ContextSnapshot {
        ContextSnapshot {
            application: Some(name.into()),
            target: Some(crate::context::ForegroundApplication::Test(instance)),
        }
    }

    #[test]
    fn shutdown_after_a_committed_copy_does_not_report_it_as_cancelled() {
        let state = Mutex::new(WorkerState::default());
        let mut last = None;
        let event = finish_output(
            completed(0, "copied text"),
            &mut |_, _, _, commit| {
                assert!(commit());
                state.lock().unwrap().shutting_down = true;
                Ok(PasteOutcome::CopiedToClipboard)
            },
            &mut last,
            None,
            &state,
        );
        assert!(matches!(
            event,
            WorkerEvent::ReadyToPaste {
                copied_to_clipboard: true,
                ..
            }
        ));
        assert_eq!(last.unwrap().completed.text, "copied text");
    }

    #[test]
    fn copied_fallback_stays_available_without_becoming_a_history_entry() {
        let directory = std::env::temp_dir().join(format!(
            "hex-copied-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let history = History::new(crate::history::HistoryStore::open(
            directory.join("history.json"),
            crate::history::HistoryRetention::Week,
            crate::history::now_ms(),
        ));
        let state = Mutex::new(WorkerState::default());
        let mut last = None;
        let event = finish_output(
            completed(0, "fallback text"),
            &mut |_, _, _, commit| {
                assert!(commit());
                Ok(PasteOutcome::CopiedToClipboard)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert!(matches!(
            event,
            WorkerEvent::ReadyToPaste {
                copied_to_clipboard: true,
                ..
            }
        ));
        assert!(history.search("").is_empty());
        assert_eq!(last.as_ref().unwrap().completed.text, "fallback text");
        assert!(!last.as_ref().unwrap().has_pasted);
        let event = finish_output(
            OutputJob::PasteLast {
                sequence: 1,
                target: target("Notes", 1),
            },
            &mut |text, _, _, commit| {
                assert_eq!(text, "fallback text");
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert!(matches!(event, WorkerEvent::Pasted { result: Ok(_) }));
        assert_eq!(history.search("").len(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn deferred_results_are_kept_and_history_records_only_the_first_explicit_paste() {
        let directory = std::env::temp_dir().join(format!(
            "hex-paste-history-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let history = History::new(crate::history::HistoryStore::open(
            directory.join("history.json"),
            crate::history::HistoryRetention::Week,
            crate::history::now_ms(),
        ));
        let original = target("Editor", 1);
        // Same display name is deliberately insufficient to authorize a paste.
        let chosen = target("Editor", 2);
        let current = RefCell::new(chosen.clone());
        let writes = RefCell::new(Vec::new());
        let mut paste =
            |text: &str, expected: &ContextSnapshot, _submit, commit: &dyn Fn() -> bool| {
                assert!(commit());
                if expected.target.is_none() || expected.target != current.borrow().target {
                    return Ok(PasteOutcome::Deferred);
                }
                writes.borrow_mut().push(text.to_owned());
                Ok(PasteOutcome::Pasted)
            };
        let state = Mutex::new(WorkerState::default());
        let mut last = None;
        let event = finish_output(
            completed_for(0, "kept text", original),
            &mut paste,
            &mut last,
            Some(&history),
            &state,
        );
        assert!(matches!(
            event,
            WorkerEvent::ReadyToPaste {
                job_id: Some(_),
                ..
            }
        ));
        assert!(writes.borrow().is_empty());
        assert!(history.search("").is_empty());
        assert_eq!(last.as_ref().unwrap().completed.text, "kept text");

        // A second focus change while Paste Last waits also keeps the text.
        *current.borrow_mut() = target("Notes", 3);
        let event = finish_output(
            OutputJob::PasteLast {
                sequence: 1,
                target: chosen,
            },
            &mut paste,
            &mut last,
            Some(&history),
            &state,
        );
        assert!(matches!(
            event,
            WorkerEvent::ReadyToPaste { job_id: None, .. }
        ));
        assert!(history.search("").is_empty());
        for sequence in [2, 3] {
            let event = finish_output(
                OutputJob::PasteLast {
                    sequence,
                    target: target("Notes", 3),
                },
                &mut paste,
                &mut last,
                Some(&history),
                &state,
            );
            assert!(matches!(event, WorkerEvent::Pasted { result: Ok(_) }));
        }
        assert_eq!(*writes.borrow(), ["kept text", "kept text"]);
        let entries = history.search("");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].application.as_deref(), Some("Notes"));
        assert_eq!(entries[0].audio_ms, 1_000);
        drop(history);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cancellation_or_shutdown_cannot_replace_last_with_a_deferred_result() {
        for shutdown in [false, true] {
            let state = Mutex::new(WorkerState::default());
            let mut last = None;
            finish_output(
                completed(0, "previous"),
                &mut |_, _, _submit, commit| {
                    assert!(commit());
                    Ok(PasteOutcome::Pasted)
                },
                &mut last,
                None,
                &state,
            );
            let job = completed(1, "cancelled text");
            let OutputJob::Completed { control, .. } = &job else {
                unreachable!()
            };
            let control = control.clone();
            let event = finish_output(
                job,
                &mut |_, _, _submit, commit| {
                    if shutdown {
                        state.lock().unwrap().shutting_down = true;
                    } else {
                        assert!(control.cancel());
                    }
                    assert!(!commit());
                    Ok(PasteOutcome::Deferred)
                },
                &mut last,
                None,
                &state,
            );
            assert!(matches!(event, WorkerEvent::Cancelled { .. }));
            assert_eq!(last.as_ref().unwrap().completed.text, "previous");
        }
    }

    #[test]
    fn a_deferred_job_releases_the_next_ordered_output() {
        let (pasted, pastes) = mpsc::channel();
        let mut count = 0;
        let worker = DictationWorker::start_with(
            Arc::default(),
            None,
            move |_, _, _, _, _| {
                count += 1;
                Ok(test_transcription(if count == 1 { "held" } else { "next" }))
            },
            move || {
                Box::new(move |prepare_only, text, _, _submit, commit| {
                    if prepare_only {
                        return Ok(PasteOutcome::Pasted);
                    }
                    assert!(commit());
                    if text == "held" {
                        return Ok(PasteOutcome::Deferred);
                    }
                    pasted.send(text.to_owned()).unwrap();
                    Ok(PasteOutcome::Pasted)
                })
            },
        );
        submit_test_clip(&worker);
        submit_test_clip(&worker);
        assert_eq!(pastes.recv_timeout(TEST_TIMEOUT).unwrap(), "next");
        let mut ready = false;
        let deadline = Instant::now() + TEST_TIMEOUT;
        while worker.pending_count() > 0 && Instant::now() < deadline {
            if matches!(worker.try_recv(), Some(WorkerEvent::ReadyToPaste { .. })) {
                ready = true;
            }
            thread::yield_now();
        }
        while let Some(event) = worker.try_recv() {
            ready |= matches!(event, WorkerEvent::ReadyToPaste { .. });
        }
        assert!(ready);
        assert_eq!(worker.pending_count(), 0);
    }

    #[test]
    fn outputs_release_in_submission_order() {
        let mut ordered = OrderedOutputs::default();
        assert!(ordered.push(completed(1, "second")).is_empty());
        let ready = ordered.push(completed(0, "first"));
        let sequences: Vec<u64> = ready.iter().map(OutputJob::sequence).collect();
        assert_eq!(sequences, [0, 1]);
        assert!(ordered.push(completed(0, "stale")).is_empty());
    }

    #[test]
    fn job_cancellation_closes_its_stream_and_output_commit_keeps_its_existing_contract() {
        let stream = Arc::new(AtomicBool::new(false));
        let control = JobControl::with_cancel_flag(stream.clone());
        assert!(control.cancel());
        assert!(stream.load(Ordering::Acquire));
        let stream = Arc::new(AtomicBool::new(false));
        let control = JobControl::with_cancel_flag(stream.clone());
        assert!(control.begin_output());
        assert!(!control.cancel());
        assert!(!stream.load(Ordering::Acquire));
    }

    #[test]
    fn cancellation_wins_only_before_output_begins() {
        let control = JobControl::default();
        assert!(control.cancel());
        assert!(!control.cancel(), "a second cancel is a no-op");
        assert!(!control.begin_output());

        let control = JobControl::default();
        assert!(control.begin_output());
        assert!(!control.cancel(), "started output cannot be cancelled");
    }

    #[test]
    fn completed_text_is_pasted_and_becomes_the_last_transcript() {
        let pasted = RefCell::new(Vec::new());
        let mut last = None;
        let state = Mutex::new(WorkerState::default());
        let event = finish_output(
            completed(0, "olá"),
            &mut |text, _, _submit, commit| {
                assert!(commit());
                pasted.borrow_mut().push(text.to_owned());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            None,
            &state,
        );
        assert!(
            matches!(event, WorkerEvent::Completed { result: Ok(ref text), .. } if text == "olá")
        );
        assert_eq!(*pasted.borrow(), ["olá"]);

        let event = finish_output(
            OutputJob::PasteLast {
                sequence: 1,
                target: ContextSnapshot::default(),
            },
            &mut |text, _, _submit, commit| {
                assert!(commit());
                pasted.borrow_mut().push(text.to_owned());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            None,
            &state,
        );
        assert!(matches!(event, WorkerEvent::Pasted { result: Ok(_) }));
        assert_eq!(*pasted.borrow(), ["olá", "olá"]);
    }

    #[test]
    fn submit_intent_belongs_to_one_output_and_is_not_replayed_by_paste_last() {
        let mut job = completed(0, "send this");
        if let OutputJob::Completed { result, .. } = &mut job {
            result.as_mut().as_mut().unwrap().options.submit_after_paste = Some(17);
        }
        let state = Mutex::new(WorkerState::default());
        let mut last = None;
        let intents = RefCell::new(Vec::new());
        let mut paste =
            |_: &str, _: &ContextSnapshot, options: PasteOptions, commit: &dyn Fn() -> bool| {
                assert!(commit());
                intents.borrow_mut().push(options.submit_after_paste);
                Ok(PasteOutcome::Deferred)
            };
        assert!(matches!(
            finish_output(job, &mut paste, &mut last, None, &state),
            WorkerEvent::ReadyToPaste { .. }
        ));
        finish_output(
            OutputJob::PasteLast {
                sequence: 1,
                target: ContextSnapshot::default(),
            },
            &mut paste,
            &mut last,
            None,
            &state,
        );
        assert_eq!(*intents.borrow(), [Some(17), None]);
    }

    #[test]
    fn cancelled_and_empty_results_never_paste() {
        let job = completed(0, "text");
        if let OutputJob::Completed { control, .. } = &job {
            control.cancel();
        }
        let mut last = None;
        let state = Mutex::new(WorkerState::default());
        let event = finish_output(
            job,
            &mut |_, _, _submit, _| panic!("no paste"),
            &mut last,
            None,
            &state,
        );
        assert!(matches!(event, WorkerEvent::Cancelled { .. }));

        let event = finish_output(
            completed(1, ""),
            &mut |_, _, _submit, _| panic!("no paste"),
            &mut last,
            None,
            &state,
        );
        assert!(
            matches!(event, WorkerEvent::Completed { result: Ok(ref text), .. } if text.is_empty())
        );
        assert!(last.is_none());
    }

    #[test]
    fn shutdown_suppresses_empty_and_failed_completion_feedback() {
        for fail in [false, true] {
            let mut job = completed(0, "");
            if fail && let OutputJob::Completed { result, .. } = &mut job {
                **result = Err("transcription failed".into());
            }
            let state = Mutex::new(WorkerState {
                shutting_down: true,
                ..WorkerState::default()
            });
            let mut last = None;
            let event = finish_output(
                job,
                &mut |_, _, _submit, _| panic!("no paste"),
                &mut last,
                None,
                &state,
            );
            assert!(matches!(event, WorkerEvent::Cancelled { .. }));
            assert!(last.is_none());
        }
    }

    #[test]
    fn post_processing_snapshot_reaches_history_and_paste_last_and_empty_output_never_pastes() {
        use crate::post_processing::Preferences;
        let formatted = Preferences {
            lowercase: true,
            remove_ellipses: true,
            remove_final_period: true,
            collapse_spaces: true,
            ..Preferences::default()
        };
        let (jobs, receiver) = mpsc::sync_channel(4);
        let (output, outputs) = mpsc::sync_channel(4);
        let (events, _) = mpsc::channel();
        let events = WorkerEvents {
            sender: events,
            wake: Arc::default(),
        };
        for (index, preferences) in [
            formatted,
            Preferences::default(),
            Preferences {
                remove_ellipses: true,
                ..Preferences::default()
            },
            Preferences {
                lowercase: true,
                remove_punctuation: true,
                ..Default::default()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let vocabulary = crate::vocabulary::Snapshot::new(crate::vocabulary::Vocabulary {
                terms: if index == 3 {
                    vec!["Nimbus-Files".into()]
                } else {
                    Vec::new()
                },
                ..Default::default()
            });
            let mut clip = DictationClip::from_samples(vec![0.1; 1_600]);
            if index == 3 {
                // Exercise the actual provider dispatcher on a completed live
                // result, then the same formatting/vocabulary/History path.
                let mut config = crate::openrouter::Config::default();
                config.transcription.models = vec!["deepgram::nova-3".into()];
                config.transcription.trim_silence = false;
                clip.live = Some(Box::new(crate::providers::streaming::PendingLive::fixture(
                    config,
                    vocabulary.clone(),
                    Ok(crate::providers::streaming::LiveResult {
                        text: "NIMBUSFILES".into(),
                        model: "deepgram::nova-3".into(),
                        keyword_count: 1,
                        latency_ms: 425,
                    }),
                    1_600,
                )));
            }
            jobs.send(TranscriptionJob {
                vocabulary,
                job_id: DictationJobId(index as u64),
                control: Arc::new(JobControl::default()),
                submitted_at: Instant::now(),
                clip,
                context: ContextSnapshot {
                    application: Some(index.to_string()),
                    ..Default::default()
                },
                options: PasteOptions {
                    post_processing: preferences,
                    preserve_name_case: false,
                    submit_after_paste: Some(17),
                },
            })
            .unwrap();
        }
        drop(jobs);
        let directory = std::env::temp_dir().join(format!(
            "hex-post-history-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();
        let state = Mutex::new(WorkerState::default());
        run_transcription_worker(
            receiver,
            &output,
            &events,
            &state,
            |samples, context, vocabulary, live, preferences| {
                recovery.transcribe_original(
                    samples,
                    context.application.as_deref(),
                    preferences,
                    |samples| {
                        if live.is_some() {
                            assert_eq!(vocabulary.settings().terms, ["Nimbus-Files"]);
                            return crate::providers::batch::transcribe(samples, vocabulary, live);
                        }
                        let mut result =
                            test_transcription(if context.application.as_deref() == Some("2") {
                                "..."
                            } else {
                                "Olá...  JOÃO."
                            });
                        result
                            .report
                            .get_or_insert_with(StepReport::default)
                            .executions
                            .push(crate::openrouter::report::ExecutionReport {
                                provider: "openrouter".into(),
                                model: "fixture/model".into(),
                                cost_usd: Some(0.000_123),
                                outcome: "success".into(),
                                ..Default::default()
                            });
                        Ok(result)
                    },
                )
            },
        );
        let history = History::new(crate::history::HistoryStore::open(
            directory.join("history.json"),
            crate::history::HistoryRetention::Week,
            crate::history::now_ms(),
        ));
        let mut last = None;
        finish_output(
            outputs.recv().unwrap(),
            &mut |text, _, options, commit| {
                assert_eq!(text, "olá joão");
                assert_eq!(options.post_processing, formatted);
                assert_eq!(options.submit_after_paste, Some(17));
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert_eq!(history.search("")[0].text, "olá joão");
        finish_output(
            OutputJob::PasteLast {
                sequence: 3,
                target: ContextSnapshot::default(),
            },
            &mut |text, _, options, commit| {
                assert_eq!(text, "olá joão");
                assert_eq!(options.post_processing, formatted);
                assert_eq!(options.submit_after_paste, None);
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert_eq!(history.search("").len(), 1);
        assert_eq!(
            history.search("")[0]
                .transcription
                .as_ref()
                .unwrap()
                .cost_summary(),
            "$0.000123 USD",
            "post-processing and Paste Last retain the original request cost once"
        );
        let OutputJob::Completed { result, .. } = outputs.recv().unwrap() else {
            panic!("completed")
        };
        assert_eq!(result.unwrap().text, "Olá...  JOÃO.");
        let event = finish_output(
            outputs.recv().unwrap(),
            &mut |_, _, _, _| panic!("empty formatting must not paste or send Enter"),
            &mut last,
            Some(&history),
            &state,
        );
        assert!(
            matches!(event, WorkerEvent::Completed { result: Err(error), .. } if error.contains("Post-processing removed all text"))
        );
        let entries = recovery.entries("");
        assert_eq!(
            entries.len(),
            1,
            "only the unusable formatted result remains recoverable"
        );
        let entry = &entries[0];
        assert_eq!(entry.application.as_deref(), Some("2"));
        assert_eq!(
            entry.status,
            crate::recording_recovery::RecoveryStatus::Failed
        );
        assert!(
            directory
                .join("recovery")
                .join(format!("{}.wav", entry.id))
                .exists()
        );
        assert_eq!(history.search("").len(), 1);
        finish_output(
            outputs.recv().unwrap(),
            &mut |text, _, options, commit| {
                assert_eq!(text, "Nimbus-Files");
                assert!(options.preserve_name_case);
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        finish_output(
            OutputJob::PasteLast {
                sequence: 4,
                target: ContextSnapshot::default(),
            },
            &mut |text, _, options, commit| {
                assert_eq!(text, "Nimbus-Files");
                assert!(options.preserve_name_case);
                assert_eq!(options.submit_after_paste, None);
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        let entries = history.search("Nimbus");
        assert_eq!(entries.len(), 1);
        let report = entries[0].transcription.as_ref().unwrap();
        assert_eq!(report.model.as_deref(), Some("deepgram::nova-3"));
        assert_eq!(report.latency_ms, 425);
        assert_eq!(report.executions.len(), 1);
        assert_eq!(report.executions[0].provider, "deepgram");
        assert!(report.executions[0].streaming);
        assert_eq!(report.executions[0].keyword_count, 1);
        assert_eq!(report.executions[0].cost_usd, None);
        // Deepgram reports no cost, so the successful request is estimated.
        assert!(
            report.executions[0]
                .estimated_cost_usd
                .is_some_and(|cost| cost > 0.0)
        );
        assert!(report.cost_summary().ends_with("(estimated)"));
        let reloaded =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();
        assert_eq!(reloaded.entries("").len(), 1);
        assert_eq!(reloaded.entries("")[0].id, entry.id);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unpasted_output_stays_recovered_in_history_until_paste_last_delivers_it() {
        let directory = std::env::temp_dir().join(format!(
            "hex-unpasted-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();
        let history = History::new(crate::history::HistoryStore::open(
            directory.join("history.json"),
            crate::history::HistoryRetention::Week,
            crate::history::now_ms(),
        ));
        let state = Mutex::new(WorkerState::default());
        let job = |text: &str| {
            let report = StepReport {
                model: Some("google::gemini-3.5-transcribe-live".into()),
                executions: vec![crate::openrouter::report::ExecutionReport {
                    provider: "google".into(),
                    model: "gemini-3.5-transcribe-live".into(),
                    streaming: true,
                    keyword_count: 0,
                    outcome: "success".into(),
                    error: None,
                    cost_usd: None,
                    estimated_cost_usd: None,
                    upload: None,
                }],
                ..StepReport::default()
            };
            let (result, pending) = recovery.transcribe_original_cancellable(
                &[0.1; 1_600],
                Some("Notes"),
                crate::post_processing::Preferences::default(),
                None,
                |_| {
                    Ok(crate::openrouter::transcribe::Transcription {
                        text: text.into(),
                        report: Some(report.clone()),
                    })
                },
            );
            assert!(pending.is_some());
            let mut job = completed(0, &result.unwrap().text);
            if let OutputJob::Completed {
                result, recovery, ..
            } = &mut job
            {
                if let Ok(completed) = result.as_mut() {
                    completed.report = Some(report);
                }
                *recovery = pending.map(Box::new);
            }
            job
        };
        let wavs = || {
            std::fs::read_dir(directory.join("recovery"))
                .unwrap()
                .filter(|item| {
                    item.as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "wav")
                })
                .count()
        };

        // Pasted: resolved, nothing left in recovery.
        let mut last = None;
        finish_output(
            job("pasted"),
            &mut |_, _, _, commit| {
                assert!(commit());
                Ok(PasteOutcome::Pasted)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert!(recovery.entries("").is_empty());
        assert_eq!(history.search("").len(), 1);

        // Cancelled while pasting: resolved, never kept.
        let cancelled = job("cancelled");
        let OutputJob::Completed { control, .. } = &cancelled else {
            unreachable!()
        };
        let control = control.clone();
        finish_output(
            cancelled,
            &mut |_, _, _, commit| {
                assert!(control.cancel());
                assert!(!commit());
                Ok(PasteOutcome::Deferred)
            },
            &mut last,
            Some(&history),
            &state,
        );
        assert!(recovery.entries("").is_empty());

        // Copied, deferred or failed paste: kept as recovered text, audio dropped.
        for outcome in ["copied", "deferred", "failed"] {
            let mut last = None;
            let event = finish_output(
                job(outcome),
                &mut |_, _, _, commit| {
                    assert!(commit());
                    match outcome {
                        "copied" => Ok(PasteOutcome::CopiedToClipboard),
                        "deferred" => Ok(PasteOutcome::Deferred),
                        _ => Err(color_eyre::eyre::eyre!("paste failed")),
                    }
                },
                &mut last,
                Some(&history),
                &state,
            );
            assert!(!matches!(event, WorkerEvent::Cancelled { .. }));
            let entries = recovery.entries("");
            assert_eq!(entries.len(), 1, "{outcome}");
            assert_eq!(
                entries[0].status,
                crate::recording_recovery::RecoveryStatus::Recovered
            );
            assert_eq!(entries[0].text.as_deref(), Some(outcome));
            assert_eq!(
                entries[0].row_model_label().as_deref(),
                Some("gemini-3.5-transcribe-live")
            );
            assert_eq!(
                entries[0].detail_model_label().as_deref(),
                Some("Gemini 3.5 Transcribe Live")
            );
            assert!(!entries[0].busy);
            assert_eq!(wavs(), 0, "recovered text replaces the audio");
            let reloaded =
                crate::recording_recovery::RecordingRecovery::open(directory.join("recovery"))
                    .unwrap();
            assert_eq!(reloaded.entries("")[0].text.as_deref(), Some(outcome));
            assert_eq!(
                reloaded.entries("")[0].row_model_label().as_deref(),
                Some("gemini-3.5-transcribe-live")
            );
            assert_eq!(
                history.search("").len(),
                1,
                "History records pasted text only"
            );

            // Paste Last delivers it: History records it once, recovery drops it.
            finish_output(
                OutputJob::PasteLast {
                    sequence: 1,
                    target: ContextSnapshot::default(),
                },
                &mut |text, _, _, commit| {
                    assert_eq!(text, outcome);
                    assert!(commit());
                    Ok(PasteOutcome::Pasted)
                },
                &mut last,
                Some(&history),
                &state,
            );
            assert!(recovery.entries("").is_empty());
            assert_eq!(history.search("")[0].text, outcome);
            history.delete(history.search("")[0].id).unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn transcription_errors_reach_the_output_in_order() {
        let (jobs, receiver) = mpsc::sync_channel(4);
        let (output, outputs) = mpsc::sync_channel(4);
        let (events, _events) = mpsc::channel();
        let events = WorkerEvents {
            sender: events,
            wake: Arc::default(),
        };
        let control = Arc::new(JobControl::default());
        jobs.send(TranscriptionJob {
            vocabulary: crate::vocabulary::Snapshot::default(),
            options: PasteOptions::default(),
            job_id: DictationJobId(0),
            control,
            submitted_at: Instant::now(),
            clip: DictationClip::from_samples(vec![0.1; 1_600]),
            context: ContextSnapshot {
                application: Some("Notes".into()),
                ..Default::default()
            },
        })
        .unwrap();
        drop(jobs);
        run_transcription_worker(
            receiver,
            &output,
            &events,
            &Mutex::new(WorkerState::default()),
            |_, context, _, _, _| {
                assert_eq!(context.application.as_deref(), Some("Notes"));
                Err(color_eyre::eyre::eyre!("offline"))
            },
        );
        match outputs.recv().unwrap() {
            OutputJob::Completed { result, .. } => match *result {
                Err(error) => assert_eq!(error, "offline"),
                Ok(_) => panic!("error expected"),
            },
            _ => panic!("completed job expected"),
        }
    }

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn test_transcription(text: &str) -> crate::openrouter::transcribe::Transcription {
        crate::openrouter::transcribe::Transcription {
            text: text.into(),
            report: None,
        }
    }

    fn submit_test_clip(worker: &DictationWorker) {
        worker
            .transcribe(
                DictationClip::from_samples(vec![0.1; 1_600]),
                ContextSnapshot::default(),
                None,
            )
            .unwrap();
    }

    fn wait_for_shutdown(state: &Mutex<WorkerState>) {
        let deadline = Instant::now() + TEST_TIMEOUT;
        while !is_shutting_down(state) {
            assert!(Instant::now() < deadline, "shutdown did not begin");
            thread::yield_now();
        }
    }

    #[test]
    fn drop_does_not_wait_for_network_or_paste_queued_work() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let (started, network_started) = mpsc::channel();
        let (release, network_release) = mpsc::channel();
        let (network_alive, network_stopped) = mpsc::channel::<()>();
        let (pasted, pastes) = mpsc::channel();
        let worker = DictationWorker::start_with(
            Arc::default(),
            None,
            {
                let calls = calls.clone();
                move |_, _, _, _, _| {
                    let _alive = &network_alive;
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Ok(test_transcription("previous"));
                    }
                    started.send(()).unwrap();
                    network_release.recv_timeout(TEST_TIMEOUT).unwrap();
                    Ok(test_transcription("must not paste"))
                }
            },
            move || {
                Box::new(move |prepare_only, text, _, _submit, commit| {
                    if !prepare_only {
                        assert!(commit());
                        pasted.send(text.to_owned()).unwrap();
                    }
                    Ok(PasteOutcome::Pasted)
                })
            },
        );
        submit_test_clip(&worker);
        assert_eq!(pastes.recv_timeout(TEST_TIMEOUT).unwrap(), "previous");
        submit_test_clip(&worker);
        network_started.recv_timeout(TEST_TIMEOUT).unwrap();
        submit_test_clip(&worker);
        worker.paste_last(ContextSnapshot::default()).unwrap();

        let (dropped, drop_finished) = mpsc::channel();
        let drop_worker = thread::spawn(move || {
            drop(worker);
            dropped.send(()).unwrap();
        });
        let shutdown_result = drop_finished.recv_timeout(Duration::from_secs(2));
        // Release even if shutdown regressed, so a failed test leaves no blocked worker.
        release.send(()).unwrap();
        drop_worker.join().unwrap();
        assert!(
            shutdown_result.is_ok(),
            "shutdown waited for the remote request"
        );
        assert_eq!(
            network_stopped.recv_timeout(TEST_TIMEOUT),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "queued clip was transcribed"
        );
        assert_eq!(pastes.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn shutdown_rejects_prepared_paste_last_but_finishes_committed_output() {
        for committed_before_shutdown in [false, true] {
            let (prepared, paste_prepared) = mpsc::channel();
            let (release, paste_release) = mpsc::channel();
            let (pasted, pastes) = mpsc::channel();
            let worker = DictationWorker::start_with(
                Arc::default(),
                None,
                |_, _, _, _, _| Ok(test_transcription("previous")),
                move || {
                    let mut first = true;
                    Box::new(move |prepare_only, text, _, _submit, commit| {
                        if prepare_only {
                            return Ok(PasteOutcome::Pasted);
                        }
                        let accepted = if first {
                            first = false;
                            commit()
                        } else {
                            let committed = committed_before_shutdown && commit();
                            prepared.send(()).unwrap();
                            paste_release.recv_timeout(TEST_TIMEOUT).unwrap();
                            committed || commit()
                        };
                        if !accepted {
                            return Err(color_eyre::eyre::eyre!("paste cancelled"));
                        }
                        pasted.send(text.to_owned()).unwrap();
                        Ok(PasteOutcome::Pasted)
                    })
                },
            );
            submit_test_clip(&worker);
            assert_eq!(pastes.recv_timeout(TEST_TIMEOUT).unwrap(), "previous");
            worker.paste_last(ContextSnapshot::default()).unwrap();
            paste_prepared.recv_timeout(TEST_TIMEOUT).unwrap();

            let state = worker.state.clone();
            let (dropped, drop_finished) = mpsc::channel();
            let drop_worker = thread::spawn(move || {
                drop(worker);
                dropped.send(()).unwrap();
            });
            wait_for_shutdown(&state);
            assert_eq!(drop_finished.try_recv(), Err(mpsc::TryRecvError::Empty));
            release.send(()).unwrap();
            drop_finished.recv_timeout(TEST_TIMEOUT).unwrap();
            drop_worker.join().unwrap();

            let remaining: Vec<_> = pastes.try_iter().collect();
            if committed_before_shutdown {
                assert_eq!(remaining, ["previous"]);
            } else {
                assert!(remaining.is_empty(), "Paste Last committed after shutdown");
            }
            assert_eq!(pastes.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        }
    }

    #[test]
    fn cancel_current_for_recovery_stops_active_job_keeps_audio_and_unblocks_queue() {
        let directory = std::env::temp_dir().join(format!(
            "hex-stop-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();
        let history = History::new(crate::history::HistoryStore::open(
            directory.join("history.json"),
            crate::history::HistoryRetention::Week,
            crate::history::now_ms(),
        ));
        let (first_started_tx, first_started_rx) = mpsc::channel();
        let (pasted_tx, pasted_rx) = mpsc::channel();
        let worker_recovery = recovery.clone();
        let worker = DictationWorker::start_with_recovery(
            Arc::default(),
            Some(history.clone()),
            Some(worker_recovery.clone()),
            move |samples, context, _, _, preferences, control| {
                let cancel_flag = control.cancel_flag.clone();
                let first_started_tx = first_started_tx.clone();
                worker_recovery.transcribe_original_with_cancel(
                    samples,
                    context.application.as_deref(),
                    preferences,
                    || control.recovery_cancel(),
                    |_| {
                        if context.application.as_deref() == Some("SlowApp") {
                            let _ = first_started_tx.send(());
                            let deadline = Instant::now() + TEST_TIMEOUT;
                            while !cancel_flag.load(Ordering::Acquire) {
                                assert!(Instant::now() < deadline, "cancel flag never set");
                                thread::sleep(Duration::from_millis(5));
                            }
                            return Err(color_eyre::eyre::eyre!("Transcription was cancelled."));
                        }
                        Ok(test_transcription("second job text"))
                    },
                )
            },
            move || {
                Box::new(move |prepare_only, text, _, _, commit| {
                    if !prepare_only {
                        assert!(commit());
                        pasted_tx.send(text.to_owned()).unwrap();
                    }
                    Ok(PasteOutcome::Pasted)
                })
            },
        );
        let first_id = worker
            .transcribe(
                DictationClip::from_samples(vec![0.1; 1_600]),
                ContextSnapshot {
                    application: Some("SlowApp".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        first_started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        let _second_id = worker
            .transcribe(
                DictationClip::from_samples(vec![0.2; 1_600]),
                ContextSnapshot {
                    application: Some("FastApp".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        assert_eq!(worker.cancel_current_for_recovery(), Some(first_id));
        assert_eq!(
            pasted_rx.recv_timeout(TEST_TIMEOUT).unwrap(),
            "second job text"
        );

        let deadline = Instant::now() + TEST_TIMEOUT;
        while worker.is_busy() {
            while worker.try_recv().is_some() {}
            assert!(Instant::now() < deadline, "worker did not settle");
            thread::sleep(Duration::from_millis(10));
        }

        // First job is kept in Recording Recovery ready to retry, never pasted.
        let recovered = recovery.entries("");
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered[0].status,
            crate::recording_recovery::RecoveryStatus::Pending
        );
        assert!(!recovered[0].busy);
        assert_eq!(recovered[0].application.as_deref(), Some("SlowApp"));
        // Only the second job entered normal pasted History.
        let history_entries = history.search("");
        assert_eq!(history_entries.len(), 1);
        assert_eq!(history_entries[0].text, "second job text");

        drop(worker);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cancel_for_recovery_preserves_audio_if_transcription_already_returned() {
        let directory = std::env::temp_dir().join(format!(
            "hex-stop-late-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();

        // Case 1: OutputJob::Completed cancelled for recovery inside finish_output.
        let (result, pending) = recovery.transcribe_original_with_cancel(
            &[0.1; 1_600],
            Some("Editor"),
            crate::post_processing::Preferences::default(),
            || crate::recording_recovery::RecoveryCancel::None,
            |_| Ok(test_transcription("finished just before stop")),
        );
        let control = Arc::new(JobControl::default());
        assert!(control.cancel_for_recovery());
        let state = Mutex::new(WorkerState::default());
        let mut last = None;
        let event = finish_output(
            OutputJob::Completed {
                job_id: DictationJobId(0),
                control,
                result: Box::new(Ok(CompletedTranscript {
                    options: PasteOptions::default(),
                    text: result.unwrap().text,
                    context: ContextSnapshot::default(),
                    timings: JobTimings {
                        total_started: Instant::now(),
                        queue_ms: 0,
                        audio_ms: 100,
                        inference_ms: 10,
                    },
                    report: None,
                })),
                recovery: pending.map(Box::new),
            },
            &mut |_, _, _, _| panic!("stopped job must not paste"),
            &mut last,
            None,
            &state,
        );
        assert!(matches!(event, WorkerEvent::Cancelled { .. }));
        assert!(last.is_none());

        // Case 2: Late OutputJob::Completed dropped by OrderedOutputs after
        // OutputJob::Cancelled already advanced next_sequence.
        let (result2, pending2) = recovery.transcribe_original_with_cancel(
            &[0.2; 1_600],
            Some("Terminal"),
            crate::post_processing::Preferences::default(),
            || crate::recording_recovery::RecoveryCancel::None,
            |_| Ok(test_transcription("late completed")),
        );
        let control2 = Arc::new(JobControl::default());
        assert!(control2.cancel_for_recovery());
        let mut ordered = OrderedOutputs::default();
        assert_eq!(
            ordered
                .push(OutputJob::Cancelled {
                    job_id: DictationJobId(0)
                })
                .len(),
            1
        );
        assert!(
            ordered
                .push(OutputJob::Completed {
                    job_id: DictationJobId(0),
                    control: control2,
                    result: Box::new(Ok(CompletedTranscript {
                        options: PasteOptions::default(),
                        text: result2.unwrap().text,
                        context: ContextSnapshot::default(),
                        timings: JobTimings {
                            total_started: Instant::now(),
                            queue_ms: 0,
                            audio_ms: 100,
                            inference_ms: 10,
                        },
                        report: None,
                    })),
                    recovery: pending2.map(Box::new),
                })
                .is_empty()
        );

        let entries = recovery.entries("");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| {
            entry.status == crate::recording_recovery::RecoveryStatus::Pending && !entry.busy
        }));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn output_worker_exit_preserves_waiting_completed_jobs_for_recovery() {
        let directory = std::env::temp_dir().join(format!(
            "hex-output-waiting-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();

        let completed_job = |sequence: u64, text: &str, control: Arc<JobControl>| {
            let (result, pending) = recovery.transcribe_original_with_cancel(
                &[0.1; 1_600],
                Some("Editor"),
                crate::post_processing::Preferences::default(),
                || crate::recording_recovery::RecoveryCancel::None,
                |_| Ok(test_transcription(text)),
            );
            OutputJob::Completed {
                job_id: DictationJobId(sequence),
                control,
                result: Box::new(Ok(CompletedTranscript {
                    options: PasteOptions::default(),
                    text: result.unwrap().text,
                    context: ContextSnapshot::default(),
                    timings: JobTimings {
                        total_started: Instant::now(),
                        queue_ms: 0,
                        audio_ms: 100,
                        inference_ms: 10,
                    },
                    report: None,
                })),
                recovery: pending.map(Box::new),
            }
        };

        // Both jobs wait behind sequence 0, which never arrives: job 1 was
        // closed by shutdown (its transcript must stay recoverable), job 2
        // was discarded by the user (its audio must resolve away).
        let shutdown_control = Arc::new(JobControl::default());
        shutdown_control.cancel_for_shutdown();
        let discarded_control = Arc::new(JobControl::default());
        assert!(discarded_control.cancel());

        let (jobs, receiver) = mpsc::sync_channel(4);
        jobs.send(completed_job(1, "kept at shutdown", shutdown_control))
            .unwrap();
        jobs.send(completed_job(2, "discarded by user", discarded_control))
            .unwrap();
        drop(jobs);

        let (event_sender, _event_receiver) = mpsc::channel();
        let events = WorkerEvents {
            sender: event_sender,
            wake: Arc::default(),
        };
        let state = Mutex::new(WorkerState::default());
        run_output_worker(
            receiver,
            &mut |_, _, _, _, _| panic!("waiting jobs must not paste"),
            None,
            &state,
            &events,
        );

        let entries = recovery.entries("");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].status,
            crate::recording_recovery::RecoveryStatus::Recovered
        );
        assert_eq!(entries[0].text.as_deref(), Some("kept at shutdown"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_clip_rejected_by_a_full_transcription_queue_is_kept_for_retry() {
        let directory = std::env::temp_dir().join(format!(
            "hex-queue-full-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let recovery =
            crate::recording_recovery::RecordingRecovery::open(directory.join("recovery")).unwrap();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let worker = DictationWorker::start_with_recovery(
            Arc::default(),
            None,
            Some(recovery.clone()),
            move |_, _, _, _, _, _| {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv_timeout(TEST_TIMEOUT);
                (Ok(test_transcription("done")), None)
            },
            move || Box::new(move |_, _, _, _, _| Ok(PasteOutcome::Pasted)),
        );
        let clip = |app: &str| {
            (
                DictationClip::from_samples(vec![0.1; 1_600]),
                ContextSnapshot {
                    application: Some(app.into()),
                    ..Default::default()
                },
            )
        };
        // One in-flight job (blocked in the closure) plus a full queue.
        let (first, first_context) = clip("FirstApp");
        worker.transcribe(first, first_context, None).unwrap();
        started_rx.recv_timeout(TEST_TIMEOUT).unwrap();
        for index in 0..TRANSCRIPTION_QUEUE_CAPACITY {
            let (queued, queued_context) = clip(&format!("QueuedApp{index}"));
            worker.transcribe(queued, queued_context, None).unwrap();
        }
        let (overflow, overflow_context) = clip("OverflowApp");
        assert!(worker.transcribe(overflow, overflow_context, None).is_err());

        let entries = recovery.entries("OverflowApp");
        assert_eq!(entries.len(), 1, "rejected clip must be recoverable");
        assert_eq!(
            entries[0].status,
            crate::recording_recovery::RecoveryStatus::Failed
        );

        for _ in 0..=TRANSCRIPTION_QUEUE_CAPACITY {
            let _ = release_tx.send(());
        }
        drop(worker);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
