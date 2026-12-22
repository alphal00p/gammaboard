//! Check scalar binary64 arithmetic on the thread about to start a worker.
//! This check also builds independently with `rustc --edition 2024 --test`.

use std::{error, fmt, hint::black_box};

// Full-significand operands that gave intermittently wrong answers in production.
// The final column is the result in round-to-nearest mode. Tests prove the
// rounding with integer arithmetic. No subnormal inputs or results are used.
const DIVISIONS: [[u64; 3]; 3] = [
    [0x4036e84de2e2c857, 0xbfbb9244cd9abb94, 0xc06a96416660af1b],
    [0x40651ae203b4c482, 0x4068a46cbfbcdd32, 0x3feb68149e12c3d1],
    [0x3fa5ee5decef8de5, 0xc055def0f0ece71e, 0xbf400b48f23e087f],
];
const ROOTS: [[u64; 2]; 3] = [
    [0x401431cbef53bc09, 0x4001f9aedcd466a3],
    [0x402981dfd0b0230c, 0x400c91df584e4c6e],
    [0x406801ce49c851c2, 0x402bb785ca4b61c8],
];

#[derive(Debug)]
pub(crate) struct Mismatch {
    operation: &'static str,
    operands: [u64; 2],
    expected: u64,
    actual: u64,
}

impl error::Error for Mismatch {}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Report raw bits so formatting does not rely on working arithmetic.
        write!(
            f,
            "binary64 arithmetic preflight failed in {}({:#018x}",
            self.operation, self.operands[0]
        )?;
        if self.operands[1] != 0 {
            write!(f, ", {:#018x}", self.operands[1])?;
        }
        write!(
            f,
            "), expected {:#018x}, got {:#018x}",
            self.expected, self.actual
        )
    }
}

fn check(
    operation: &'static str,
    operands: [u64; 2],
    expected: u64,
    actual: f64,
) -> Result<(), Mismatch> {
    let actual = black_box(actual).to_bits();
    if actual != expected {
        return Err(Mismatch {
            operation,
            operands,
            expected,
            actual,
        });
    }
    Ok(())
}

pub(crate) fn preflight() -> Result<(), Mismatch> {
    // Hide inputs and results from the optimizer on every repetition. Even
    // repeated evaluations on the same core can return different answers.
    for _ in 0..128 {
        for [a, b, q] in DIVISIONS {
            let [x, y] = black_box([a, b]).map(f64::from_bits);
            check("division", [a, b], q, x / y)?;
        }
        for [a, s] in ROOTS {
            check(
                "square root",
                [a, 0],
                s,
                f64::from_bits(black_box(a)).sqrt(),
            )?;
        }
    }

    // Also vary mantissas. Each integer has at most 26 bits, so all products,
    // squares and a*b+1 are exact. Build the reference with integer operations.
    for i in 1..=4096_u64 {
        let a = (i * 15_485_863) % (1 << 26);
        let b = (i * 32_452_843) % (1 << 26);
        let [x, y, product, square] = black_box([a, b, a * b, a * a]).map(|v| v as f64);
        let args = [x.to_bits(), y.to_bits()];
        check("multiplication", args, ((a * b) as f64).to_bits(), x * y)?;
        check(
            "multiply-add with 1",
            args,
            ((a * b + 1) as f64).to_bits(),
            x.mul_add(y, black_box(1.0)),
        )?;
        check(
            "division",
            [product.to_bits(), y.to_bits()],
            (a as f64).to_bits(),
            product / y,
        )?;
        check(
            "square root",
            [square.to_bits(), 0],
            (a as f64).to_bits(),
            square.sqrt(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_arithmetic_passes() {
        if let Err(error) = preflight() {
            panic!("{error}");
        }
    }

    #[test]
    fn observed_faults_and_one_bit_errors_are_rejected() {
        let [a, b, q] = DIVISIONS[0];
        let [x, s] = ROOTS[0];
        for (op, args, expected, observed) in [
            ("division", [a, b], q, 0xc06a923f6ae64ffa),
            ("square root", [x, 0], s, 0x4001f9ae9c956917),
        ] {
            for bits in [observed, expected ^ 1] {
                let err = check(op, args, expected, f64::from_bits(bits)).unwrap_err();
                assert_eq!(err.operation, op);
                let message = err.to_string();
                for k in [args[0], expected, bits] {
                    assert!(message.contains(&format!("{k:#018x}")));
                }
            }
        }
    }

    // Return |x| = m * 2^e, for normal binary64 x.
    fn parts(bits: u64) -> (i128, i32) {
        let exponent = ((bits >> 52) & 0x7ff) as i32;
        assert!((1..2047).contains(&exponent));
        let one = 1_u64 << 52;
        (i128::from(one | (bits & (one - 1))), exponent - 1075)
    }

    #[test]
    fn table_results_lie_strictly_between_rounding_midpoints() {
        for [a, b, q] in DIVISIONS {
            assert_eq!((a ^ b ^ q) >> 63, 0);
            let [(ma, ea), (mb, eb), (mq, eq)] = [a, b, q].map(parts);
            assert!(mq > 1 << 52); // Equal spacings around q.
            let residual = (ma << (ea - eb - eq)) - mb * mq;
            assert!(2 * residual.abs() < mb);
        }
        for [x, s] in ROOTS {
            assert_eq!((x | s) >> 63, 0);
            let [(mx, ex), (ms, es)] = [x, s].map(parts);
            assert!(ms > 1 << 52);
            // Square the lower and upper rounding midpoints in units of half an ulp.
            let scaled = mx << (ex - 2 * es + 2);
            assert!((2 * ms - 1).pow(2) < scaled && scaled < (2 * ms + 1).pow(2));
        }
    }
}
