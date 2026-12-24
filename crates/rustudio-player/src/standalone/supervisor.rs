//! Keeps the hub running. The process the owner starts runs the hub as a child
//! with the same arguments and environment, and starts it again after a crash
//! or a hang.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustudio_standalone::rotate::{LogFile, MAX_LOG};

use super::server::{self, SIGNALLED};

/// Added to the arguments of the child.
pub const WORKER_FLAG: &str = "--worker";
/// A configuration error: starting again would fail the same way.
pub const EXIT_CONFIG: i32 = 2;
/// Held by the supervisor for as long as the hub may run.
const LOCK_FILE: &str = "hub.lock";
/// Names the supervisor that holds the lock.
const OWNER_FILE: &str = "hub.owner";
/// The hub writes a counter here while it is healthy.
pub const BEAT_FILE: &str = "hub.beat";
/// Seconds without a new beat before the hub counts as hung. Counted in looks,
/// not by the clock, so a machine waking from sleep does not trip it.
const STALL: u32 = 60;
/// A run this long was working, so the next restart is quick again.
const STABLE: Duration = Duration::from_secs(5 * 60);
/// How long a hub asked to stop may take before it is killed.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// 1, 2, 4 ... seconds, at most a minute.
fn delay(failures: u32) -> Duration {
    Duration::from_secs((1u64 << failures.saturating_sub(1).min(6)).min(60))
}

/// Failures in a row, after one more run of length `ran`.
fn count(failures: u32, ran: Duration) -> u32 {
    if ran >= STABLE {
        1
    } else {
        failures.saturating_add(1)
    }
}

/// `None` when another hub already uses this data folder.
pub fn lock(data: &Path) -> Result<Option<File>, String> {
    let path = data.join(LOCK_FILE);
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(at)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(at(e)),
    }
}

/// Marks this process as the holder of the lock.
pub fn claim(data: &Path) -> Result<(), String> {
    let path = data.join(OWNER_FILE);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let owner = format!("{} {}", std::process::id(), now.as_nanos());
    std::fs::write(&path, owner).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn owner(data: &Path) -> Vec<u8> {
    std::fs::read(data.join(OWNER_FILE)).unwrap_or_default()
}

/// Runs the hub until it is stopped on purpose, and returns the exit code.
/// `windowless` is set when there is no console for the child to write to.
pub fn supervise(data: &Path, args: &[String], windowless: bool) -> i32 {
    let log = LogFile::new(data.join("supervisor.log"), MAX_LOG);
    let say = |line: String| {
        server::print(&format!("supervisor: {line}"));
        log.line(&line);
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            say(e.to_string());
            return 1;
        }
    };
    let mut failures = 0;
    loop {
        let _ = std::fs::remove_file(data.join(BEAT_FILE));
        let mut command = Command::new(&exe);
        command.args(args).arg(WORKER_FLAG);
        if windowless {
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
        }
        let started = Instant::now();
        let ended = match command.spawn() {
            Ok(mut child) => {
                say(format!("started the hub, process {}", child.id()));
                watch(&mut child, data, &say)
            }
            Err(e) => {
                say(format!("cannot start the hub: {e}"));
                None
            }
        };
        if SIGNALLED.load(Ordering::Relaxed) || ended == Some(0) {
            say("the hub stopped".into());
            return ended.unwrap_or(0);
        }
        if ended == Some(EXIT_CONFIG) {
            say("the hub cannot start with these settings, so it is not restarted. See hub.log".into());
            return EXIT_CONFIG;
        }
        failures = count(failures, started.elapsed());
        let wait = delay(failures);
        let how = ended.map_or("was killed or hung".to_string(), |code| format!("ended with code {code}"));
        say(format!(
            "the hub {how} after {} s, restarting in {} s",
            started.elapsed().as_secs(),
            wait.as_secs()
        ));
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if SIGNALLED.load(Ordering::Relaxed) {
                return 0;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Waits for the child to end, killing it if it hangs. `None` when it was
/// killed or ended without a code.
fn watch(child: &mut Child, data: &Path, say: &impl Fn(String)) -> Option<i32> {
    let (mut beat, mut stale) = (Vec::new(), 0);
    let mut looked = Instant::now();
    let mut asked: Option<Instant> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(e) => {
                say(format!("lost track of the hub: {e}"));
                break;
            }
        }
        if SIGNALLED.load(Ordering::Relaxed) {
            // A console passes Ctrl+C to the child by itself, a service
            // manager's signal only reaches this process.
            #[cfg(unix)]
            if asked.is_none() {
                // SAFETY: signals our own child, which has not been waited for.
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            }
            if asked.get_or_insert_with(Instant::now).elapsed() > STOP_WAIT {
                break;
            }
        }
        if looked.elapsed() >= Duration::from_secs(1) {
            looked = Instant::now();
            let now = std::fs::read(data.join(BEAT_FILE)).unwrap_or_default();
            // An empty read is a write in progress.
            if !now.is_empty() && now != beat {
                (beat, stale) = (now, 0);
            } else {
                stale += 1;
                if stale >= STALL {
                    say(format!("no sign of life from the hub for {STALL} s, ending it"));
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_wait_longer_up_to_a_minute() {
        let waits: Vec<u64> = (1..=9).map(|n| delay(n).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(delay(u32::MAX).as_secs(), 60);
        assert_eq!(count(5, Duration::from_secs(10)), 6);
        assert_eq!(count(5, STABLE), 1);
    }

    #[test]
    fn one_hub_per_data_folder() {
        let dir = std::env::temp_dir().join(format!("rustudio-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = lock(&dir).unwrap();
        assert!(first.is_some());
        assert!(lock(&dir).unwrap().is_none());
        drop(first);
        assert!(lock(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
