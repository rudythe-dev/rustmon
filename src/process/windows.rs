use super::SHUTDOWN;
use std::{
    ffi::c_void,
    io,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, ExitStatus, Stdio},
    ptr::null_mut,
    sync::atomic::Ordering,
};

pub type Signal = i32;
pub const TERMINATE: Signal = 15;
pub const KILL: Signal = 9;
pub const INTERRUPT: Signal = 2;

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CTRL_BREAK_EVENT: u32 = 1;
const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
type Handle = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[repr(C)]
#[derive(Default)]
struct Accounting {
    time: [i64; 4],
    total_page_fault_count: u32,
    total_processes: u32,
    active_processes: u32,
    total_terminated_processes: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: i32, data: *const c_void, size: u32) -> i32;
    fn QueryInformationJobObject(
        job: Handle,
        class: i32,
        data: *mut c_void,
        size: u32,
        returned: *mut u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
}

extern "system" fn on_console_event(event: u32) -> i32 {
    match event {
        0 | 1 => {
            SHUTDOWN.store(INTERRUPT, Ordering::Relaxed);
            1
        }
        _ => 0,
    }
}

pub fn install_signal_handlers(_: Signal) -> io::Result<()> {
    // The console invokes a static callback with a Win32 control event.
    if unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn parse_signal(name: &str) -> Result<Signal, String> {
    let name = name.trim().to_ascii_uppercase();
    match name.strip_prefix("SIG").unwrap_or(&name) {
        "INT" | "BREAK" => Ok(INTERRUPT),
        "TERM" | "HUP" | "QUIT" => Ok(TERMINATE),
        "KILL" | "USR1" | "USR2" => Ok(KILL),
        _ => Err(format!("unknown restart signal {name:?}")),
    }
}

pub fn exit_signal(status: ExitStatus) -> Option<Signal> {
    (status.code() == Some(0xc000_013a_u32 as i32)).then_some(INTERRUPT)
}

pub struct Group(Option<OwnedHandle>);

impl Group {
    pub fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        let child = command.creation_flags(CREATE_NEW_PROCESS_GROUP).spawn()?;
        let job = create_job(&child);
        Ok((child, Self(job)))
    }

    pub fn signal(&self, signal: Signal, child: &mut Child) {
        // CTRL_BREAK is scoped to the app's console process group.
        if signal != KILL && unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) } != 0
        {
            return;
        }
        if let Some(job) = &self.0 {
            // The handle is owned by the group for the lifetime of its children.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
        } else {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = Command::new("taskkill.exe")
                    .args(["/T", "/F", "/PID"])
                    .arg(child.id().to_string())
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
        }
    }

    pub fn exists(&self) -> bool {
        let Some(job) = &self.0 else { return false };
        let mut accounting = Accounting::default();
        // Win32 fills the declared accounting structure within its supplied size.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
                (&mut accounting as *mut Accounting).cast(),
                std::mem::size_of::<Accounting>() as u32,
                null_mut(),
            )
        };
        ok != 0 && accounting.active_processes > 0
    }
}

fn create_job(child: &Child) -> Option<OwnedHandle> {
    // Null attributes and name create a non-inheritable, anonymous job.
    let raw = unsafe { CreateJobObjectW(null_mut(), std::ptr::null()) };
    if raw.is_null() {
        return None;
    }
    // CreateJobObjectW transferred ownership of the handle.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = ExtendedLimits::default();
    limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // Win32 reads the initialized limits structure and the live process handle.
    let assigned = unsafe {
        SetInformationJobObject(
            raw,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&limits as *const ExtendedLimits).cast(),
            std::mem::size_of::<ExtendedLimits>() as u32,
        ) != 0
            && AssignProcessToJobObject(raw, child.as_raw_handle()) != 0
    };
    assigned.then_some(job)
}

pub struct Terminal;

impl Terminal {
    pub fn new(_: bool) -> Option<Self> {
        None
    }
    pub fn foreground(&mut self, _: u32) {}
    pub fn restore(&mut self) {}
}
