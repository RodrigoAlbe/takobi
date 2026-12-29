/// Runs the calling thread ahead of ordinary work, so input stays smooth while
/// the machine is busy.
pub fn prioritize_thread() {
    #[cfg(target_os = "macos")]
    // SAFETY: only affects the calling thread
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    // Only this thread: raising the whole process to realtime makes Windows
    // itself stutter.
    #[cfg(windows)]
    // SAFETY: only affects the calling thread
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        if let Err(e) = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) {
            log::warn!("could not raise the thread priority: {e}");
        }
    }
}
