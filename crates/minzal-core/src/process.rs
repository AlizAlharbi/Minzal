//! Other programs that are started in the background.

use std::path::Path;
use std::process::{Command, Stdio};

/// Keeps a black console window from flashing up on Windows.
pub fn hide_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Puts picture and sound in one file, without changing either.
pub fn join(ffmpeg: &Path, tracks: &[&Path], out: &Path) -> bool {
    let mut c = Command::new(ffmpeg);
    c.args(["-v", "error", "-y"]);
    for t in tracks {
        c.arg("-i").arg(t);
    }
    // One of each. Some files also carry a picture for the sound.
    c.args(["-c", "copy", "-movflags", "+faststart"]).arg(out);
    hide_window(&mut c);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}
