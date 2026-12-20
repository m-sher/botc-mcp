//! Local seats run in separate processes, so they share a file lock and a cooldown deadline.

use crate::harness::wake::STALE_WAKE;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const MAX_REST: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(500);

fn cooldown(busy: Duration) -> Duration {
    busy.saturating_mul(2)
        .clamp(Duration::from_secs(3), MAX_REST)
}

fn temperature() -> Option<u32> {
    let output = Command::new("timeout")
        .args([
            "2s",
            "nvidia-smi",
            "--query-gpu=temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|s| s.trim().parse().ok())
        .max()
}

fn check(current: &mut impl FnMut() -> Result<bool, String>) -> Result<(), String> {
    if current()? {
        Ok(())
    } else {
        Err(STALE_WAKE.into())
    }
}

fn wait(
    duration: Duration,
    current: &mut impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let start = Instant::now();
    while start.elapsed() < duration {
        std::thread::sleep(POLL.min(duration.saturating_sub(start.elapsed())));
        check(current)?;
    }
    Ok(())
}

fn acquire(
    path: &Path,
    current: &mut impl FnMut() -> Result<bool, String>,
) -> Result<File, String> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("Cannot open local GPU pacing lock: {e}"))?;
    loop {
        check(current)?;
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => std::thread::sleep(POLL),
            Err(TryLockError::Error(e)) => {
                return Err(format!("Cannot lock local GPU requests: {e}"))
            }
        }
    }
    // The lock file's mtime marks the earliest start for the next request.
    let deadline = file
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| format!("Cannot read local GPU cooldown: {e}"))?;
    let remaining = deadline
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    wait(remaining.min(MAX_REST), current)?;
    Ok(file)
}

fn wait_for_cooling(
    mut read: impl FnMut() -> Option<u32>,
    mut pause: impl FnMut() -> Result<(), String>,
    on_delta: &mut super::openrouter::OnDelta<'_>,
) -> Result<(), String> {
    if read().is_some_and(|c| c >= 70) {
        on_delta(
            "status",
            "GPU at or above 70°C. Waiting for 65°C or cooler.",
        )?;
        loop {
            pause()?;
            if read().is_some_and(|c| c <= 65) {
                break;
            }
        }
    }
    Ok(())
}

pub(super) struct Slot {
    file: File,
    start: Instant,
}

impl Slot {
    pub(super) fn reserve(
        current: &mut impl FnMut() -> Result<bool, String>,
        on_delta: &mut super::openrouter::OnDelta<'_>,
    ) -> Result<Self, String> {
        let cache = std::env::home_dir()
            .ok_or("Missing home directory for local GPU pacing")?
            .join(".cache/botc-mcp");
        std::fs::create_dir_all(&cache)
            .map_err(|e| format!("Cannot create local GPU pacing directory: {e}"))?;
        on_delta("status", "Waiting for local GPU slot and cooldown")?;
        let file = acquire(&cache.join("ollama.lock"), current)?;
        wait_for_cooling(
            temperature,
            || wait(Duration::from_secs(5), current),
            on_delta,
        )?;
        check(current)?;
        Ok(Self {
            file,
            start: Instant::now(),
        })
    }

    pub(super) fn finish(self) -> Result<(), String> {
        self.file
            .set_modified(SystemTime::now() + cooldown(self.start.elapsed()))
            .map_err(|e| format!("Cannot save local GPU cooldown: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hot_gpu_requires_a_cool_reading_before_resuming() {
        let mut readings = [Some(70), Some(68), None, Some(65)].into_iter();
        let mut pauses = 0;
        wait_for_cooling(
            || readings.next().unwrap(),
            || {
                pauses += 1;
                Ok(())
            },
            &mut |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(pauses, 3);
        for reading in [Some(69), None] {
            wait_for_cooling(
                || reading,
                || panic!("unexpected pause"),
                &mut |_, _| Ok(()),
            )
            .unwrap();
        }
        assert_eq!(
            wait_for_cooling(|| Some(72), || Err(STALE_WAKE.into()), &mut |_, _| Ok(()))
                .unwrap_err(),
            STALE_WAKE
        );
    }

    #[test]
    fn cooldown_tracks_work_with_bounds() {
        assert_eq!(cooldown(Duration::ZERO), Duration::from_secs(3));
        assert_eq!(cooldown(Duration::from_secs(4)), Duration::from_secs(8));
        assert_eq!(cooldown(Duration::from_secs(100)), MAX_REST);
    }

    #[test]
    fn seats_exclude_each_other_and_cancel_expired_waits() {
        let path = std::env::temp_dir().join(format!("botc-{}.lock", uuid::Uuid::new_v4()));
        let first = acquire(&path, &mut || Ok(true)).unwrap();
        let mut polls = 0;
        let expired = acquire(&path, &mut || {
            polls += 1;
            Ok(polls == 1)
        });
        assert_eq!(expired.unwrap_err(), STALE_WAKE);
        Slot {
            file: first,
            start: Instant::now(),
        }
        .finish()
        .unwrap();
        let mut polls = 0;
        let expired = acquire(&path, &mut || {
            polls += 1;
            Ok(polls == 1)
        });
        assert_eq!(expired.unwrap_err(), STALE_WAKE);
        std::fs::remove_file(path).unwrap();
    }
}
