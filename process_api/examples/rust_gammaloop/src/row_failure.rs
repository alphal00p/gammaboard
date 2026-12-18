//! Rows that GammaLoop returns without a valid integrand value, and their locators.
use crate::Error;
use crate::ErrorKind;
use gammaboard_process::Row;
use gammalooprs::integrands::evaluation::{EvaluationResult, StabilityStatus};
use num::Complex;
use sha2::{Digest, Sha256};
use std::io::Write;
use tracing::warn;

/// Accepted or zeroed flagged rows logged individually per `evaluate` call; a
/// summary counts the rest.
pub(crate) const LOGGED_ACCEPTED_FAILURES: usize = 8;
const ACCEPTED_FAILURE: &str = "accepted a GammaLoop result flagged as NaN or unstable";
const UNLOGGED_FAILURES: &str =
    "accepted more GammaLoop results flagged as NaN or unstable than were logged";
const ZEROED_FAILURE: &str = "zeroed a GammaLoop result flagged as NaN or unstable";
const UNLOGGED_ZEROED_FAILURES: &str =
    "zeroed more GammaLoop results flagged as NaN or unstable than were logged";

/// Receives a plain-text copy of the accepted- or zeroed-row warnings, one line
/// per write.
pub type WarningSink = dyn Write + Send + Sync;

/// Whether `result` counts towards `count_nan_or_unstable`: GammaLoop replaced a
/// nonfinite value by zero (`is_nan`), or its final stability level failed.
pub fn is_nan_or_unstable(result: &EvaluationResult) -> bool {
    result.evaluation_metadata.is_nan
        || result
            .evaluation_metadata
            .stability_results
            .last()
            .is_some_and(|entry| matches!(entry.status, StabilityStatus::Unstable(_)))
}

/// Writes `WARN `, `line` and a newline in one call; a failed write is ignored.
fn copy_warning(sink: Option<&mut WarningSink>, line: &str) {
    if let Some(sink) = sink {
        // Best effort, like logging: a closed stream must not fail the evaluation.
        let _ = sink.write_all(format!("WARN {line}\n").as_bytes());
    }
}

/// `row=… point_sha256=…` for the input `point` at zero-based `row` of the call.
fn locator(row: usize, point: &Row<'_>) -> String {
    format!("row={row} point_sha256={}", RowFailure::point_sha256(point))
}

/// Prefixes an evaluation error of `row` with its locator; other kinds pass unchanged.
pub(crate) fn locate(mut error: Error, row: usize, point: &Row<'_>) -> Error {
    if error.kind == ErrorKind::Eval {
        error.message = format!("{}: {}", locator(row, point), error.message);
    }
    error
}

/// Counts the accepted (or, under [`FlaggedRows::Zero`], zeroed) flagged rows of
/// one `evaluate` call and logs the first ones.
#[derive(Debug, Default)]
pub(crate) struct AcceptedFailures {
    count: usize,
    /// The rows are replaced by zero instead of kept.
    zeroed: bool,
}

impl AcceptedFailures {
    /// The counter of a call whose flagged rows `flagged` handles.
    pub(crate) fn new(flagged: FlaggedRows) -> Self {
        Self {
            count: 0,
            zeroed: flagged == FlaggedRows::Zero,
        }
    }

    fn messages(&self) -> (&'static str, &'static str, &'static str) {
        if self.zeroed {
            (ZEROED_FAILURE, UNLOGGED_ZEROED_FAILURES, "zeroed_failures")
        } else {
            (ACCEPTED_FAILURE, UNLOGGED_FAILURES, "accepted_failures")
        }
    }

    /// Logs an accepted or zeroed row by its ordinal and hash only, never its
    /// coordinates.
    pub(crate) fn record(
        &mut self,
        failure: RowFailure,
        row: usize,
        point: &Row<'_>,
        sink: Option<&mut WarningSink>,
    ) {
        self.count += 1;
        if self.count > LOGGED_ACCEPTED_FAILURES {
            return;
        }
        let point_sha256 = RowFailure::point_sha256(point);
        let failure = failure.as_str();
        let (message, _, _) = self.messages();
        warn!(row, point_sha256 = %point_sha256, failure, "{message}");
        copy_warning(
            sink,
            &format!("{message} row={row} point_sha256={point_sha256} failure={failure}"),
        );
    }

    /// Counts the rows that `record` did not log.
    pub(crate) fn finish(self, sink: Option<&mut WarningSink>) {
        let count = self.count;
        if count <= LOGGED_ACCEPTED_FAILURES {
            return;
        }
        let (_, message, key) = self.messages();
        if self.zeroed {
            warn!(
                zeroed_failures = count,
                logged = LOGGED_ACCEPTED_FAILURES,
                "{message}"
            );
        } else {
            warn!(
                accepted_failures = count,
                logged = LOGGED_ACCEPTED_FAILURES,
                "{message}"
            );
        }
        copy_warning(
            sink,
            &format!("{message} {key}={count} logged={LOGGED_ACCEPTED_FAILURES}"),
        );
    }
}

/// What a call does with a finite row that GammaLoop flagged as NaN or unstable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlaggedRows {
    /// Keep the returned value and log a warning: values-only and histogram
    /// requests without [`crate::GammaLoopParams::reject_flagged_rows`].
    Accept,
    /// Fail the call: a named observable component cannot use the row.
    RejectForComponents,
    /// Fail the call because [`crate::GammaLoopParams::reject_flagged_rows`] is set.
    Reject,
    /// Replace every requested output of the row by zero and log a warning,
    /// because [`crate::GammaLoopParams::zero_flagged_rows`] is set. The
    /// diagnostics still count the row.
    Zero,
}

impl FlaggedRows {
    /// The policy of one request. Without `zero_flagged_rows`, named observable
    /// components reject flagged rows whatever the configuration, with an
    /// unchanged message. `zero_flagged_rows` applies to every request.
    pub(crate) fn new(
        named_components: bool,
        reject_flagged_rows: bool,
        zero_flagged_rows: bool,
    ) -> Self {
        if zero_flagged_rows {
            Self::Zero
        } else if named_components {
            Self::RejectForComponents
        } else if reject_flagged_rows {
            Self::Reject
        } else {
            Self::Accept
        }
    }
}

/// Why a row returned by GammaLoop is not a valid integrand value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowFailure {
    /// The projected value is NaN or infinite.
    Nonfinite,
    /// A returned smooth-reference bin is NaN or infinite. GammaLoop flags such
    /// a sample as NaN and drops its bins, so this guards that contract: every
    /// moment's histogram and component would otherwise receive the bin.
    NonfiniteSmoothBin,
    /// GammaLoop replaced a NaN or infinite part of its value by zero.
    Nan,
    /// The final stability level failed its check; GammaLoop kept its value.
    Unstable,
}

impl RowFailure {
    /// Classifies a returned `result` whose projected value is `value`. `Nan` and
    /// `Unstable` are exactly the rows counted by `count_nan_or_unstable`.
    pub(crate) fn of(result: &EvaluationResult, value: Complex<f64>) -> Option<Self> {
        if !value.re.is_finite() || !value.im.is_finite() {
            Some(Self::Nonfinite)
        } else if result.smooth_bins.as_ref().is_some_and(|smooth| {
            smooth
                .bins
                .iter()
                .any(|bin| !bin.re.0.is_finite() || !bin.im.0.is_finite())
        }) {
            Some(Self::NonfiniteSmoothBin)
        } else if !is_nan_or_unstable(result) {
            None
        } else if result.evaluation_metadata.is_nan {
            Some(Self::Nan)
        } else {
            Some(Self::Unstable)
        }
    }

    /// The error failing the call for the input `point` at zero-based `row`, or
    /// `None` if `flagged` accepts or zeroes the row. A nonfinite value or smooth
    /// bin always fails, even under [`FlaggedRows::Zero`].
    /// GammaLoop may keep events with its finite substitute, so histogram checks
    /// cannot reveal it: a named component would otherwise publish an apparently
    /// valid projection. Values-only and histogram requests keep the returned
    /// value, as counted by the diagnostics, unless configured to reject it.
    pub(crate) fn rejection(
        self,
        flagged: FlaggedRows,
        row: usize,
        point: &Row<'_>,
    ) -> Option<Error> {
        let reason = match (self, flagged) {
            (Self::Nonfinite, _) => {
                return Some(Error::eval(format!(
                    "non-finite GammaLoop integrand value ({})",
                    locator(row, point)
                )));
            }
            (Self::NonfiniteSmoothBin, _) => {
                return Some(Error::eval(format!(
                    "non-finite GammaLoop smooth-reference bin ({})",
                    locator(row, point)
                )));
            }
            (Self::Nan | Self::Unstable, FlaggedRows::Accept | FlaggedRows::Zero) => return None,
            (Self::Nan | Self::Unstable, FlaggedRows::RejectForComponents) => {
                "observable components cannot use it"
            }
            (Self::Nan | Self::Unstable, FlaggedRows::Reject) => "reject_flagged_rows is set",
        };
        Some(Error::eval(format!(
            "GammaLoop flagged its result as {} ({}); {reason}",
            self.as_str(),
            locator(row, point)
        )))
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Nonfinite => "nonfinite",
            Self::NonfiniteSmoothBin => "nonfinite_smooth_bin",
            Self::Nan => "nan",
            Self::Unstable => "unstable",
        }
    }

    /// Lowercase hexadecimal SHA-256 of `point` exactly as received. The hashed bytes
    /// are little-endian: the continuous count as `u64`, each coordinate's binary64
    /// bits, the discrete count as `u64`, each index as `i64`, then the binary64 bits
    /// of the point's total weight. See `docs/gammaloop-observables.md`.
    pub(crate) fn point_sha256(point: &Row<'_>) -> String {
        let mut hasher = Sha256::new();
        hasher.update((point.continuous.len() as u64).to_le_bytes());
        for coordinate in point.continuous {
            hasher.update(coordinate.to_le_bytes());
        }
        hasher.update((point.discrete.len() as u64).to_le_bytes());
        for index in point.discrete {
            hasher.update(index.to_le_bytes());
        }
        hasher.update(point.weight.to_le_bytes());
        format!("{:x}", hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::PointOutput;
    use crate::{GammaLoopEvaluator, diagnostics};
    use feynkit_observables::ObservableBundleDefinition;
    use gammalooprs::integrands::evaluation::StabilityResult;
    use gammalooprs::observables::SmoothObservableBins;
    use gammalooprs::settings::runtime::Precision;
    use gammalooprs::utils::F;
    use std::io::{Error as IoError, ErrorKind as IoErrorKind};
    use std::time::Duration;

    /// One owned point; [`Point::row`] borrows it as the evaluator receives it.
    struct Point {
        continuous: Vec<f64>,
        discrete: Vec<i64>,
        weight: f64,
    }

    impl Point {
        fn new(continuous: Vec<f64>, discrete: Vec<i64>, weight: f64) -> Self {
            Self {
                continuous,
                discrete,
                weight,
            }
        }

        fn row(&self) -> Row<'_> {
            Row {
                discrete: &self.discrete,
                continuous: &self.continuous,
                weight: self.weight,
            }
        }
    }

    /// Python's standard library gives the same digest for a view of a three-view group:
    /// `w = 1.0; w *= 0.3; w *= 1 / 3` and
    /// `hashlib.sha256(struct.pack("<Q4dQ3qd", 4, -0.0, 0.1, 0.75, 5e-324, 3, 1, 258, -3, w))`.
    #[test]
    fn invalid_row_hash_matches_python_canonical_bytes() {
        // The total weight is the product of the weight factors from the left, starting at 1.
        let weight = [0.3, 1.0 / 3.0]
            .iter()
            .fold(1.0, |total, factor| total * factor);
        let mut point = Point::new(
            vec![-0.0, 0.1, 0.75, f64::from_bits(1)],
            vec![1, 258, -3],
            weight,
        );
        // The rounded product W × (1/n) is one ulp below 0.1.
        assert_eq!(point.weight.to_bits(), 0x3fb9_9999_9999_9999);
        assert_eq!(
            RowFailure::point_sha256(&point.row()),
            "349960a705dd570b2f3a3ca1142ee85a77d598de5cf4434d44f0f5478b754dd7"
        );
        point.continuous[0] = 0.0;
        assert_eq!(
            RowFailure::point_sha256(&point.row()),
            "53d00f03ba9e05196b5032ae2d3a817a722f9ed86e0aab9e8925c07498d724b9"
        );
    }

    fn with_stability(statuses: &[StabilityStatus]) -> EvaluationResult {
        let mut result = EvaluationResult::zero();
        result.evaluation_metadata.stability_results = statuses
            .iter()
            .map(|status| StabilityResult {
                precision: Precision::Double,
                representation: Default::default(),
                estimated_relative_accuracy: None,
                estimated_decimal_digits: None,
                status: status.clone(),
                total_time: Duration::ZERO,
            })
            .collect();
        result
    }

    #[test]
    fn flagged_rows_fail_named_components_or_strict_calls_and_nonfinite_rows_always_fail() {
        let classify = |result: &EvaluationResult| {
            RowFailure::of(result, GammaLoopEvaluator::project_result_value(result))
        };
        let ordinary = EvaluationResult::zero();
        let mut nonzero = EvaluationResult::zero();
        nonzero.integrand_result.re = F(-2.5);
        nonzero.parameterization_jacobian = Some(F(0.5));
        assert_eq!(classify(&nonzero), None);
        // GammaLoop's finite substitute for a nonfinite value.
        let mut nan = EvaluationResult::zero();
        nan.evaluation_metadata.is_nan = true;
        let unstable = with_stability(&[StabilityStatus::Stable(2), StabilityStatus::Unstable(2)]);
        // An escalation whose final level passes is valid.
        let recovered = with_stability(&[StabilityStatus::Unstable(2), StabilityStatus::Stable(2)]);
        let mut overflow = EvaluationResult::zero();
        overflow.integrand_result.re = F(1.0);
        overflow.parameterization_jacobian = Some(F(f64::INFINITY));
        assert_eq!(classify(&ordinary), None);
        assert_eq!(classify(&recovered), None);
        assert_eq!(classify(&nan), Some(RowFailure::Nan));
        assert_eq!(classify(&unstable), Some(RowFailure::Unstable));
        assert_eq!(classify(&overflow), Some(RowFailure::Nonfinite));
        let mut flagged_overflow = overflow.clone();
        flagged_overflow.evaluation_metadata.is_nan = true;
        assert_eq!(classify(&flagged_overflow), Some(RowFailure::Nonfinite));
        // Smooth-reference moments: a finite primary bin cannot certify the others.
        let mut moments = EvaluationResult::zero();
        moments.integrand_result.re = F(1.0);
        moments.smooth_bins = Some(SmoothObservableBins {
            observable: "moments".into(),
            // M0, M1, M2, underflow, overflow.
            bins: vec![moments.integrand_result; 5],
        });
        assert_eq!(classify(&moments), None);
        for (index, imaginary, bad) in [(1, false, f64::NAN), (2, true, f64::INFINITY)] {
            let mut broken = moments.clone();
            let bin = &mut broken.smooth_bins.as_mut().unwrap().bins[index];
            if imaginary { &mut bin.im } else { &mut bin.re }.0 = bad;
            assert_eq!(classify(&broken), Some(RowFailure::NonfiniteSmoothBin));
            // Even a flagged row may not carry it into the histograms.
            broken.evaluation_metadata.is_nan = true;
            assert_eq!(classify(&broken), Some(RowFailure::NonfiniteSmoothBin));
        }
        // GammaLoop's own NaN flag for a nonfinite moment drops the bins.
        let mut flagged_moments = moments.clone();
        flagged_moments.smooth_bins = None;
        flagged_moments.evaluation_metadata.is_nan = true;
        assert_eq!(classify(&flagged_moments), Some(RowFailure::Nan));

        // The flagged rows are exactly those that the diagnostics count.
        let counts = [ordinary, nan, unstable, recovered]
            .iter()
            .map(diagnostics)
            .fold((0, 0), |(nan, flagged), row| {
                (nan + row.count_nan, flagged + row.count_nan_or_unstable)
            });
        assert_eq!(counts, (1, 2));

        // Without zero_flagged_rows, named components always reject; the
        // configuration only adds strict calls.
        assert_eq!(FlaggedRows::new(false, false, false), FlaggedRows::Accept);
        assert_eq!(FlaggedRows::new(false, true, false), FlaggedRows::Reject);
        for strict in [false, true] {
            assert_eq!(
                FlaggedRows::new(true, strict, false),
                FlaggedRows::RejectForComponents
            );
        }
        // zero_flagged_rows takes precedence for every request.
        for named_components in [false, true] {
            for strict in [false, true] {
                assert_eq!(
                    FlaggedRows::new(named_components, strict, true),
                    FlaggedRows::Zero
                );
            }
        }
        // By default values-only and histogram requests keep the returned row, and
        // zero_flagged_rows replaces it.
        let point = Point::new(vec![0.5], vec![], 1.0);
        for failure in [RowFailure::Nan, RowFailure::Unstable] {
            for flagged in [FlaggedRows::Accept, FlaggedRows::Zero] {
                assert!(
                    failure.rejection(flagged, 0, &point.row()).is_none(),
                    "{failure:?} {flagged:?}"
                );
            }
            for flagged in [FlaggedRows::RejectForComponents, FlaggedRows::Reject] {
                assert!(
                    failure.rejection(flagged, 0, &point.row()).is_some(),
                    "{failure:?} {flagged:?}"
                );
            }
        }
        for flagged in [
            FlaggedRows::Accept,
            FlaggedRows::RejectForComponents,
            FlaggedRows::Reject,
            FlaggedRows::Zero,
        ] {
            for failure in [RowFailure::Nonfinite, RowFailure::NonfiniteSmoothBin] {
                assert!(failure.rejection(flagged, 0, &point.row()).is_some());
            }
        }
    }

    #[test]
    fn rejected_rows_report_their_row_hash_and_reason_but_not_coordinates() {
        let point = Point::new(vec![0.25, -0.0], vec![2], 1.5);
        let locator = format!(
            "row=7 point_sha256={}",
            RowFailure::point_sha256(&point.row())
        );
        let components = "; observable components cannot use it";
        let strict = "; reject_flagged_rows is set";
        for (failure, flagged, cause, reason) in [
            (
                RowFailure::Nan,
                FlaggedRows::RejectForComponents,
                "GammaLoop flagged its result as nan",
                components,
            ),
            (
                RowFailure::Unstable,
                FlaggedRows::RejectForComponents,
                "GammaLoop flagged its result as unstable",
                components,
            ),
            (
                RowFailure::Nan,
                FlaggedRows::Reject,
                "GammaLoop flagged its result as nan",
                strict,
            ),
            (
                RowFailure::Unstable,
                FlaggedRows::Reject,
                "GammaLoop flagged its result as unstable",
                strict,
            ),
            (
                RowFailure::Nonfinite,
                FlaggedRows::Accept,
                "non-finite GammaLoop integrand value",
                ")",
            ),
            (
                RowFailure::Nonfinite,
                FlaggedRows::Reject,
                "non-finite GammaLoop integrand value",
                ")",
            ),
            (
                RowFailure::NonfiniteSmoothBin,
                FlaggedRows::Accept,
                "non-finite GammaLoop smooth-reference bin",
                ")",
            ),
            (
                RowFailure::NonfiniteSmoothBin,
                FlaggedRows::Reject,
                "non-finite GammaLoop smooth-reference bin",
                ")",
            ),
            (
                RowFailure::Nonfinite,
                FlaggedRows::Zero,
                "non-finite GammaLoop integrand value",
                ")",
            ),
            (
                RowFailure::NonfiniteSmoothBin,
                FlaggedRows::Zero,
                "non-finite GammaLoop smooth-reference bin",
                ")",
            ),
        ] {
            let error = failure.rejection(flagged, 7, &point.row()).unwrap();
            assert_eq!(error.kind, ErrorKind::Eval);
            let message = error.to_string();
            assert!(message.contains(cause), "{message}");
            assert!(message.contains(&locator), "{message}");
            assert!(message.ends_with(reason), "{message}");
            assert_eq!(message.matches("point_sha256=").count(), 1);
            assert!(
                !message.contains("0.25") && !message.contains("1.5"),
                "{message}"
            );
        }
    }

    /// A sink whose stream is closed.
    struct ClosedSink;

    impl Write for ClosedSink {
        fn write(&mut self, _: &[u8]) -> Result<usize, IoError> {
            Err(IoErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> Result<(), IoError> {
            Err(IoErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn accepted_rows_copy_capped_locators_and_their_count_to_the_sink() {
        let points = (0..10_u32)
            .map(|row| Point::new(vec![0.25 + f64::from(row), -0.0], vec![2], 1.5))
            .collect::<Vec<_>>();
        let mut sink = Vec::new();
        let mut accepted = AcceptedFailures::new(FlaggedRows::Accept);
        for (row, point) in points.iter().enumerate() {
            let failure = if row % 2 == 0 {
                RowFailure::Nan
            } else {
                RowFailure::Unstable
            };
            // Rows of a call need not be consecutive.
            accepted.record(failure, 2 * row + 1, &point.row(), Some(&mut sink));
        }
        accepted.finish(Some(&mut sink));

        let mut expected = points[..LOGGED_ACCEPTED_FAILURES]
            .iter()
            .enumerate()
            .map(|(row, point)| {
                format!(
                    "WARN accepted a GammaLoop result flagged as NaN or unstable row={} \
                     point_sha256={} failure={}\n",
                    2 * row + 1,
                    RowFailure::point_sha256(&point.row()),
                    ["nan", "unstable"][row % 2]
                )
            })
            .collect::<String>();
        expected.push_str(
            "WARN accepted more GammaLoop results flagged as NaN or unstable than were logged \
             accepted_failures=10 logged=8\n",
        );
        let copied = String::from_utf8(sink).unwrap();
        assert_eq!(copied, expected);
        assert!(
            !copied.contains("0.25") && !copied.contains("1.5"),
            "{copied}"
        );

        // Up to the cap there is no summary.
        let mut sink = Vec::new();
        let mut accepted = AcceptedFailures::new(FlaggedRows::Accept);
        for point in &points[..LOGGED_ACCEPTED_FAILURES] {
            accepted.record(RowFailure::Nan, 0, &point.row(), Some(&mut sink));
        }
        accepted.finish(Some(&mut sink));
        assert_eq!(
            String::from_utf8(sink).unwrap().lines().count(),
            LOGGED_ACCEPTED_FAILURES
        );

        // Without a sink, or with a closed one, the warnings are only logged.
        for mut sink in [None, Some(&mut ClosedSink as &mut WarningSink)] {
            let mut accepted = AcceptedFailures::new(FlaggedRows::Accept);
            for point in &points {
                accepted.record(RowFailure::Unstable, 0, &point.row(), sink.as_deref_mut());
            }
            accepted.finish(sink);
        }
    }

    #[test]
    fn zeroed_rows_copy_capped_locators_and_their_count_to_the_sink() {
        let points = (0..10_u32)
            .map(|row| Point::new(vec![0.25 + f64::from(row), -0.0], vec![2], 1.5))
            .collect::<Vec<_>>();
        let mut sink = Vec::new();
        let mut zeroed = AcceptedFailures::new(FlaggedRows::Zero);
        for (row, point) in points.iter().enumerate() {
            let failure = [RowFailure::Nan, RowFailure::Unstable][row % 2];
            zeroed.record(failure, row, &point.row(), Some(&mut sink));
        }
        zeroed.finish(Some(&mut sink));
        let mut expected = points[..LOGGED_ACCEPTED_FAILURES]
            .iter()
            .enumerate()
            .map(|(row, point)| {
                format!(
                    "WARN zeroed a GammaLoop result flagged as NaN or unstable row={row} \
                     point_sha256={} failure={}\n",
                    RowFailure::point_sha256(&point.row()),
                    ["nan", "unstable"][row % 2]
                )
            })
            .collect::<String>();
        expected.push_str(
            "WARN zeroed more GammaLoop results flagged as NaN or unstable than were logged \
             zeroed_failures=10 logged=8\n",
        );
        assert_eq!(String::from_utf8(sink).unwrap(), expected);
        // Only the zeroing policy changes the wording.
        for flagged in [
            FlaggedRows::Accept,
            FlaggedRows::RejectForComponents,
            FlaggedRows::Reject,
        ] {
            let mut sink = Vec::new();
            let mut accepted = AcceptedFailures::new(flagged);
            accepted.record(RowFailure::Nan, 0, &points[0].row(), Some(&mut sink));
            assert!(
                String::from_utf8(sink)
                    .unwrap()
                    .starts_with(&format!("WARN {ACCEPTED_FAILURE} row=0 ")),
                "{flagged:?}"
            );
        }
    }

    /// A two-bin continuous `b` and a three-bin discrete `c`.
    fn zeroing_definition() -> ObservableBundleDefinition {
        ObservableBundleDefinition::new(
            &serde_json::from_value(serde_json::json!({
                "quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"},
                    "id":{"type":"graph_id"}},
                "observables":{
                    "b":{"quantity":"x","x_min":-1.,"x_max":1.,"n_bins":2},
                    "c":{"quantity":"id","kind":"discrete",
                        "domain":{"type":"explicit_range","min":0,"max":2}}}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn zeroed_rows_emit_zero_outputs_counted_diagnostics_and_an_empty_draw() {
        let definition = zeroing_definition();
        let mut nan = EvaluationResult::zero();
        nan.evaluation_metadata.is_nan = true;
        nan.parameterization_jacobian = Some(F(0.75));
        let mut unstable =
            with_stability(&[StabilityStatus::Stable(2), StabilityStatus::Unstable(2)]);
        // An unstable row keeps GammaLoop's inaccurate value and smooth bins.
        unstable.integrand_result.re = F(-3.5);
        unstable.integrand_result.im = F(2.0);
        unstable.parameterization_jacobian = Some(F(2.0));
        unstable.smooth_bins = Some(SmoothObservableBins {
            observable: "moments".into(),
            bins: vec![unstable.integrand_result; 5],
        });
        for (result, failure, count_nan) in [
            (nan, RowFailure::Nan, 1),
            (unstable, RowFailure::Unstable, 0),
        ] {
            assert_eq!(
                RowFailure::of(&result, GammaLoopEvaluator::project_result_value(&result)),
                Some(failure)
            );
            let jacobian = result.parameterization_jacobian.map(|j| j.0);
            // real, imag and two named components, without observables.
            let values_only = PointOutput::zeroed(4, &result, None).unwrap();
            assert_eq!(values_only.values, [0.0; 4]);
            assert!(values_only.observable.is_none());

            let sample = PointOutput::zeroed(4, &result, Some(&definition)).unwrap();
            assert_eq!(sample.values, [0.0; 4]);
            let details = sample.details();
            assert_eq!(
                (details.integrand_value_re, details.integrand_value_im),
                (0.0, 0.0)
            );
            assert_eq!(details.parameterization_jacobian, jacobian);
            // The diagnostics still count the row.
            let diagnostics = sample.diagnostics();
            assert_eq!(diagnostics.count_total, 1);
            assert_eq!(diagnostics.count_nan_or_unstable, 1);
            assert_eq!(diagnostics.count_nan, count_nan);
            // One empty draw: every histogram counts it without a fill.
            let (shared, contribution) = sample.observable.unwrap();
            assert_eq!(shared, &definition);
            assert!(contribution.histograms().is_empty());
            contribution.validate(&definition).unwrap();
            let mut worker = definition.worker();
            worker.accumulate_contribution(&contribution).unwrap();
            let snapshot = worker.snapshot_bundle().unwrap();
            assert_eq!(snapshot.histograms.len(), 2);
            for histogram in snapshot.histograms.values() {
                assert_eq!(histogram.sample_count, 1);
                let filled = serde_json::to_value(histogram).unwrap();
                for bin in filled["bins"].as_array().unwrap() {
                    assert_eq!(bin["sum_weights"], serde_json::json!(0.0), "{bin}");
                }
            }
        }
    }

    #[test]
    fn zeroed_draw_merges_cleanly_with_full_covariance_workers() {
        use feynkit_observables::{
            BinContribution, HistogramSample, HistogramStatisticsSnapshot, ObservableSample,
        };

        let definition = ObservableBundleDefinition::new(
            &serde_json::from_value(serde_json::json!({
                "quantities":{"id":{"type":"graph_id"}},
                "observables":{
                    "m":{"quantity":"id","kind":"discrete",
                        "domain":{"type":"explicit_range","min":0,"max":1},
                        "covariance":{"type":"full"}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let mut unstable =
            with_stability(&[StabilityStatus::Stable(2), StabilityStatus::Unstable(2)]);
        unstable.integrand_result.re = F(99.0);
        let (_, zeroed) = PointOutput::zeroed(1, &unstable, Some(&definition))
            .unwrap()
            .observable
            .unwrap();

        // Worker 1 sees a filled draw (b0=2, b1=4) then a zeroed draw (b0=0, b1=0);
        // Worker 2 sees a filled draw (b0=1, b1=5). Merging must match exact 3-draw stats.
        let fill = |w0: f64, w1: f64| {
            ObservableSample::new(
                &definition,
                vec![HistogramSample {
                    observable_index: 0,
                    bins: vec![
                        BinContribution {
                            index: 0,
                            weight: w0,
                            entry_count: 1,
                            mitigated_fill_count: 0,
                        },
                        BinContribution {
                            index: 1,
                            weight: w1,
                            entry_count: 1,
                            mitigated_fill_count: 0,
                        },
                    ],
                    statistics: HistogramStatisticsSnapshot {
                        in_range_entry_count: 2,
                        ..Default::default()
                    },
                }],
            )
            .unwrap()
        };
        let mut worker_a = definition.worker();
        worker_a.accumulate_contribution(&fill(2.0, 4.0)).unwrap();
        worker_a.accumulate_contribution(&zeroed).unwrap();
        let mut worker_b = definition.worker();
        worker_b.accumulate_contribution(&fill(1.0, 5.0)).unwrap();

        let mut receiver = definition.worker();
        receiver.merge_delta(&worker_a.take_delta()).unwrap();
        receiver.merge_delta(&worker_b.take_delta()).unwrap();
        let snapshot = receiver.snapshot_bundle().unwrap();
        let histogram = &snapshot.histograms["m"];
        assert_eq!(histogram.sample_count, 3);
        // Draws: (2, 4), (0, 0), (1, 5) => means (1, 3), centered sums (2, 14, cross=4).
        // Sample-mean variances/covariance divide by N*(N-1) = 6.
        assert!((histogram.bins[0].sum_weights - 3.0).abs() < 1e-12);
        assert!((histogram.bins[1].sum_weights - 9.0).abs() < 1e-12);
        assert!((histogram.variance(0).unwrap() - 2.0 / 6.0).abs() < 1e-12);
        assert!((histogram.variance(1).unwrap() - 14.0 / 6.0).abs() < 1e-12);
        assert!((histogram.covariance(0, 1).unwrap() - 4.0 / 6.0).abs() < 1e-12);
        let total = histogram.integral(0..2).unwrap();
        assert!((total.mean.unwrap() - 4.0).abs() < 1e-12);
        assert!((total.error.unwrap() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn propagated_evaluation_errors_are_located_once_and_keep_their_kind() {
        let point = Point::new(vec![0.25, -0.0], vec![2], 1.5);
        let cause = "evaluate_sample failed: sampling reconstruction failed";
        let located = locate(Error::eval(cause), 7, &point.row());
        assert_eq!(located.kind, ErrorKind::Eval);
        assert_eq!(
            located.message,
            format!(
                "row=7 point_sha256={}: {cause}",
                RowFailure::point_sha256(&point.row())
            )
        );
        assert_eq!(located.message.matches("point_sha256=").count(), 1);
        assert!(!located.message.contains("0.25") && !located.message.contains("1.5"));
        let other = locate(Error::invalid_input(cause), 7, &point.row());
        assert_eq!(
            (other.kind, other.message.as_str()),
            (ErrorKind::InvalidInput, cause)
        );
    }
}
