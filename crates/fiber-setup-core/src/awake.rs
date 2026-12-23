//! Keeps the computer awake while a long job runs. A computer that falls asleep takes the power off
//! USB, and a write that takes minutes without a key pressed is just when it does.

use std::sync::mpsc;

/// The computer stays awake for as long as this exists. It still sleeps when it is told to (the
/// lid, the menu), and its screen may turn off.
#[must_use = "the computer stays awake only for as long as this exists"]
#[derive(Debug)]
pub struct Awake {
    _until: mpsc::Sender<()>,
}

/// Asks the system not to fall asleep by itself. A system that cannot be asked (Linux without
/// systemd or a desktop) is left as it is: the job runs the same.
pub fn stay_awake() -> Awake {
    let (until, ended) = mpsc::channel::<()>();
    // On a thread of its own: Windows keeps the request with the thread that made it, and on Linux
    // each step waits for another program.
    std::thread::spawn(move || {
        let ask = |builder: &mut keepawake::Builder| {
            builder
                .reason("Writing a FIBER")
                .app_name("FIBER Setup")
                .app_reverse_domain("com.hardwario.fiber-setup")
                .create()
                .ok()
        };
        let _system = ask(keepawake::Builder::default().idle(true));
        // Some Linux desktops put the computer to sleep by their own clock, which stops only for
        // a program that asks to keep the screen on.
        let _desktop = if cfg!(target_os = "linux") { ask(keepawake::Builder::default().display(true)) } else { None };
        // Nothing is ever sent: this returns when the `Awake` is dropped.
        let _ = ended.recv();
    });
    Awake { _until: until }
}

#[cfg(test)]
#[cfg(target_os = "macos")]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Whether macOS lists a request of this process to stay awake.
    fn asked() -> bool {
        let out = std::process::Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().unwrap();
        let us = format!("pid {}(", std::process::id());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.contains(&us) && l.contains("PreventUserIdleSystemSleep") && l.contains("Writing a FIBER"))
    }

    fn becomes(what: bool) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if asked() == what {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn the_computer_stays_awake_until_the_job_is_done() {
        assert!(!asked());
        let awake = stay_awake();
        assert!(becomes(true));
        drop(awake);
        assert!(becomes(false));
    }
}
