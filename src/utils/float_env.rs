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

/// Restores the floating-point control state on drop, including during unwinding.
/// Sticky exception status flags are left as they are.
#[must_use]
pub(crate) struct FloatEnvironmentGuard {
    #[cfg(target_arch = "x86_64")]
    saved: u32,
}

impl FloatEnvironmentGuard {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            saved: mxcsr::read(),
        }
    }
}

impl Drop for FloatEnvironmentGuard {
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        {
            let current = mxcsr::read();
            if current & !mxcsr::STATUS_FLAGS != self.saved & !mxcsr::STATUS_FLAGS {
                mxcsr::write((current & mxcsr::STATUS_FLAGS) | (self.saved & !mxcsr::STATUS_FLAGS));
            }
        }
    }
}

/// Run native code, then restore the caller's floating-point control state.
pub(crate) fn preserve<T>(action: impl FnOnce() -> T) -> T {
    let _guard = FloatEnvironmentGuard::new();
    action()
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod mxcsr {
    /// Bits 0-5 are sticky exception flags; bits 6-15 are control state
    /// (DAZ, exception masks, rounding mode and FTZ).
    pub(crate) const STATUS_FLAGS: u32 = 0x3f;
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
        // SAFETY: callers only load values read from this register, with
        // reserved bits unchanged, so LDMXCSR cannot fault.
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
mod tests {
    use super::{mxcsr, preserve};

    const FAST_MATH: u32 = mxcsr::FLUSH_TO_ZERO | mxcsr::DENORMALS_ARE_ZERO;

    /// Run on a fresh thread in the IEEE default state, as a submit worker would.
    fn on_default_thread<T: Send>(action: impl FnOnce() -> T + Send) -> T {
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
    fn load_fast_math_library() {
        mxcsr::write(mxcsr::read() | FAST_MATH);
    }

    #[test]
    fn native_code_cannot_enable_flush_to_zero_for_the_caller() {
        on_default_thread(|| {
            preserve(load_fast_math_library);
            assert_eq!(mxcsr::read() & FAST_MATH, 0);
            let subnormal = std::hint::black_box(f64::MIN_POSITIVE) / 4.0;
            assert!(subnormal > 0.0);
        });
    }

    #[test]
    fn unwinding_native_code_restores_the_environment() {
        on_default_thread(|| {
            let outcome = std::panic::catch_unwind(|| {
                preserve(|| {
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
        on_default_thread(|| {
            preserve(|| {
                let tiny = std::hint::black_box(f64::MIN_POSITIVE);
                std::hint::black_box(tiny * tiny);
            });
            // Underflow and precision flags may remain set; rounding and masks are unchanged.
            assert_eq!(
                mxcsr::read() & !mxcsr::STATUS_FLAGS,
                mxcsr::DEFAULT & !mxcsr::STATUS_FLAGS
            );
        });
    }

    #[cfg(feature = "symbolica")]
    mod observables {
        use super::super::preserve;
        use super::{load_fast_math_library, on_default_thread};
        use crate::evaluation::observables::{
            BatchContribution, Event, ObservableBundleDefinition,
        };
        use serde_json::json;

        /// Draws that fill one bin with weights whose squares are subnormal,
        /// like the low-pT Higgs bins of the 2026-12-11 NLO campaign.
        fn tiny_weight_contribution() -> BatchContribution {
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

        #[test]
        fn flush_to_zero_moments_fail_validation_on_default_threads() {
            // The failure mode guarded against: moments accumulated under FTZ/DAZ.
            let contribution = on_default_thread(|| {
                load_fast_math_library();
                tiny_weight_contribution()
            });
            let error = on_default_thread(|| contribution.validate()).unwrap_err();
            assert!(error.to_string().contains("inconsistent histogram moments"));
        }

        #[test]
        fn moments_after_loading_fast_math_code_validate_anywhere() {
            let contribution = on_default_thread(|| {
                preserve(load_fast_math_library);
                tiny_weight_contribution()
            });
            on_default_thread(|| contribution.validate()).unwrap();
        }
    }
}
