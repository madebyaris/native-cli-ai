pub mod agent;
pub mod approval;
pub mod code_intel;
pub mod context_view;
pub mod cost;
pub mod harness;
pub mod hooks;
pub mod provider;
pub mod raw;
pub mod skill_installer;
pub mod skills;
pub mod tools;

#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
