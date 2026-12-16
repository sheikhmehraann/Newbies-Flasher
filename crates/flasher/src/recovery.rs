use std::fs::File;
use std::io::Write;
use std::os::unix::io::FromRawFd;

pub struct RecoveryUi {
    pipe: File,
}

impl RecoveryUi {
    pub fn from_fd(fd: i32) -> Self {
        let pipe = unsafe { File::from_raw_fd(fd) };
        Self { pipe }
    }

    pub fn print(&mut self, msg: &str) {
        for line in msg.lines() {
            let _ = writeln!(self.pipe, "ui_print {}", line);
        }
        let _ = writeln!(self.pipe, "ui_print");
        let _ = self.pipe.flush();
    }

    pub fn show_progress(&mut self, fraction: f32, seconds: i32) {
        let _ = writeln!(self.pipe, "progress {} {}", fraction, seconds);
        let _ = self.pipe.flush();
    }

    pub fn set_progress(&mut self, fraction: f32) {
        let _ = writeln!(self.pipe, "set_progress {}", fraction);
        let _ = self.pipe.flush();
    }
}
