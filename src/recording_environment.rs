use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use crate::app_settings::{self, RecordingAudioBehavior};
use crate::platform::recording_environment::{
    OutputVolume, PausedMedia, PreventSleep, pause_media, resume_media,
};
use crate::volume_fade::{FADE_TICK, VolumeFade};

struct RecordingEnvironment {
    sleep: Option<PreventSleep>,
    audio: AudioBehaviorGuard,
    behavior: RecordingAudioBehavior,
    lower_volume_percent: u8,
}

impl RecordingEnvironment {
    pub fn start() -> Self {
        let behavior = app_settings::recording_audio_behavior();
        let lower_volume_percent = app_settings::lower_volume_percent();
        Self {
            sleep: prevent_sleep(),
            audio: AudioBehaviorGuard::start(behavior, lower_volume_percent),
            behavior,
            lower_volume_percent,
        }
    }
}

trait EnvironmentState {
    fn set_active(&mut self, _active: bool, _now: Instant) {}
    fn tick(&mut self, _now: Instant) {}
    fn needs_tick(&self) -> bool {
        false
    }
    fn restoring(&self) -> bool {
        false
    }
    fn can_reactivate(&mut self) -> bool {
        true
    }
}

impl EnvironmentState for RecordingEnvironment {
    fn set_active(&mut self, active: bool, now: Instant) {
        if active && self.sleep.is_none() {
            self.sleep = prevent_sleep();
        }
        if !active {
            self.sleep = None;
        }
        self.audio.set_active(active, now);
    }
    fn tick(&mut self, now: Instant) {
        if let AudioBehaviorGuard::Faded(fade) = &mut self.audio {
            fade.tick(now);
        }
    }
    fn needs_tick(&self) -> bool {
        matches!(&self.audio, AudioBehaviorGuard::Faded(fade) if fade.is_animating())
    }
    fn restoring(&self) -> bool {
        matches!(&self.audio, AudioBehaviorGuard::Faded(fade) if fade.is_restoring())
    }
    fn can_reactivate(&mut self) -> bool {
        self.behavior == app_settings::recording_audio_behavior()
            && (self.behavior != RecordingAudioBehavior::LowerVolume
                || self.lower_volume_percent == app_settings::lower_volume_percent())
            && match &mut self.audio {
                AudioBehaviorGuard::Faded(fade) => fade.can_reactivate(),
                _ => true,
            }
    }
}

#[cfg(test)]
impl EnvironmentState for () {}

enum EnvironmentCommand {
    Start,
    Stop,
    #[cfg(test)]
    Barrier(SyncSender<()>),
}

const ENVIRONMENT_QUEUE_CAPACITY: usize = 32;

#[derive(Clone)]
pub struct RecordingEnvironmentController {
    // Senders drop before the last worker owner joins, closing its receiver.
    commands: SyncSender<EnvironmentCommand>,
    worker: Arc<EnvironmentWorker>,
}

struct EnvironmentWorker(Option<thread::JoinHandle<()>>);
impl Drop for EnvironmentWorker {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            // Volume restoration normally finishes as soon as the channel closes.
            // A stalled media-player Apple event must not trap application shutdown.
            let deadline = Instant::now() + Duration::from_millis(250);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() && worker.join().is_err() {
                tracing::error!("recording environment worker panicked");
            }
        }
    }
}

impl RecordingEnvironmentController {
    pub fn start() -> Self {
        Self::with_environment(RecordingEnvironment::start)
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::with_environment(|| ())
    }

    fn with_environment<E: EnvironmentState>(start: impl Fn() -> E + Send + 'static) -> Self {
        let (commands, receiver) = mpsc::sync_channel(ENVIRONMENT_QUEUE_CAPACITY);
        let worker = thread::spawn(move || {
            let mut sessions = 0_u32;
            let mut environment: Option<E> = None;
            loop {
                let command = if environment
                    .as_ref()
                    .is_some_and(EnvironmentState::needs_tick)
                {
                    receiver.recv_timeout(FADE_TICK)
                } else {
                    receiver
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                let now = Instant::now();
                match command {
                    Ok(EnvironmentCommand::Start) => {
                        sessions = sessions.saturating_add(1);
                        if sessions == 1 {
                            if environment
                                .as_mut()
                                .is_some_and(|value| !value.can_reactivate())
                            {
                                environment = None;
                            }
                            if let Some(value) = &mut environment {
                                value.set_active(true, now);
                            } else {
                                environment = Some(start());
                            }
                        }
                    }
                    Ok(EnvironmentCommand::Stop) => {
                        sessions = sessions.saturating_sub(1);
                        if sessions == 0
                            && let Some(value) = &mut environment
                        {
                            value.set_active(false, now);
                        }
                    }
                    #[cfg(test)]
                    Ok(EnvironmentCommand::Barrier(reply)) => {
                        let _ = reply.send(());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if let Some(value) = &mut environment {
                    value.tick(now);
                    if sessions == 0 && !value.restoring() {
                        environment = None;
                    }
                }
            }
        });
        Self {
            commands,
            worker: Arc::new(EnvironmentWorker(Some(worker))),
        }
    }

    pub fn begin(&self) -> RecordingEnvironmentSession {
        if let Err(error) = self.commands.try_send(EnvironmentCommand::Start) {
            tracing::warn!(%error, "could not enqueue recording environment start");
        }
        RecordingEnvironmentSession {
            commands: self.commands.clone(),
            _worker: self.worker.clone(),
        }
    }
}

pub struct RecordingEnvironmentSession {
    commands: SyncSender<EnvironmentCommand>,
    _worker: Arc<EnvironmentWorker>,
}

impl Drop for RecordingEnvironmentSession {
    fn drop(&mut self) {
        if let Err(error) = self.commands.try_send(EnvironmentCommand::Stop) {
            tracing::warn!(%error, "could not enqueue recording environment stop");
        }
    }
}

pub fn prevent_sleep() -> Option<PreventSleep> {
    match PreventSleep::start() {
        Ok(prevention) => Some(prevention),
        Err(error) => {
            tracing::warn!(%error, "could not prevent idle system sleep");
            None
        }
    }
}

enum AudioBehaviorGuard {
    Faded(VolumeFade<OutputVolume>),
    Paused { players: PausedMedia },
    None,
}

impl AudioBehaviorGuard {
    fn start(behavior: RecordingAudioBehavior, lower_volume_percent: u8) -> Self {
        match behavior {
            RecordingAudioBehavior::Mute => OutputVolume::default_output()
                .and_then(|device| VolumeFade::new(device, Instant::now()))
                .map_or(Self::None, Self::Faded),
            RecordingAudioBehavior::LowerVolume => OutputVolume::default_output()
                .and_then(|device| {
                    VolumeFade::with_remaining_volume(
                        device,
                        f32::from(lower_volume_percent.min(100)) / 100.0,
                        Instant::now(),
                    )
                })
                .map_or(Self::None, Self::Faded),
            RecordingAudioBehavior::PauseMedia => {
                let players = pause_media();
                if players.is_empty() {
                    Self::None
                } else {
                    tracing::info!(?players, "paused media for dictation");
                    Self::Paused { players }
                }
            }
            RecordingAudioBehavior::DoNothing => Self::None,
        }
    }

    fn set_active(&mut self, active: bool, now: Instant) {
        match self {
            Self::Faded(fade) => fade.set_active(active, now),
            Self::Paused { players } if !active => {
                resume_media(players);
                players.clear();
            }
            _ => {}
        }
    }
}

impl Drop for AudioBehaviorGuard {
    fn drop(&mut self) {
        match self {
            Self::Paused { players } => resume_media(players),
            Self::Faded(_) | Self::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};

    #[derive(Debug, PartialEq)]
    enum Event {
        Started,
        Restored,
    }

    struct ObservedEnvironment(Sender<Event>);

    impl EnvironmentState for ObservedEnvironment {}

    impl Drop for ObservedEnvironment {
        fn drop(&mut self) {
            let _ = self.0.send(Event::Restored);
        }
    }

    fn observed_controller() -> (RecordingEnvironmentController, Receiver<Event>) {
        let (events, receiver) = mpsc::channel();
        let controller = RecordingEnvironmentController::with_environment(move || {
            let _ = events.send(Event::Started);
            ObservedEnvironment(events.clone())
        });
        (controller, receiver)
    }

    fn assert_events(
        commands: &SyncSender<EnvironmentCommand>,
        events: &Receiver<Event>,
        expected: &[Event],
    ) {
        let (reply, response) = mpsc::sync_channel(1);
        commands.send(EnvironmentCommand::Barrier(reply)).unwrap();
        response.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(events.try_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn sessions_are_harmless_after_the_environment_worker_disconnects() {
        let (commands, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let controller = RecordingEnvironmentController {
            commands,
            worker: Arc::new(EnvironmentWorker(None)),
        };
        drop(controller.begin());
    }

    #[test]
    fn overlapping_sessions_restore_only_after_the_last_session() {
        let (controller, events) = observed_controller();
        assert_events(&controller.commands, &events, &[]);

        let first = controller.begin();
        let second = controller.begin();
        assert_events(&controller.commands, &events, &[Event::Started]);

        drop(first);
        assert_events(&controller.commands, &events, &[]);

        let third = controller.begin();
        drop(second);
        assert_events(&controller.commands, &events, &[]);

        drop(third);
        assert_events(&controller.commands, &events, &[Event::Restored]);
    }

    #[test]
    fn a_new_session_reacquires_the_environment_after_restoration() {
        let (controller, events) = observed_controller();
        for _ in 0..2 {
            let session = controller.begin();
            assert_events(&controller.commands, &events, &[Event::Started]);
            drop(session);
            assert_events(&controller.commands, &events, &[Event::Restored]);
        }
    }

    #[test]
    fn quick_restart_reuses_a_fade_only_while_it_owns_the_output() {
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Debug, PartialEq)]
        enum Transition {
            Started,
            Active(bool),
            Dropped,
        }
        struct FadingEnvironment {
            events: Sender<Transition>,
            owned: Arc<AtomicBool>,
            restoring: bool,
        }
        impl EnvironmentState for FadingEnvironment {
            fn set_active(&mut self, active: bool, _: Instant) {
                self.restoring = !active;
                self.events.send(Transition::Active(active)).unwrap();
            }
            fn restoring(&self) -> bool {
                self.restoring
            }
            fn can_reactivate(&mut self) -> bool {
                self.owned.load(Ordering::SeqCst)
            }
        }
        impl Drop for FadingEnvironment {
            fn drop(&mut self) {
                self.events.send(Transition::Dropped).unwrap();
            }
        }

        let (events, observed) = mpsc::channel();
        let owned = Arc::new(AtomicBool::new(true));
        let worker_owned = owned.clone();
        let controller = RecordingEnvironmentController::with_environment(move || {
            events.send(Transition::Started).unwrap();
            FadingEnvironment {
                events: events.clone(),
                owned: worker_owned.clone(),
                restoring: false,
            }
        });
        let check = |expected: &[Transition]| {
            let (reply, response) = mpsc::sync_channel(1);
            controller
                .commands
                .send(EnvironmentCommand::Barrier(reply))
                .unwrap();
            response.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(observed.try_iter().collect::<Vec<_>>(), expected);
        };
        let first = controller.begin();
        drop(first);
        check(&[Transition::Started, Transition::Active(false)]);
        let second = controller.begin();
        check(&[Transition::Active(true)]);
        drop(second);
        check(&[Transition::Active(false)]);
        owned.store(false, Ordering::SeqCst);
        let third = controller.begin();
        check(&[Transition::Dropped, Transition::Started]);
        drop(third);
        check(&[Transition::Active(false)]);
        drop(controller);
        // The last worker owner waits for guarded restoration on shutdown.
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [Transition::Dropped]
        );
    }

    #[test]
    fn controller_moves_and_clones_do_not_restore_a_live_session() {
        let (controller, events) = observed_controller();
        let session = controller.begin();
        assert_events(&controller.commands, &events, &[Event::Started]);

        let cloned = controller.clone();
        let moved = controller;
        drop(moved);
        assert_events(&cloned.commands, &events, &[]);

        let overlapping = cloned.begin();
        drop(cloned);
        assert_events(&session.commands, &events, &[]);

        drop(session);
        assert_events(&overlapping.commands, &events, &[]);

        drop(overlapping);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            Event::Restored
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        );
    }
}
