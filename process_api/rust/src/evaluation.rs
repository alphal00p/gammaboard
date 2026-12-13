//! The selected-output evaluator contract `gammaboard-evaluation-v4`.
//!
//! An evaluator declares its channels once in an [`EvaluatorDescriptor`]. Each
//! call then selects components and channels through an [`EvaluationRequest`].

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{ensure, Domain, Error, Result};

pub const EVALUATION_PROTOCOL: &str = "gammaboard-evaluation-v4";

/// How GammaBoard forms a scalar training value from an evaluator's components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScalarProjection {
    Real,
    Imag,
    Abs,
    AbsSq,
    /// A named real component.
    Component(String),
}

/// The channels an evaluator can provide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluatorDescriptor {
    pub domain: Domain,
    /// Ordered, unique component names.
    pub components: Vec<String>,
    #[serde(default)]
    pub observables: bool,
    #[serde(default)]
    pub details: bool,
    #[serde(default)]
    pub diagnostics: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scalar_projection: Option<ScalarProjection>,
    /// Optional FeynKit observable definition for sparse samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observable_schema: Option<Value>,
}

impl EvaluatorDescriptor {
    /// A descriptor that only returns numerical components.
    pub fn values<S: Into<String>>(
        domain: Domain,
        components: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            domain,
            components: components.into_iter().map(Into::into).collect(),
            observables: false,
            details: false,
            diagnostics: false,
            scalar_projection: None,
            observable_schema: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.domain.validate().map_err(Error::msg)?;
        ensure!(
            unique_names(&self.components),
            "descriptor components must be nonempty and unique"
        );
        let has = |name: &str| self.components.iter().any(|c| c == name);
        match &self.scalar_projection {
            None => {}
            Some(ScalarProjection::Component(name)) => {
                ensure!(
                    has(name),
                    "scalar projection names unknown component '{name}'"
                )
            }
            Some(_) => ensure!(
                has("real") && has("imag"),
                "scalar projection requires real/imag components"
            ),
        }
        Ok(())
    }
}

fn unique_names(names: &[String]) -> bool {
    !names.is_empty()
        && names.iter().all(|name| !name.trim().is_empty())
        && names
            .iter()
            .enumerate()
            .all(|(index, name)| !names[..index].contains(name))
}

/// The components and channels one `evaluate` call must return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationRequest {
    pub components: Vec<String>,
    #[serde(default)]
    pub observables: bool,
    #[serde(default)]
    pub details: bool,
    #[serde(default)]
    pub diagnostics: bool,
}

impl EvaluationRequest {
    pub fn values<S: Into<String>>(components: impl IntoIterator<Item = S>) -> Self {
        Self {
            components: components.into_iter().map(Into::into).collect(),
            observables: false,
            details: false,
            diagnostics: false,
        }
    }

    pub fn validate(&self, descriptor: &EvaluatorDescriptor) -> Result<()> {
        ensure!(
            unique_names(&self.components)
                && self
                    .components
                    .iter()
                    .all(|name| descriptor.components.contains(name)),
            "unsupported evaluation components"
        );
        for (name, requested, available) in [
            ("observables", self.observables, descriptor.observables),
            ("details", self.details, descriptor.details),
            ("diagnostics", self.diagnostics, descriptor.diagnostics),
        ] {
            ensure!(
                !requested || available,
                "unsupported evaluation channel: {name}"
            );
        }
        Ok(())
    }
}

/// The raw integrand behind one value, before any parameterization Jacobian.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SampleDetails {
    pub integrand_value_re: f64,
    pub integrand_value_im: f64,
    pub parameterization_jacobian: Option<f64>,
}

/// Per-sample evaluator counters and timings. `count_total` is always one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleDiagnostics {
    pub count_total: i64,
    pub count_double_precision: i64,
    pub count_quad_precision: i64,
    pub count_arb_precision: i64,
    pub count_nan: i64,
    pub count_nan_or_unstable: i64,
    pub count_loop_momenta_escalated: i64,
    pub total_generated_events: i64,
    pub total_accepted_events: i64,
    pub total_eval_time_ms: f64,
    pub total_integrand_eval_time_ms: f64,
    pub total_evaluator_eval_time_ms: f64,
    pub total_parameterization_time_ms: f64,
    pub total_event_processing_time_ms: f64,
    /// Absent means not measured; zero means measured zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_canonical_sampling_preparation_time_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_canonical_physical_preparation_time_ms: Option<f64>,
}

impl Default for SampleDiagnostics {
    /// One double-precision evaluation with no measured timings.
    fn default() -> Self {
        Self {
            count_total: 1,
            count_double_precision: 1,
            count_quad_precision: 0,
            count_arb_precision: 0,
            count_nan: 0,
            count_nan_or_unstable: 0,
            count_loop_momenta_escalated: 0,
            total_generated_events: 0,
            total_accepted_events: 0,
            total_eval_time_ms: 0.0,
            total_integrand_eval_time_ms: 0.0,
            total_evaluator_eval_time_ms: 0.0,
            total_parameterization_time_ms: 0.0,
            total_event_processing_time_ms: 0.0,
            total_canonical_sampling_preparation_time_ms: None,
            total_canonical_physical_preparation_time_ms: None,
        }
    }
}

impl SampleDiagnostics {
    /// The wire order of the counters, mandatory timings and optional timings.
    pub fn fields(&self) -> ([i64; 9], [f64; 5], [Option<f64>; 2]) {
        (
            [
                self.count_total,
                self.count_double_precision,
                self.count_quad_precision,
                self.count_arb_precision,
                self.count_nan,
                self.count_nan_or_unstable,
                self.count_loop_momenta_escalated,
                self.total_generated_events,
                self.total_accepted_events,
            ],
            [
                self.total_eval_time_ms,
                self.total_integrand_eval_time_ms,
                self.total_evaluator_eval_time_ms,
                self.total_parameterization_time_ms,
                self.total_event_processing_time_ms,
            ],
            [
                self.total_canonical_sampling_preparation_time_ms,
                self.total_canonical_physical_preparation_time_ms,
            ],
        )
    }

    fn validate(&self) -> Result<()> {
        let (counts, times, optional) = self.fields();
        ensure!(
            self.count_total == 1,
            "diagnostics must describe one sample"
        );
        ensure!(
            counts.iter().all(|count| *count >= 0),
            "negative diagnostic counter"
        );
        ensure!(
            times
                .iter()
                .chain(optional.iter().flatten())
                .all(|time| time.is_finite() && *time >= 0.0),
            "diagnostic timings must be finite and nonnegative"
        );
        Ok(())
    }
}

/// Per-sample observable output, in exactly one representation.
#[derive(Debug, Clone, PartialEq)]
pub enum Observables {
    /// One unweighted FeynKit snapshot bundle per sample, each with
    /// `sample_count = 1`. GammaBoard validates the bundle and applies weights.
    Snapshots(Vec<Value>),
    /// One already-weighted `ObservableSample::to_bytes()` contribution per
    /// sample, sharing one definition.
    Samples {
        definition: Value,
        samples: Vec<Vec<u8>>,
    },
}

impl Observables {
    fn len(&self) -> usize {
        match self {
            Self::Snapshots(rows) => rows.len(),
            Self::Samples { samples, .. } => samples.len(),
        }
    }
}

/// One output per input sample, in input order, before host weighting.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EvaluationBatch {
    /// `N × C` finite values, sample-major, in the request's component order.
    pub values: Vec<f64>,
    pub observables: Option<Observables>,
    pub details: Option<Vec<SampleDetails>>,
    pub diagnostics: Option<Vec<SampleDiagnostics>>,
}

impl EvaluationBatch {
    pub fn values(values: Vec<f64>) -> Self {
        Self {
            values,
            ..Default::default()
        }
    }

    /// Check the batch against what `request` asked for `nr_samples` inputs.
    pub fn validate(&self, request: &EvaluationRequest, nr_samples: usize) -> Result<()> {
        let width = request.components.len();
        ensure!(
            Some(self.values.len()) == nr_samples.checked_mul(width),
            "evaluator returned {} values, expected {nr_samples} samples of {width} components",
            self.values.len()
        );
        if let Some(index) = self.values.iter().position(|value| !value.is_finite()) {
            return Err(Error::msg(format!(
                "sample {}, component '{}': evaluator returned a non-finite value",
                index / width,
                request.components[index % width]
            )));
        }
        for (name, requested, rows) in [
            (
                "observables",
                request.observables,
                self.observables.as_ref().map(Observables::len),
            ),
            (
                "details",
                request.details,
                self.details.as_ref().map(Vec::len),
            ),
            (
                "diagnostics",
                request.diagnostics,
                self.diagnostics.as_ref().map(Vec::len),
            ),
        ] {
            ensure!(
                !requested || rows == Some(nr_samples),
                "missing or invalid per-sample {name}"
            );
        }
        if let (true, Some(details)) = (request.details, &self.details) {
            ensure!(
                details.iter().all(|d| d.integrand_value_re.is_finite()
                    && d.integrand_value_im.is_finite()
                    && d.parameterization_jacobian.is_none_or(f64::is_finite)),
                "non-finite evaluation details"
            );
        }
        if let (true, Some(diagnostics)) = (request.diagnostics, &self.diagnostics) {
            diagnostics
                .iter()
                .try_for_each(SampleDiagnostics::validate)?;
        }
        Ok(())
    }
}

/// Serializes responses; remembers whether the sparse definition was sent.
#[derive(Debug, Default)]
pub struct EvaluationEncoder {
    definition: Option<Value>,
    definition_sent: bool,
}

impl EvaluationEncoder {
    /// The response: JSON result fields and the binary block of sample rows.
    pub fn encode(
        &mut self,
        batch: &EvaluationBatch,
        request: &EvaluationRequest,
        nr_samples: usize,
    ) -> Result<(Value, Vec<u8>)> {
        batch.validate(request, nr_samples)?;
        let width = request.components.len();
        let observables = batch.observables.as_ref().filter(|_| request.observables);
        if let Some(Observables::Samples { definition, .. }) = observables {
            ensure!(
                self.definition
                    .as_ref()
                    .is_none_or(|known| known == definition),
                "observable definition changed"
            );
        }
        let mut out = Vec::with_capacity(batch.values.len() * 8);
        for index in 0..nr_samples {
            crate::batch::extend_f64(&mut out, &batch.values[index * width..(index + 1) * width]);
            if let Some(observables) = observables {
                let (tag, payload) = match observables {
                    Observables::Snapshots(rows) => (0, serde_json::to_vec(&rows[index])?),
                    Observables::Samples { samples, .. } => (1, samples[index].clone()),
                };
                let length = u32::try_from(payload.len())
                    .map_err(|_| Error::msg("observable frame too large"))?;
                out.push(tag);
                out.extend(length.to_le_bytes());
                out.extend(payload);
            }
            if let (true, Some(details)) = (request.details, &batch.details) {
                let d = &details[index];
                crate::batch::extend_f64(&mut out, &[d.integrand_value_re, d.integrand_value_im]);
                optional_f64(&mut out, d.parameterization_jacobian);
            }
            if let (true, Some(diagnostics)) = (request.diagnostics, &batch.diagnostics) {
                let (counts, times, optional) = diagnostics[index].fields();
                out.extend(counts.iter().flat_map(|count| count.to_le_bytes()));
                crate::batch::extend_f64(&mut out, &times);
                optional
                    .iter()
                    .for_each(|time| optional_f64(&mut out, *time));
            }
        }
        // Record the definition only now, so a failed batch cannot suppress it.
        let mut response = Map::new();
        if let Some(Observables::Samples { definition, .. }) = observables {
            if !self.definition_sent {
                response.insert("observable_schema".into(), definition.clone());
                self.definition = Some(definition.clone());
                self.definition_sent = true;
            }
        }
        Ok((Value::Object(response), out))
    }
}

fn optional_f64(out: &mut Vec<u8>, value: Option<f64>) {
    out.push(u8::from(value.is_some()));
    if let Some(value) = value {
        out.extend(value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn descriptor() -> EvaluatorDescriptor {
        EvaluatorDescriptor {
            details: true,
            diagnostics: true,
            observables: true,
            scalar_projection: Some(ScalarProjection::AbsSq),
            ..EvaluatorDescriptor::values(Domain::continuous(1), ["real", "imag"])
        }
    }

    #[test]
    fn descriptor_matches_the_documented_json_and_validates() {
        let json = serde_json::to_value(descriptor()).unwrap();
        assert_eq!(json["scalar_projection"], "abs_sq");
        assert_eq!(json["components"], json!(["real", "imag"]));
        assert!(json.get("observable_schema").is_none());
        assert_eq!(
            serde_json::from_value::<EvaluatorDescriptor>(json).unwrap(),
            descriptor()
        );
        descriptor().validate().unwrap();
        let named = EvaluatorDescriptor {
            scalar_projection: Some(ScalarProjection::Component("afb".into())),
            ..EvaluatorDescriptor::values(Domain::continuous(1), ["afb"])
        };
        named.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&named).unwrap()["scalar_projection"],
            json!({"component": "afb"})
        );
        for bad in [
            EvaluatorDescriptor::values(Domain::continuous(1), Vec::<String>::new()),
            EvaluatorDescriptor::values(Domain::continuous(1), ["a", "a"]),
            EvaluatorDescriptor {
                scalar_projection: Some(ScalarProjection::Abs),
                ..EvaluatorDescriptor::values(Domain::continuous(1), ["value"])
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn requests_must_select_declared_components_and_channels() {
        let plain = EvaluatorDescriptor::values(Domain::continuous(1), ["real", "imag"]);
        EvaluationRequest::values(["imag"])
            .validate(&plain)
            .unwrap();
        assert!(EvaluationRequest::values(["value"])
            .validate(&plain)
            .is_err());
        assert!(EvaluationRequest::values(["real", "real"])
            .validate(&plain)
            .is_err());
        let details = EvaluationRequest {
            details: true,
            ..EvaluationRequest::values(["real"])
        };
        assert!(details.validate(&plain).is_err());
        details.validate(&descriptor()).unwrap();
        assert!(serde_json::from_value::<EvaluationRequest>(
            json!({"components": ["real"], "unknown": true})
        )
        .is_err());
    }

    #[test]
    fn binary_rows_follow_the_documented_layout() {
        let request = EvaluationRequest {
            details: true,
            diagnostics: true,
            observables: true,
            ..EvaluationRequest::values(["imag", "real"])
        };
        let batch = EvaluationBatch {
            values: vec![-4.0, 6.0],
            observables: Some(Observables::Samples {
                definition: json!({"definition": 1}),
                samples: vec![vec![9, 8, 7]],
            }),
            details: Some(vec![SampleDetails {
                integrand_value_re: 2.0,
                integrand_value_im: -1.5,
                parameterization_jacobian: Some(3.0),
            }]),
            diagnostics: Some(vec![SampleDiagnostics {
                total_accepted_events: 2,
                total_eval_time_ms: 1.25,
                total_canonical_sampling_preparation_time_ms: Some(0.0),
                ..Default::default()
            }]),
        };
        let mut encoder = EvaluationEncoder::default();
        let (response, bytes) = encoder.encode(&batch, &request, 1).unwrap();
        assert_eq!(response["observable_schema"], json!({"definition": 1}));

        let mut expected = Vec::new();
        crate::batch::extend_f64(&mut expected, &[-4.0, 6.0]);
        expected.push(1);
        expected.extend(3_u32.to_le_bytes());
        expected.extend([9, 8, 7]);
        crate::batch::extend_f64(&mut expected, &[2.0, -1.5]);
        expected.push(1);
        expected.extend(3.0_f64.to_le_bytes());
        for count in [1_i64, 1, 0, 0, 0, 0, 0, 0, 2] {
            expected.extend(count.to_le_bytes());
        }
        crate::batch::extend_f64(&mut expected, &[1.25, 0.0, 0.0, 0.0, 0.0]);
        expected.push(1);
        expected.extend(0.0_f64.to_le_bytes());
        expected.push(0);
        assert_eq!(bytes, expected);

        // The definition is sent once and must not change.
        let (response, _) = encoder.encode(&batch, &request, 1).unwrap();
        assert!(response.get("observable_schema").is_none());
        let mut changed = batch.clone();
        changed.observables = Some(Observables::Samples {
            definition: json!({"definition": 2}),
            samples: vec![vec![]],
        });
        assert!(encoder.encode(&changed, &request, 1).is_err());

        // Unrequested channels are omitted; value-only output is just the values.
        let values = EvaluationRequest::values(["imag", "real"]);
        let (_, bytes) = encoder.encode(&batch, &values, 1).unwrap();
        assert_eq!(bytes.len(), 16);
    }

    #[test]
    fn invalid_batches_are_rejected_before_encoding() {
        let request = EvaluationRequest {
            diagnostics: true,
            ..EvaluationRequest::values(["value"])
        };
        let good = EvaluationBatch {
            values: vec![1.0],
            diagnostics: Some(vec![SampleDiagnostics::default()]),
            ..Default::default()
        };
        good.validate(&request, 1).unwrap();
        let cases: [fn(&mut EvaluationBatch); 5] = [
            |b| b.values.push(2.0),
            |b| b.values[0] = f64::INFINITY,
            |b| b.diagnostics = None,
            |b| b.diagnostics.as_mut().unwrap()[0].count_total = 0,
            |b| b.diagnostics.as_mut().unwrap()[0].total_eval_time_ms = -1.0,
        ];
        for change in cases {
            let mut bad = good.clone();
            change(&mut bad);
            assert!(bad.validate(&request, 1).is_err());
        }
    }
}
