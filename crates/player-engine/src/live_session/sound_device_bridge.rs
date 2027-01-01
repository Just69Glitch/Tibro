//! Keeps the smooth speed route on the sound device that Windows uses now.
//! Its output stays with the device it was made for, so it has to be made again when Windows
//! picks another one, when the device is lost, or when it stops without a word.
use super::*;
use std::time::Instant;

// The next default device is usually known after the first wait. A headset that switches, or a
// computer that wakes up, can take longer. After the last try only the user or another device
// brings the sound back.
const RETRIES: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(8),
];
// An output that held this long was a good one.
const STEADY: Duration = Duration::from_secs(10);
// Nobody expects the media to start by itself after a longer silence.
const PATIENCE: Duration = Duration::from_secs(30);
const STANDSTILL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Follower {
    pub follows: bool,
    /// What the user asked for last. It outlives a loss.
    pub wants_play: bool,
    changes: u64,
    lost: Option<Instant>,
    retry: Option<Instant>,
    tries: usize,
    rebuilt: Option<Instant>,
    clock: Clock,
}
impl Follower {
    /// Before the output is made, so that no later change is missed.
    pub fn new(open: &LiveOpen, source: &CaptionSource, smooth: bool) -> Self {
        let device = open.outputs.audio_mode == AudioOutputMode::NativeDevice;

        let _ = source;
        let follows = smooth && device;
        Self {
            follows,
            changes: if follows {
                crate::sound_device::changes()
            } else {
                0
            },
            ..Self::default()
        }
    }
    pub fn play(&mut self) {
        self.wants_play = true;
        self.tries = 0;
        self.lost = self.lost.map(|_| Instant::now());
    }
    fn lost(&mut self, now: Instant) {
        if self.rebuilt.is_none_or(|at| now - at >= STEADY) {
            self.tries = 0;
        }
        self.lost.get_or_insert(now);
        self.retry = RETRIES.get(self.tries).map(|wait| now + *wait);
    }
    fn rebuild(&mut self, now: Instant) {
        self.wants_play &= self.lost.is_none_or(|at| now - at < PATIENCE);
        self.tries += 1;
    }
}

/// Finds a clock that ran and then stands still.
#[derive(Default)]
struct Clock(Option<(DeliveryKey, u64, Instant, bool)>);
impl Clock {
    fn stands_still(&mut self, clock: Option<(DeliveryKey, u64)>, now: Instant) -> bool {
        let Some((key, time)) = clock else {
            self.0 = None;
            return false;
        };
        match self.0 {
            Some((k, t, since, ran)) if k == key && t == time => ran && now - since >= STANDSTILL,
            last => {
                // The steps of a speed change have keys of their own.
                let ran = last.is_some_and(|(k, t, _, ran)| k == key || (t == time && ran));
                self.0 = Some((key, time, now, ran));
                false
            }
        }
    }
}

pub(super) fn service(owner: &mut Owner, open: &LiveOpen, shared: &Shared, ended: bool) {
    if !owner.sound.follows || shared.cancelled.load(Ordering::Acquire) {
        return;
    }
    let (now, state) = (Instant::now(), owner.av.state());
    let ended = ended || shared.snapshot.lock().unwrap().ended;
    let changes = crate::sound_device::changes();
    let changed = changes != owner.sound.changes;
    owner.sound.changes = changes;
    let gone = |stopped| matches!(stopped, Some(Stopped::FileGone | Stopped::DriveGone));
    if state == PlaybackState::TransitionFailed && gone(shared.snapshot.lock().unwrap().stopped) {
        // Another output does not bring the film back.
        return;
    }
    if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
        owner.sound.lost = None;
        owner.sound.retry = None;
    } else {
        owner.sound.lost.get_or_insert(now);
    }
    // Something else than the user has paused it, such as a failed speed change.
    if state == PlaybackState::Paused && !ended && owner.recovery_error.is_none() {
        owner.sound.wants_play = false;
    }
    if state != PlaybackState::NeedsOutputRecovery
        && owner.av.enabled_audio().is_empty()
        && owner.selection_rebind.is_none()
    {
        return;
    }
    if changed {
        owner.sound.tries = 0;
    } else if state != PlaybackState::NeedsOutputRecovery
        || owner.sound.retry.is_none_or(|at| now < at)
    {
        let watched = !ended && owner.carry.as_ref().is_some_and(|c| c.paired());
        let clock = watched.then(|| owner.av.running_clock()).flatten();
        if owner.sound.clock.stands_still(clock, now) {
            let error = "the sound device has stopped".to_string();
            let error = match owner.av.retire_output() {
                Ok(()) => error,
                Err(e) => format!("{error}: {e}"),
            };
            lost(owner, shared, error);
        }
        return;
    }
    owner.sound.rebuild(now);
    end_picture::service(owner, open, shared, true);
    let result = owner
        .av
        .retire_output()
        .map_err(|e| e.to_string())
        .and_then(|()| recover(owner, shared))
        .and_then(|()| {
            if owner.sound.wants_play && !ended && !shared.cancelled.load(Ordering::Acquire) {
                owner.av.play().map_err(|e| e.to_string())?;
            }
            Ok(())
        });
    // A failed try can take longer than a good output has to hold.
    owner.sound.rebuilt = Some(Instant::now());
    if let Err(error) = result {
        if owner.av.check_owner().is_err() {
            shared.cancelled.store(true, Ordering::Release);
            return;
        }
        // Only from there is it tried again, by itself or by the user.
        owner.av.await_output_recovery();
        // A dock takes the drive with it.
        let stopped = Some(Stopped::of(&open.path));
        if gone(stopped) {
            owner.av.break_off();
            update(shared, |s| {
                s.last_error = Some(error);
                s.stopped = stopped;
            });
            return;
        }
        lost(owner, shared, error);
    }
}
/// There is no output now. The next try, or the user, makes one.
pub(super) fn lost(owner: &mut Owner, shared: &Shared, error: String) {
    owner.sound.lost(Instant::now());
    owner.recovery_error = Some(error.clone());
    update(shared, |s| s.last_error = Some(error));
}

/// Windows does not tell when the device gets another format. Starting an output that was paused
/// meanwhile would never return, so Play looks first. Takes about 15 ms.
pub(super) fn changed_while_paused(owner: &mut Owner, open: &LiveOpen, shared: &Shared) -> bool {
    if !owner.sound.follows || !owner.av.output_rested(Duration::from_secs(1)) {
        return false;
    }
    let capture = open.outputs.audio_mode != AudioOutputMode::NativeDevice;
    let Some(misfit) = crate::sound_device::misfit(owner.source.path(), capture) else {
        return false;
    };
    let error = match owner.av.retire_output() {
        Ok(()) => misfit,
        Err(e) => format!("{misfit}: {e}"),
    };
    lost(owner, shared, error);
    true
}

/// Tells whether speed changes are applied directly now, and why.
pub(super) fn publish_route(owner: &Owner, shared: &Shared) {
    let reason = direct_rate(owner.carry.as_ref(), &owner.av);
    update_audio(shared, |s| s.set_discrete_output(reason));
}
pub(super) fn direct_rate(
    carry: Option<&crate::playback_carry::carry::PlaybackCarry>,
    av: &FeasibilitySession,
) -> Option<String> {
    let direct = carry.is_some_and(|c| !c.paired());
    direct.then(|| match av.sound_misfit() {
        Some(misfit) => format!("smooth rate unavailable: {misfit}"),
        None => UNPAIRED.into(),
    })
}
