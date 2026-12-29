//! The app's own short sounds. They give way to music.

use std::{
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use lyra_audio::{Output, Player, Request};

/// Counts what ends a sound.
static ENDED: LazyLock<Arc<AtomicU64>> = LazyLock::new(Default::default);
/// Held while a sound has the device open.
static PLAYING: Mutex<()> = Mutex::new(());

/// For [`play`]. Got before its thread starts, so that a [`stop`] in between counts.
pub fn ticket() -> u64 {
    ENDED.load(Ordering::Acquire)
}

/// Plays a sound file to its end, mixed with other apps at the volume of the slider and never in
/// bit-perfect mode.
pub fn play(
    ticket: u64,
    file: &Path,
    volume: f32,
    target: Option<String>,
) -> lyra_audio::Result<()> {
    let _playing = super::lock(&PLAYING);
    if self::ticket() != ticket {
        return Ok(());
    }
    let output = Output {
        request: Request::new(ENDED.clone(), ticket, Default::default()),
        target,
        volume,
        keeps_rate: true,
        ..Output::default()
    };
    Player::open(file, output)?.wait().map(drop)
}

/// Ends the sound.
pub fn stop() {
    ENDED.fetch_add(1, Ordering::AcqRel);
}

/// Ends the sound, and returns once it has let go of the device, or after half a second with a
/// device that does not answer.
pub(crate) fn stop_and_wait() {
    stop();
    let begun = Instant::now();
    while matches!(PLAYING.try_lock(), Err(TryLockError::WouldBlock))
        && begun.elapsed() < Duration::from_millis(500)
    {
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_that_was_stopped_before_it_began_opens_nothing() {
        let ticket = ticket();
        stop_and_wait();
        play(ticket, Path::new("/nonexistent"), 1.0, None).unwrap();
    }
}
