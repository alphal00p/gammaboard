//! Keep native evaluator code from changing a thread's floating-point environment.
//!
//! A shared library linked by GCC before 13 with `-ffast-math`, `-Ofast` or
//! `-funsafe-math-optimizations` contains `crtfastmath.o`. Its constructor sets
//! flush-to-zero (FTZ) and denormals-are-zero (DAZ) in the thread that loads the
//! library, and every thread that thread spawns later inherits them. Symbolica
//! compiles GammaLoop integrands with these flags by default, and GammaLoop loads
//! them while the evaluator is built. A state prepared with such a compiler (the
//! Debian bookworm cluster image ships GCC 12) therefore switched the runtime
//! worker that built the evaluator to FTZ/DAZ.
//!
//! FeynKit accumulates centered moments and checks them against raw sums, with
//! tolerances that assume IEEE gradual underflow. NLO integrands emit finite
//! weights down to 1e-274. Under FTZ, means and squares of weights around 1e-155
//! become zero, and the sample fails with "non-finite or inconsistent histogram
//! moments", either on the evaluator thread or when a default thread validates
//! the submission. Statistics must therefore stay in the thread's original
//! environment, whatever native code does.
//!
//! Each guarded entry point is a [`CallSite`]. When native code changes the
//! control state, the guard restores it and logs one warning per call site and
//! process that names the changed bits. A guarded call costs two `STMXCSR` reads
//! and one comparison; formatting and logging only happen after a change.

use serde::Serialize;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

/// A guarded native entry point. Its first floating-point change is logged.
pub(crate) struct CallSite {
    label: &'static str,
    reported: AtomicBool,
}

impl CallSite {
    pub(crate) const fn new(label: &'static str) -> Self {
        Self {
            label,
            reported: AtomicBool::new(false),
        }
    }

    #[cold]
    #[inline(never)]
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    fn report(&self, change: &FloatEnvironmentChange) {
        if self.reported.swap(true, Ordering::Relaxed) {
            return;
        }
        tracing::warn!(
            site = self.label,
            before = %format_args!("{:#06x}", change.before.mxcsr()),
            after = %format_args!("{:#06x}", change.after.mxcsr()),
            "native code changed the floating-point environment during {}: {change}; \
             restored it. Libraries linked with crtfastmath.o (GCC < 13 with -ffast-math) \
             do this when loaded. Reported once per process for this call site.",
            self.label,
        );
    }
}

/// `EvaluatorConfig::build`, which loads compiled integrand libraries.
pub(crate) static EVALUATOR_BUILD: CallSite = CallSite::new("evaluator build");
/// Every call into GammaLoop integrand code.
#[cfg(feature = "gammaloop")]
pub(crate) static GAMMALOOP_CALL: CallSite = CallSite::new("gammaloop call");

/// Restores the floating-point control state on drop, including during unwinding.
/// Sticky exception status flags are left as they are.
#[must_use]
pub(crate) struct FloatEnvironmentGuard {
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    site: &'static CallSite,
    #[cfg(target_arch = "x86_64")]
    saved: u32,
}

impl FloatEnvironmentGuard {
    pub(crate) fn new(site: &'static CallSite) -> Self {
        Self {
            site,
            #[cfg(target_arch = "x86_64")]
            saved: mxcsr::read(),
        }
    }

    /// Restore now and return what the guarded code changed, if anything.
    pub(crate) fn finish(self) -> Option<FloatEnvironmentChange> {
        let mut guard = std::mem::ManuallyDrop::new(self);
        guard.restore()
    }

    #[inline]
    fn restore(&mut self) -> Option<FloatEnvironmentChange> {
        #[cfg(target_arch = "x86_64")]
        {
            let current = mxcsr::read();
            if current & mxcsr::CONTROL != self.saved & mxcsr::CONTROL {
                mxcsr::write((current & mxcsr::STATUS_FLAGS) | (self.saved & mxcsr::CONTROL));
                let change = FloatEnvironmentChange {
                    before: FloatEnvironment::from_mxcsr(self.saved),
                    after: FloatEnvironment::from_mxcsr(current),
                };
                self.site.report(&change);
                return Some(change);
            }
        }
        None
    }
}

impl Drop for FloatEnvironmentGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Run native code, then restore the caller's floating-point control state.
#[cfg(test)]
pub(crate) fn preserve<T>(site: &'static CallSite, action: impl FnOnce() -> T) -> T {
    let _guard = FloatEnvironmentGuard::new(site);
    action()
}

/// Run native code, restore the caller's floating-point control state and
/// return what the native code changed.
pub(crate) fn observe<T>(
    site: &'static CallSite,
    action: impl FnOnce() -> T,
) -> (T, Option<FloatEnvironmentChange>) {
    let guard = FloatEnvironmentGuard::new(site);
    let value = action();
    (value, guard.finish())
}

/// The x86-64 MXCSR control state (bits 6-15): DAZ, exception masks, rounding
/// mode and FTZ. Sticky exception status flags are not part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatEnvironment {
    control: u32,
}

/// MXCSR rounding control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rounding {
    Nearest,
    Down,
    Up,
    TowardZero,
}

impl fmt::Display for Rounding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nearest => "to nearest",
            Self::Down => "down",
            Self::Up => "up",
            Self::TowardZero => "toward zero",
        })
    }
}

const EXCEPTIONS: [(u32, &str); 6] = [
    (1 << 7, "invalid"),
    (1 << 8, "denormal"),
    (1 << 9, "divide-by-zero"),
    (1 << 10, "overflow"),
    (1 << 11, "underflow"),
    (1 << 12, "precision"),
];

impl FloatEnvironment {
    const FLUSH_TO_ZERO: u32 = 1 << 15;
    const DENORMALS_ARE_ZERO: u32 = 1 << 6;
    const ROUNDING: u32 = 0b11 << 13;
    const CONTROL: u32 = 0xffc0;
    /// What the x86-64 System V ABI starts every process with.
    pub const IEEE_DEFAULT: Self = Self { control: 0x1f80 };

    /// The calling thread's state, or `None` on architectures without MXCSR.
    pub fn current() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(Self::from_mxcsr(mxcsr::read()))
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            None
        }
    }

    /// Keep the control bits of a raw MXCSR value.
    pub fn from_mxcsr(value: u32) -> Self {
        Self {
            control: value & Self::CONTROL,
        }
    }

    pub fn mxcsr(self) -> u32 {
        self.control
    }

    pub fn flush_to_zero(self) -> bool {
        self.control & Self::FLUSH_TO_ZERO != 0
    }

    pub fn denormals_are_zero(self) -> bool {
        self.control & Self::DENORMALS_ARE_ZERO != 0
    }

    pub fn rounding(self) -> Rounding {
        match (self.control & Self::ROUNDING) >> 13 {
            0 => Rounding::Nearest,
            1 => Rounding::Down,
            2 => Rounding::Up,
            _ => Rounding::TowardZero,
        }
    }

    /// Exceptions that trap instead of producing a default result.
    pub fn unmasked_exceptions(self) -> Vec<&'static str> {
        EXCEPTIONS
            .iter()
            .filter(|(bit, _)| self.control & bit == 0)
            .map(|(_, name)| *name)
            .collect()
    }

    /// Load this control state into the calling thread, keeping its status flags.
    /// Only for diagnostics such as replaying a batch under FTZ/DAZ.
    ///
    /// # Errors
    /// Rejects values with bits outside the control field, and other architectures.
    pub fn apply(self) -> Result<(), String> {
        #[cfg(target_arch = "x86_64")]
        {
            // from_mxcsr masks reserved bits, so LDMXCSR cannot fault.
            mxcsr::write((mxcsr::read() & mxcsr::STATUS_FLAGS) | self.control);
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Err("setting the floating-point control state requires x86-64".into())
        }
    }

    /// Parse a hexadecimal MXCSR control value such as `0x9fc0`.
    pub fn parse(value: &str) -> Result<Self, String> {
        let digits = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .unwrap_or(value);
        let raw = u32::from_str_radix(digits, 16)
            .map_err(|err| format!("invalid MXCSR value {value:?}: {err}"))?;
        if raw & !Self::CONTROL & !0x3f != 0 {
            return Err(format!(
                "MXCSR value {value:?} sets reserved bits; only 0x{:04x} are control bits",
                Self::CONTROL
            ));
        }
        Ok(Self::from_mxcsr(raw))
    }

    fn masks(self) -> String {
        let unmasked = self.unmasked_exceptions();
        if unmasked.is_empty() {
            "all exceptions masked".into()
        } else {
            format!("unmasked: {}", unmasked.join(", "))
        }
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

impl fmt::Display for FloatEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MXCSR {:#06x} (FTZ {}, DAZ {}, round {}, {})",
            self.control,
            on_off(self.flush_to_zero()),
            on_off(self.denormals_are_zero()),
            self.rounding(),
            self.masks()
        )
    }
}

impl Serialize for FloatEnvironment {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FloatEnvironment", 6)?;
        state.serialize_field("mxcsr", &format!("{:#06x}", self.control))?;
        state.serialize_field("flush_to_zero", &self.flush_to_zero())?;
        state.serialize_field("denormals_are_zero", &self.denormals_are_zero())?;
        state.serialize_field("rounding", &self.rounding())?;
        state.serialize_field("unmasked_exceptions", &self.unmasked_exceptions())?;
        state.serialize_field("summary", &self.to_string())?;
        state.end()
    }
}

/// A control-state change made by native code, as seen by a guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatEnvironmentChange {
    pub before: FloatEnvironment,
    pub after: FloatEnvironment,
}

impl FloatEnvironmentChange {
    /// FTZ or DAZ was switched on: subnormal results or inputs become zero.
    pub fn enables_flush_to_zero(&self) -> bool {
        (self.after.flush_to_zero() && !self.before.flush_to_zero())
            || (self.after.denormals_are_zero() && !self.before.denormals_are_zero())
    }
}

impl fmt::Display for FloatEnvironmentChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (before, after) = (self.before, self.after);
        let mut parts = Vec::new();
        if before.flush_to_zero() != after.flush_to_zero() {
            parts.push(format!(
                "FTZ {} -> {}",
                on_off(before.flush_to_zero()),
                on_off(after.flush_to_zero())
            ));
        }
        if before.denormals_are_zero() != after.denormals_are_zero() {
            parts.push(format!(
                "DAZ {} -> {}",
                on_off(before.denormals_are_zero()),
                on_off(after.denormals_are_zero())
            ));
        }
        if before.rounding() != after.rounding() {
            parts.push(format!(
                "rounding {} -> {}",
                before.rounding(),
                after.rounding()
            ));
        }
        if before.unmasked_exceptions() != after.unmasked_exceptions() {
            parts.push(format!(
                "exception masks ({}) -> ({})",
                before.masks(),
                after.masks()
            ));
        }
        write!(
            f,
            "{}; MXCSR {:#06x} -> {:#06x}",
            parts.join(", "),
            before.mxcsr(),
            after.mxcsr()
        )
    }
}

impl Serialize for FloatEnvironmentChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FloatEnvironmentChange", 3)?;
        state.serialize_field("before", &self.before)?;
        state.serialize_field("after", &self.after)?;
        state.serialize_field("summary", &self.to_string())?;
        state.end()
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod mxcsr {
    /// Bits 0-5 are sticky exception flags; bits 6-15 are control state
    /// (DAZ, exception masks, rounding mode and FTZ). Bits 16-31 are reserved.
    pub(crate) const STATUS_FLAGS: u32 = 0x3f;
    pub(crate) const CONTROL: u32 = 0xffc0;
    #[cfg(test)]
    pub(crate) const DEFAULT: u32 = 0x1f80;
    #[cfg(test)]
    pub(crate) const FLUSH_TO_ZERO: u32 = 0x8000;
    #[cfg(test)]
    pub(crate) const DENORMALS_ARE_ZERO: u32 = 0x0040;

    pub(crate) fn read() -> u32 {
        let mut value = 0u32;
        // SAFETY: STMXCSR stores the 32-bit register into the local value.
        unsafe {
            std::arch::asm!(
                "stmxcsr [{}]",
                in(reg) &mut value,
                options(nostack, preserves_flags)
            );
        }
        value
    }

    pub(crate) fn write(value: u32) {
        debug_assert_eq!(value & !(CONTROL | STATUS_FLAGS), 0, "reserved MXCSR bits");
        // SAFETY: callers only load values derived from this register or masked
        // to its control and status bits, so LDMXCSR cannot fault.
        unsafe {
            std::arch::asm!(
                "ldmxcsr [{}]",
                in(reg) &value,
                options(nostack, readonly, preserves_flags)
            );
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) mod tests {
    use super::{CallSite, FloatEnvironment, FloatEnvironmentChange, mxcsr, observe, preserve};
    use std::sync::{Arc, Mutex};

    const FAST_MATH: u32 = mxcsr::FLUSH_TO_ZERO | mxcsr::DENORMALS_ARE_ZERO;
    /// Tests use their own call sites: the process-wide ones warn only once.
    static TEST_SITE: CallSite = CallSite::new("test call");

    /// Run on a fresh thread in the IEEE default state, as a submit worker would.
    pub(crate) fn on_default_thread<T: Send>(action: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    mxcsr::write(mxcsr::DEFAULT);
                    action()
                })
                .join()
                .unwrap()
        })
    }

    /// What a `crtfastmath.o` constructor does to the loading thread.
    pub(crate) fn load_fast_math_library() {
        mxcsr::write(mxcsr::read() | FAST_MATH);
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Log lines emitted on this thread while running the action.
    fn logged(action: impl FnOnce()) -> Vec<String> {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        tracing::subscriber::with_default(subscriber, action);
        String::from_utf8(captured.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn native_code_cannot_enable_flush_to_zero_for_the_caller() {
        on_default_thread(|| {
            preserve(&TEST_SITE, load_fast_math_library);
            assert_eq!(mxcsr::read() & FAST_MATH, 0);
            let subnormal = std::hint::black_box(f64::MIN_POSITIVE) / 4.0;
            assert!(subnormal > 0.0);
        });
    }

    #[test]
    fn unwinding_native_code_restores_the_environment() {
        on_default_thread(|| {
            let outcome = std::panic::catch_unwind(|| {
                preserve(&TEST_SITE, || {
                    load_fast_math_library();
                    panic!("native call failed");
                })
            });
            assert!(outcome.is_err());
            assert_eq!(mxcsr::read() & FAST_MATH, 0);
        });
    }

    #[test]
    fn sticky_exception_flags_are_not_control_state() {
        static SITE: CallSite = CallSite::new("status flags");
        on_default_thread(|| {
            let lines = logged(|| {
                let ((), change) = observe(&SITE, || {
                    let tiny = std::hint::black_box(f64::MIN_POSITIVE);
                    std::hint::black_box(tiny * tiny);
                });
                assert_eq!(change, None);
            });
            assert!(lines.is_empty(), "{lines:?}");
            // Underflow and precision flags may remain set; rounding and masks are unchanged.
            assert_eq!(
                mxcsr::read() & !mxcsr::STATUS_FLAGS,
                mxcsr::DEFAULT & !mxcsr::STATUS_FLAGS
            );
        });
    }

    #[test]
    fn observed_changes_name_the_bits_and_values() {
        on_default_thread(|| {
            let ((), change) = observe(&TEST_SITE, load_fast_math_library);
            let change = change.expect("FTZ/DAZ change");
            assert!(change.enables_flush_to_zero());
            assert_eq!(change.before, FloatEnvironment::IEEE_DEFAULT);
            assert_eq!(change.after.mxcsr(), 0x9fc0);
            assert_eq!(
                change.to_string(),
                "FTZ off -> on, DAZ off -> on; MXCSR 0x1f80 -> 0x9fc0"
            );
            assert_eq!(mxcsr::read() & FAST_MATH, 0);
        });
        let change = FloatEnvironmentChange {
            before: FloatEnvironment::IEEE_DEFAULT,
            after: FloatEnvironment::from_mxcsr(0x7d80 | 0x3f),
        };
        assert!(!change.enables_flush_to_zero());
        assert_eq!(
            change.to_string(),
            "rounding to nearest -> toward zero, exception masks (all exceptions masked) -> \
             (unmasked: divide-by-zero); MXCSR 0x1f80 -> 0x7d80"
        );
        assert_eq!(
            change.after.to_string(),
            "MXCSR 0x7d80 (FTZ off, DAZ off, round toward zero, unmasked: divide-by-zero)"
        );
    }

    #[test]
    fn each_call_site_warns_once_per_process() {
        static BUILD: CallSite = CallSite::new("fixture build");
        static CALL: CallSite = CallSite::new("fixture call");
        static QUIET: CallSite = CallSite::new("fixture quiet");
        let lines = on_default_thread(|| {
            logged(|| {
                for _ in 0..3 {
                    preserve(&BUILD, load_fast_math_library);
                    preserve(&CALL, load_fast_math_library);
                    preserve(&QUIET, || ());
                }
            })
        });
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("WARN"), "{lines:?}");
        assert!(lines[0].contains("during fixture build: FTZ off -> on, DAZ off -> on"));
        assert!(lines[0].contains("before=0x1f80 after=0x9fc0"), "{lines:?}");
        assert!(lines[1].contains("during fixture call"), "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains("fixture quiet")));
        // Later threads are still protected, without repeating the warning.
        let lines = on_default_thread(|| logged(|| preserve(&BUILD, load_fast_math_library)));
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn control_values_parse_and_apply() {
        assert_eq!(FloatEnvironment::parse("0x9fc0").unwrap().mxcsr(), 0x9fc0);
        assert_eq!(FloatEnvironment::parse("9FE0").unwrap().mxcsr(), 0x9fc0);
        assert!(FloatEnvironment::parse("0x10000").is_err());
        assert!(FloatEnvironment::parse("ftz").is_err());
        on_default_thread(|| {
            FloatEnvironment::parse("0x9fc0").unwrap().apply().unwrap();
            assert_eq!(mxcsr::read() & FAST_MATH, FAST_MATH);
            FloatEnvironment::IEEE_DEFAULT.apply().unwrap();
            assert_eq!(
                FloatEnvironment::current(),
                Some(FloatEnvironment::IEEE_DEFAULT)
            );
        });
    }

    #[cfg(feature = "symbolica")]
    pub(crate) mod observables {
        use super::super::preserve;
        use super::{TEST_SITE, load_fast_math_library, on_default_thread};
        use crate::evaluation::observables::{
            BatchContribution, Event, ObservableBundleDefinition,
        };
        use serde_json::json;

        /// Draws that fill one bin with weights whose squares are subnormal,
        /// like the low-pT Higgs bins of the 2026-12-11 NLO campaign.
        pub(crate) fn tiny_weight_contribution() -> BatchContribution {
            let histogram = json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 4});
            let settings = serde_json::from_value(json!({
                "quantities": {"x": {"type": "particle", "pdgs": [1], "quantity": "Px"}},
                "observables": {"h": histogram},
            }))
            .unwrap();
            let definition = ObservableBundleDefinition::new(&settings).unwrap();
            let mut worker = definition.worker();
            for weight in [2.6e-158, 0.0, 1.2e-155, 0.0, 3.1e-156] {
                let groups = if weight == 0.0 {
                    vec![]
                } else {
                    vec![vec![
                        Event::<f64>::new(
                            vec![],
                            vec![[4., 0.3, 0., 0.].into()],
                            vec![],
                            vec![1],
                            weight.into(),
                            Default::default(),
                        )
                        .unwrap(),
                    ]]
                };
                worker.accumulate_sample(&groups, &1.0).unwrap();
            }
            BatchContribution {
                definition,
                delta: worker.take_delta(),
            }
        }

        /// Moments accumulated under FTZ/DAZ, the failure mode guarded against.
        pub(crate) fn flushed_contribution() -> BatchContribution {
            on_default_thread(|| {
                load_fast_math_library();
                tiny_weight_contribution()
            })
        }

        #[test]
        fn flush_to_zero_moments_fail_validation_on_default_threads() {
            use crate::evaluation::observables::{MomentCheck, MomentLocation, ObservableError};
            let contribution = flushed_contribution();
            let error = on_default_thread(|| contribution.delta.validate(&contribution.definition))
                .unwrap_err();
            let ObservableError::InconsistentMoments(mismatch) = &error else {
                panic!("{error}");
            };
            assert_eq!(mismatch.histogram.as_deref(), Some("h"));
            assert_eq!(mismatch.location, MomentLocation::Bin(1));
            assert_eq!(mismatch.check, MomentCheck::Square);
            assert_eq!((mismatch.entries, mismatch.samples), (Some(3), 5));
            // Flushed while accumulating, rejected under the IEEE default environment.
            assert!(mismatch.float_environment.has_gradual_underflow());
            // The engine error keeps FeynKit's whole message.
            let message = on_default_thread(|| contribution.validate())
                .unwrap_err()
                .to_string();
            assert!(message.ends_with(&error.to_string()), "{message}");
        }

        #[test]
        fn moments_after_loading_fast_math_code_validate_anywhere() {
            let contribution = on_default_thread(|| {
                preserve(&TEST_SITE, load_fast_math_library);
                tiny_weight_contribution()
            });
            on_default_thread(|| contribution.validate()).unwrap();
        }
    }
}
