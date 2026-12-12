use super::{RESTART, SHUTDOWN};
use std::{
    io,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Child, Command, ExitStatus},
    sync::atomic::{AtomicI32, Ordering},
};

pub type Signal = libc::c_int;
pub const TERMINATE: Signal = libc::SIGTERM;
pub const KILL: Signal = libc::SIGKILL;
pub const INTERRUPT: Signal = libc::SIGINT;
static RESTART_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: Signal) {
    if signal == RESTART_SIGNAL.load(Ordering::Relaxed) {
        RESTART.store(true, Ordering::Relaxed);
    } else {
        SHUTDOWN.store(signal, Ordering::Relaxed);
    }
}

pub struct Group(libc::pid_t);

impl Group {
    pub fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        let child = command.process_group(0).spawn()?;
        let group = Self(child.id() as libc::pid_t);
        Ok((child, group))
    }

    pub fn signal(&self, signal: Signal, _: &mut Child) {
        // A negative pid addresses the child's process group.
        unsafe { libc::kill(-self.0, signal) };
    }

    pub fn exists(&self) -> bool {
        #[cfg(target_os = "linux")]
        // The direct child has already been reaped by std::process.
        while unsafe { libc::waitpid(-self.0, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
        unsafe { libc::kill(-self.0, 0) == 0 }
    }
}

pub fn exit_signal(status: ExitStatus) -> Option<Signal> {
    status.signal()
}

pub struct Terminal {
    parent_group: libc::pid_t,
}

impl Terminal {
    pub fn new(child_inherits_stdin: bool) -> Option<Self> {
        // Only hand off a controlling terminal currently owned by Rustmon's group.
        let parent_group = unsafe { libc::getpgrp() };
        if child_inherits_stdin && unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) } == parent_group {
            Some(Self { parent_group })
        } else {
            None
        }
    }

    pub fn foreground(&mut self, group: u32) {
        self.set_group(group as libc::pid_t);
    }

    fn set_group(&mut self, group: libc::pid_t) {
        // tcsetpgrp sends SIGTTOU to a background caller unless the signal is ignored.
        unsafe {
            let old = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            if old != libc::SIG_ERR {
                if libc::tcsetpgrp(libc::STDIN_FILENO, group) == 0 && group != self.parent_group {
                    libc::kill(-group, libc::SIGCONT);
                }
                libc::signal(libc::SIGTTOU, old);
            }
        }
    }

    pub fn restore(&mut self) {
        self.set_group(self.parent_group);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.restore();
    }
}

pub fn install_signal_handlers(app_signal: Signal) -> io::Result<()> {
    let restart_signal = if app_signal == libc::SIGUSR2 {
        libc::SIGHUP
    } else {
        libc::SIGUSR2
    };
    #[cfg(target_os = "linux")]
    // Adopt orphaned grandchildren so Rustmon can reap them with their process group.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    RESTART_SIGNAL.store(restart_signal, Ordering::Relaxed);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, restart_signal] {
        // The handler only performs lock-free atomic operations.
        if unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn parse_signal(name: &str) -> Result<Signal, String> {
    let uppercase = name.trim().to_ascii_uppercase();
    let signal = match uppercase.strip_prefix("SIG").unwrap_or(&uppercase) {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ABRT" => libc::SIGABRT,
        "KILL" => libc::SIGKILL,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "STOP" => libc::SIGSTOP,
        "WINCH" => libc::SIGWINCH,
        "PIPE" => libc::SIGPIPE,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "SEGV" => libc::SIGSEGV,
        "CONT" => libc::SIGCONT,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "SYS" => libc::SIGSYS,
        "IO" | "POLL" => libc::SIGIO,
        "CHLD" | "CLD" => libc::SIGCHLD,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        "PWR" => libc::SIGPWR,
        #[cfg(target_os = "linux")]
        "STKFLT" => libc::SIGSTKFLT,
        #[cfg(target_os = "linux")]
        "RTMIN" => libc::SIGRTMIN(),
        #[cfg(target_os = "linux")]
        "RTMAX" => libc::SIGRTMAX(),
        #[cfg(target_os = "macos")]
        "INFO" => libc::SIGINFO,
        "IOT" => libc::SIGABRT,
        _ => return Err(format!("unknown restart signal {name:?}")),
    };
    Ok(signal)
}
