/// Process-global state the plan-store tests have to take turns with.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};

    static PROCESS_ENV: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_process_env() -> MutexGuard<'static, ()> {
        PROCESS_ENV.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A scratch directory name no other process can be using.
    pub(crate) fn scratch_name(name: &str) -> String {
        format!("{}-{}", name, std::process::id())
    }
}
