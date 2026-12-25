/// Sets or clears one process environment variable for the guard's lifetime and restores the
/// previous value when dropped.
///
/// The process environment is shared, so every test that holds one of these must be
/// `#[serial_test::serial]`.
pub struct EnvVarGuard {
    key: &'static str,
    original: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let original = std::env::var_os(key);
        // SAFETY: callers are `#[serial_test::serial]`, so no other thread touches the process
        // environment concurrently.
        unsafe { std::env::set_var(key, value) };
        Self { key, original }
    }

    pub fn remove(key: &'static str) -> Self {
        let original = std::env::var_os(key);
        // SAFETY: see `EnvVarGuard::set`.
        unsafe { std::env::remove_var(key) };
        Self { key, original }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.original.take() {
            // SAFETY: see `EnvVarGuard::set`.
            Some(original) => unsafe { std::env::set_var(self.key, original) },
            // SAFETY: see `EnvVarGuard::set`.
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}
