use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

pub fn tty_winsize(fd: RawFd) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

pub struct RawTermGuard {
    fd: RawFd,
    orig: Option<libc::termios>,
}

impl RawTermGuard {
    pub fn enter(fd: RawFd) -> Self {
        if unsafe { libc::isatty(fd) } != 1 {
            return Self { fd, orig: None };
        }
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Self { fd, orig: None };
        }
        let mut raw = orig;
        unsafe { libc::cfmakeraw(&mut raw) };
        let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) };
        Self {
            fd,
            orig: Some(orig),
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.orig {
            let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, orig) };
        }
    }
}

pub struct ChildPty {
    pub pid: libc::pid_t,
    master_fd: RawFd,
}

impl ChildPty {
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        session_name: &str,
        memory: &str,
        rows: u16,
        cols: u16,
    ) -> io::Result<(Self, File, File)> {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws as *const libc::winsize as *mut libc::winsize,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }

        let c_prog = CString::new(program)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "program contains NUL"))?;
        let mut c_args = Vec::with_capacity(args.len() + 1);
        c_args.push(c_prog.clone());
        for a in args {
            c_args
                .push(CString::new(a.as_str()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "arg contains NUL")
                })?);
        }
        let mut argv: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        argv.push(std::ptr::null());

        let c_cwd = CString::new(cwd.to_string_lossy().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "cwd contains NUL"))?;
        let c_sess_key = CString::new("D2_SESSION").unwrap();
        let c_sess_val = CString::new(session_name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "session contains NUL"))?;
        let c_mem_key = CString::new("ACTA_MEMORY").unwrap();
        let c_mem_val = CString::new(memory)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "memory contains NUL"))?;

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            return Err(err);
        }

        if pid == 0 {
            unsafe {
                libc::close(master);
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave, libc::STDIN_FILENO);
                libc::dup2(slave, libc::STDOUT_FILENO);
                libc::dup2(slave, libc::STDERR_FILENO);
                if slave > 2 {
                    libc::close(slave);
                }
                libc::setenv(c_sess_key.as_ptr(), c_sess_val.as_ptr(), 1);
                libc::setenv(c_mem_key.as_ptr(), c_mem_val.as_ptr(), 1);
                let _ = libc::chdir(c_cwd.as_ptr());
                libc::execvp(c_prog.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe { libc::close(slave) };

        let dup_fd = unsafe { libc::dup(master) };
        if dup_fd < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(err);
        }

        let reader = unsafe { File::from_raw_fd(master) };
        let writer = unsafe { File::from_raw_fd(dup_fd) };
        Ok((
            Self {
                pid,
                master_fd: master,
            },
            reader,
            writer,
        ))
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws);
        }
    }

    pub fn try_wait(&self) -> Option<i32> {
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
        if rc == self.pid {
            Some(decode_status(status))
        } else {
            None
        }
    }

    pub fn signal_terminate(&self) {
        unsafe {
            libc::kill(-self.pid, libc::SIGTERM);
        }
    }

    pub fn signal_kill(&self) {
        unsafe {
            libc::kill(-self.pid, libc::SIGKILL);
        }
    }

    pub fn terminate_and_wait(&self, grace: Duration) -> i32 {
        if let Some(code) = self.try_wait() {
            return code;
        }
        self.signal_terminate();
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Some(code) = self.try_wait() {
                return code;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.signal_kill();
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(self.pid, &mut status, 0) };
        if rc == self.pid {
            decode_status(status)
        } else {
            1
        }
    }
}

fn decode_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}
