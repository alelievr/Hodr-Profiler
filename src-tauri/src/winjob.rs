//! Windows: put the app in a job object that kills every process in it when the app's last handle to
//! the job closes, i.e. when the app exits for any reason (normal quit, crash, killed). ngfx-mcp.exe
//! and anything it launches inherit the job, so nothing outlives the app. Breakaway stays allowed
//! for children that explicitly ask for it.

#[cfg(windows)]
pub fn kill_children_on_exit() {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: plain Win32 calls on a handle we own; `info` is a zero-initialised POD struct of the
    // size we pass. The job handle is deliberately leaked: it must live as long as the process.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            log::warn!("job object: CreateJobObjectW failed: {}", std::io::Error::last_os_error());
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            log::warn!("job object: SetInformationJobObject failed: {}", std::io::Error::last_os_error());
            CloseHandle(job);
            return;
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            log::warn!("job object: AssignProcessToJobObject failed: {}", std::io::Error::last_os_error());
            CloseHandle(job);
            return;
        }
        log::info!("job object: child processes are killed when the app exits");
    }
}

#[cfg(not(windows))]
pub fn kill_children_on_exit() {}

/// A job object of its own for one child process tree (nested in the app's job): `terminate` kills the
/// child and everything it started; dropping the job kills what is left.
#[cfg(windows)]
pub struct KillJob(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle is a process-wide kernel handle; the Win32 calls on it are thread-safe.
#[cfg(windows)]
unsafe impl Send for KillJob {}
#[cfg(windows)]
unsafe impl Sync for KillJob {}

#[cfg(windows)]
impl KillJob {
    /// `None` when the job cannot be created (the child then only gets a plain kill on cancel).
    pub fn new() -> Option<Self> {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // SAFETY: plain Win32 calls on a handle we own; `info` is a zero-initialised POD struct of the size we pass.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                log::warn!("agent job object: CreateJobObjectW failed: {}", std::io::Error::last_os_error());
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                log::warn!("agent job object: SetInformationJobObject failed: {}", std::io::Error::last_os_error());
                CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }

    pub fn assign(&self, child: &std::process::Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are valid for the duration of the call.
        let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as _) } != 0;
        if !ok {
            log::warn!("agent job object: AssignProcessToJobObject failed: {}", std::io::Error::last_os_error());
        }
        ok
    }

    pub fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: valid job handle.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for KillJob {
    fn drop(&mut self) {
        // SAFETY: we own the handle; closing it kills the processes still in the job.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Elsewhere: no job; cancel kills the child process only.
#[cfg(not(windows))]
pub struct KillJob;

#[cfg(not(windows))]
impl KillJob {
    pub fn new() -> Option<Self> {
        None
    }
    pub fn assign(&self, _child: &std::process::Child) -> bool {
        false
    }
    pub fn terminate(&self) {}
}
