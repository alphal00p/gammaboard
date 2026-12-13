//! Keep native code from changing this thread's floating-point environment.
//!
//! Integrand libraries built with fast-math flags can switch on flush-to-zero
//! and denormals-are-zero when they are loaded or called. GammaBoard's
//! `utils::float_env` documents the consequences and guards its own threads;
//! this is the worker's guard for the same calls.

/// Restores the MXCSR control bits on drop and logs the first change per label.
#[must_use]
pub struct Guard {
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    label: &'static str,
    #[cfg(target_arch = "x86_64")]
    saved: u32,
}

impl Guard {
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
            #[cfg(target_arch = "x86_64")]
            saved: mxcsr::read(),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        {
            let current = mxcsr::read();
            if current & mxcsr::CONTROL != self.saved & mxcsr::CONTROL {
                mxcsr::write((current & mxcsr::STATUS_FLAGS) | (self.saved & mxcsr::CONTROL));
                report(self.label, self.saved, current);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[cold]
fn report(label: &'static str, before: u32, after: u32) {
    use std::sync::Mutex;
    static REPORTED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    if reported.contains(&label) {
        return;
    }
    reported.push(label);
    gammaboard_process::log(
        gammaboard_process::Level::Warn,
        format!(
            "native code changed the floating-point environment during {label}: MXCSR \
             {before:#06x} -> {after:#06x}; restored it. Reported once for this call site."
        ),
    );
}

#[cfg(target_arch = "x86_64")]
mod mxcsr {
    /// Bits 0-5 are sticky exception flags; bits 6-15 are control state.
    pub const STATUS_FLAGS: u32 = 0x3f;
    pub const CONTROL: u32 = 0xffc0;

    pub fn read() -> u32 {
        let mut value = 0u32;
        // SAFETY: STMXCSR stores the 32-bit register into the local value.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &mut value, options(nostack, preserves_flags));
        }
        value
    }

    pub fn write(value: u32) {
        // SAFETY: the value is derived from this register, so LDMXCSR cannot fault.
        unsafe {
            std::arch::asm!("ldmxcsr [{}]", in(reg) &value, options(nostack, readonly, preserves_flags));
        }
    }
}
