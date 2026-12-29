//! What to do when a queue is finished.

use crate::model::AfterQueue;
use std::process::Command;

/// Puts the computer to sleep or turns it off. `Exit` is up to the window.
pub fn perform(action: AfterQueue) -> std::io::Result<()> {
    let command: &[&str] = match (action, cfg!(windows)) {
        (AfterQueue::Sleep, true) => &["rundll32.exe", "powrprof.dll,SetSuspendState", "0,1,0"],
        (AfterQueue::ShutDown, true) => &["shutdown.exe", "/s", "/t", "0"],
        (AfterQueue::Sleep, false) => &["systemctl", "suspend"],
        (AfterQueue::ShutDown, false) => &["systemctl", "poweroff"],
        (AfterQueue::Nothing | AfterQueue::Exit, _) => return Ok(()),
    };
    Command::new(command[0]).args(&command[1..]).spawn().map(drop)
}
