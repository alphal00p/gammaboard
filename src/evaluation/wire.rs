//! The evaluation contract's compact encoding. The observable model is accessed
//! only through the model boundary; scalar/vector hosts need no physics library.
use super::{EvaluationRequest, GammaLoopDiagnostics, SampleEvaluation, SampleOutput};
use crate::EngineError;
use serde::{Deserialize, Serialize};

pub const ENCODING: &str = "gammaboard-evaluation-binary-v3";
fn fail(s: impl Into<String>) -> EngineError {
    EngineError::eval(s)
}

#[derive(Default, Serialize, Deserialize)]
pub struct EvaluationResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<Vec<SampleOutput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observable_schema: Option<serde_json::Value>,
}

#[derive(Default)]
pub struct Encoder {
    #[cfg(feature = "symbolica")]
    definition: Option<super::observables::ObservableBundleDefinition>,
    schema_sent: bool,
}
impl Encoder {
    pub fn append(
        &mut self,
        sample: &SampleOutput,
        request: &EvaluationRequest,
        out: &mut Vec<u8>,
    ) -> Result<(), EngineError> {
        request.validate_sample(sample)?;
        for v in &sample.values {
            out.extend(v.to_le_bytes());
        }
        #[cfg(feature = "symbolica")]
        if request.observables {
            let (tag, bytes) = if let Some(contribution) = &sample.observable_sample {
                match &self.definition {
                    Some(definition) if definition != &contribution.definition => {
                        return Err(fail("observable definition changed"));
                    }
                    None => self.definition = Some(contribution.definition.clone()),
                    _ => (),
                }
                (
                    1,
                    contribution
                        .sample
                        .to_bytes()
                        .map_err(|e| fail(e.to_string()))?,
                )
            } else {
                (
                    0,
                    serde_json::to_vec(sample.observables.as_ref().unwrap())
                        .map_err(|e| fail(e.to_string()))?,
                )
            };
            out.push(tag);
            out.extend(
                u32::try_from(bytes.len())
                    .map_err(|_| fail("observable frame too large"))?
                    .to_le_bytes(),
            );
            out.extend(bytes);
        }
        if request.details {
            let d = sample.evaluation.as_ref().unwrap();
            out.extend(d.integrand_value_re.to_le_bytes());
            out.extend(d.integrand_value_im.to_le_bytes());
            optional_float(out, d.parameterization_jacobian);
        }
        if request.diagnostics {
            let d = sample.diagnostics.as_ref().unwrap();
            for n in [
                d.count_total,
                d.count_double_precision,
                d.count_quad_precision,
                d.count_arb_precision,
                d.count_nan,
                d.count_nan_or_unstable,
                d.count_loop_momenta_escalated,
                d.total_generated_events,
                d.total_accepted_events,
            ] {
                out.extend(n.to_le_bytes());
            }
            for t in [
                d.total_eval_time_ms,
                d.total_integrand_eval_time_ms,
                d.total_evaluator_eval_time_ms,
                d.total_parameterization_time_ms,
                d.total_event_processing_time_ms,
            ] {
                out.extend(t.to_le_bytes());
            }
            optional_float(out, d.total_canonical_sampling_preparation_time_ms);
            optional_float(out, d.total_canonical_physical_preparation_time_ms);
        }
        Ok(())
    }
    /// Called only after a whole batch succeeds. A failed first batch must not
    /// suppress the schema on the next successful response.
    pub fn response(&mut self) -> Result<EvaluationResponse, EngineError> {
        #[cfg(feature = "symbolica")]
        let schema = if !self.schema_sent {
            self.definition
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| fail(e.to_string()))?
        } else {
            None
        };
        #[cfg(not(feature = "symbolica"))]
        let schema = None;
        self.schema_sent |= schema.is_some();
        Ok(EvaluationResponse {
            encoding: Some(ENCODING.into()),
            observable_schema: schema,
            ..Default::default()
        })
    }
}
fn optional_float(out: &mut Vec<u8>, value: Option<f64>) {
    out.push(u8::from(value.is_some()));
    if let Some(v) = value {
        out.extend(v.to_le_bytes());
    }
}

#[derive(Default)]
pub struct Decoder {
    #[cfg(feature = "symbolica")]
    declared_schema: Option<serde_json::Value>,
    #[cfg(feature = "symbolica")]
    definition: Option<super::observables::ObservableBundleDefinition>,
}
impl Decoder {
    pub fn with_schema(schema: Option<serde_json::Value>) -> Self {
        #[cfg(feature = "symbolica")]
        {
            Self {
                declared_schema: schema,
                ..Default::default()
            }
        }
        #[cfg(not(feature = "symbolica"))]
        {
            let _ = schema;
            Self::default()
        }
    }
    /// Pins the stream to one sparse definition: the descriptor's, else the first
    /// one received. Binary schemas and JSON contributions must both match it.
    #[cfg(feature = "symbolica")]
    fn pin_definition(
        &mut self,
        received: Option<&super::observables::ObservableBundleDefinition>,
    ) -> Result<(), EngineError> {
        if let Some(declared) = self.declared_schema.take() {
            self.definition = Some(
                serde_json::from_value(declared)
                    .map_err(|e| fail(format!("invalid descriptor observable schema: {e}")))?,
            );
        }
        match (&self.definition, received) {
            (Some(pinned), Some(received)) if pinned != received => Err(fail(
                "observable definition differs from the descriptor or an earlier response",
            )),
            (None, received) => {
                self.definition = received.cloned();
                Ok(())
            }
            _ => Ok(()),
        }
    }
    pub fn decode(
        &mut self,
        response: EvaluationResponse,
        bytes: &[u8],
        count: usize,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        if response.encoding.is_none() {
            if !bytes.is_empty() || response.observable_schema.is_some() {
                return Err(fail("unexpected binary data/schema in JSON evaluation"));
            }
            let samples = response
                .samples
                .ok_or_else(|| fail("missing evaluation samples"))?;
            if samples.len() != count {
                return Err(fail("evaluation result count mismatch"));
            }
            for sample in samples {
                validate_received(request, &sample)?;
                #[cfg(feature = "symbolica")]
                if let Some(contribution) = &sample.observable_sample {
                    self.pin_definition(Some(&contribution.definition))?;
                }
                emit(sample)?;
            }
            return Ok(());
        }
        if response.encoding.as_deref() != Some(ENCODING) || response.samples.is_some() {
            return Err(fail("unsupported evaluation encoding"));
        }
        #[cfg(feature = "symbolica")]
        if request.observables || response.observable_schema.is_some() {
            // Only sparse producers share a definition. Snapshot frames are self-contained.
            let received = response
                .observable_schema
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| fail(e.to_string()))?;
            self.pin_definition(received.as_ref())?;
        }
        #[cfg(not(feature = "symbolica"))]
        if response.observable_schema.is_some() || request.observables {
            return Err(fail("observables require symbolica feature"));
        }
        let mut input = Input(bytes);
        for _ in 0..count {
            let mut sample = SampleOutput::values(
                (0..request.components.len())
                    .map(|_| input.float())
                    .collect::<Result<_, _>>()?,
            );
            #[cfg(feature = "symbolica")]
            if request.observables {
                let tag = input.word::<1>()?[0];
                let size = input.index()?;
                let payload = input
                    .0
                    .get(..size)
                    .ok_or_else(|| fail("truncated observable frame"))?;
                match tag {
                    0 => {
                        sample.observables = Some(
                            serde_json::from_slice(payload)
                                .map_err(|e| fail(format!("invalid observable snapshot: {e}")))?,
                        )
                    }
                    1 => {
                        let definition = self
                            .definition
                            .as_ref()
                            .ok_or_else(|| fail("missing observable definition"))?
                            .clone();
                        let contribution =
                            super::observables::ObservableSample::from_bytes(payload)
                                .map_err(|e| fail(e.to_string()))?;
                        // Validate the definition and complete-draw contribution before emitting it.
                        contribution
                            .validate(&definition)
                            .map_err(|e| fail(e.to_string()))?;
                        sample.observable_sample = Some(super::observables::SampleContribution {
                            definition,
                            sample: contribution,
                        });
                    }
                    _ => return Err(fail("unsupported observable representation")),
                }
                input.0 = &input.0[size..];
            }
            if request.details {
                sample.evaluation = Some(SampleEvaluation {
                    integrand_value_re: input.float()?,
                    integrand_value_im: input.float()?,
                    parameterization_jacobian: input.optional_float()?,
                });
            }
            if request.diagnostics {
                sample.diagnostics = Some(GammaLoopDiagnostics {
                    count_total: input.counter()?,
                    count_double_precision: input.counter()?,
                    count_quad_precision: input.counter()?,
                    count_arb_precision: input.counter()?,
                    count_nan: input.counter()?,
                    count_nan_or_unstable: input.counter()?,
                    count_loop_momenta_escalated: input.counter()?,
                    total_generated_events: input.counter()?,
                    total_accepted_events: input.counter()?,
                    total_eval_time_ms: input.float()?,
                    total_integrand_eval_time_ms: input.float()?,
                    total_evaluator_eval_time_ms: input.float()?,
                    total_parameterization_time_ms: input.float()?,
                    total_event_processing_time_ms: input.float()?,
                    total_canonical_sampling_preparation_time_ms: input.optional_float()?,
                    total_canonical_physical_preparation_time_ms: input.optional_float()?,
                });
            }
            validate_received(request, &sample)?;
            emit(sample)?;
        }
        if !input.0.is_empty() {
            return Err(fail("trailing evaluation binary data"));
        }
        Ok(())
    }
}

fn validate_received(
    request: &EvaluationRequest,
    sample: &SampleOutput,
) -> Result<(), EngineError> {
    request.validate_sample(sample)?;
    #[cfg(feature = "symbolica")]
    if let Some(bundle) = &sample.observables {
        super::reduction::validate_sample_bundle(bundle)?;
    }
    Ok(())
}

pub(crate) struct Input<'a>(pub(crate) &'a [u8]);
impl Input<'_> {
    fn word<const N: usize>(&mut self) -> Result<[u8; N], EngineError> {
        let word = self
            .0
            .get(..N)
            .ok_or_else(|| fail("truncated evaluation binary data"))?
            .try_into()
            .unwrap();
        self.0 = &self.0[N..];
        Ok(word)
    }
    #[cfg(feature = "symbolica")]
    pub(crate) fn index(&mut self) -> Result<usize, EngineError> {
        Ok(u32::from_le_bytes(self.word()?) as usize)
    }
    fn counter(&mut self) -> Result<i64, EngineError> {
        let v = i64::from_le_bytes(self.word()?);
        if v < 0 {
            return Err(fail("negative diagnostic counter"));
        }
        Ok(v)
    }
    pub(crate) fn float(&mut self) -> Result<f64, EngineError> {
        let v = f64::from_le_bytes(self.word()?);
        if !v.is_finite() {
            return Err(fail("non-finite evaluation binary value"));
        }
        Ok(v)
    }
    fn optional_float(&mut self) -> Result<Option<f64>, EngineError> {
        match self.word::<1>()?[0] {
            0 => Ok(None),
            1 => self.float().map(Some),
            _ => Err(fail("invalid optional value tag")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (EvaluationRequest, SampleOutput) {
        let request = EvaluationRequest {
            components: vec!["imag".into(), "real".into()],
            observables: false,
            details: true,
            diagnostics: true,
        };
        let mut sample = SampleOutput::values(vec![-4., 6.]);
        sample.evaluation = Some(SampleEvaluation {
            integrand_value_re: 2.,
            integrand_value_im: -4. / 3.,
            parameterization_jacobian: Some(3.),
        });
        sample.diagnostics = Some(GammaLoopDiagnostics {
            count_total: 1,
            count_double_precision: 1,
            total_generated_events: 3,
            total_accepted_events: 2,
            total_eval_time_ms: 1.25,
            total_canonical_sampling_preparation_time_ms: Some(0.),
            ..Default::default()
        });
        (request, sample)
    }
    #[test]
    fn selected_binary_and_json_preserve_details_and_missing_optional_timings() {
        let (request, sample) = fixture();
        let expected = serde_json::to_value(&sample).unwrap();
        let mut encoder = Encoder::default();
        let mut bytes = Vec::new();
        encoder.append(&sample, &request, &mut bytes).unwrap();
        let mut decoder = Decoder::default();
        let mut check = |row| {
            assert_eq!(serde_json::to_value(row).unwrap(), expected);
            Ok(())
        };
        decoder
            .decode(encoder.response().unwrap(), &bytes, 1, &request, &mut check)
            .unwrap();
        decoder
            .decode(
                EvaluationResponse {
                    samples: Some(vec![sample]),
                    ..Default::default()
                },
                &[],
                1,
                &request,
                &mut check,
            )
            .unwrap();
        // Output selection can change on the same worker/connection.
        let values = EvaluationRequest::values(vec!["real".into()]);
        let mut bytes = Vec::new();
        encoder
            .append(&SampleOutput::values(vec![6.]), &values, &mut bytes)
            .unwrap();
        decoder
            .decode(
                encoder.response().unwrap(),
                &bytes,
                1,
                &values,
                &mut |row| {
                    assert!(row.diagnostics.is_none());
                    assert!(row.evaluation.is_none());
                    Ok(())
                },
            )
            .unwrap();
    }
    #[test]
    fn malformed_or_missing_channels_fail() {
        let (request, sample) = fixture();
        let mut encoder = Encoder::default();
        let mut bytes = Vec::new();
        encoder.append(&sample, &request, &mut bytes).unwrap();
        for n in 0..bytes.len() {
            assert!(
                Decoder::default()
                    .decode(
                        encoder.response().unwrap(),
                        &bytes[..n],
                        1,
                        &request,
                        &mut |_| Ok(())
                    )
                    .is_err()
            );
        }
        bytes.push(0);
        assert!(
            Decoder::default()
                .decode(
                    encoder.response().unwrap(),
                    &bytes,
                    1,
                    &request,
                    &mut |_| Ok(())
                )
                .is_err()
        );
        assert!(
            request
                .validate_sample(&SampleOutput::values(vec![1., 2.]))
                .is_err()
        );
        let (_, mut sample) = fixture();
        sample.diagnostics.as_mut().unwrap().count_total = 0;
        assert!(request.validate_sample(&sample).is_err());
        sample.diagnostics.as_mut().unwrap().count_total = 1;
        sample.diagnostics.as_mut().unwrap().total_eval_time_ms = -1.;
        assert!(request.validate_sample(&sample).is_err());
    }
}

#[cfg(all(test, feature = "symbolica"))]
mod schema_tests {
    use super::*;
    #[test]
    fn discovery_schema_can_supply_first_binary_observable_response() {
        use super::super::observables::*;
        let definition = ObservableBundleDefinition::default();
        let schema = serde_json::to_value(&definition).unwrap();
        let sample = definition
            .worker()
            .prepare_sample(&Vec::<Vec<Event<f64>>>::new(), &1.0)
            .unwrap();
        let bytes = sample.to_bytes().unwrap();
        let mut row = 2_f64.to_le_bytes().to_vec();
        row.push(1);
        row.extend((bytes.len() as u32).to_le_bytes());
        row.extend(bytes);
        let request = EvaluationRequest {
            observables: true,
            ..EvaluationRequest::values(vec!["real".into()])
        };
        let mut decoder = Decoder::with_schema(Some(schema));
        for _ in 0..2 {
            decoder
                .decode(
                    EvaluationResponse {
                        encoding: Some(ENCODING.into()),
                        ..Default::default()
                    },
                    &row,
                    1,
                    &request,
                    &mut |output| {
                        let actual = output.observable_sample.unwrap();
                        assert_eq!(actual.sample, sample);
                        assert_eq!(actual.definition, definition);
                        Ok(())
                    },
                )
                .unwrap();
        }
    }

    #[test]
    fn json_contributions_must_match_the_declared_definition() {
        use super::super::observables::*;
        let declared = ObservableBundleDefinition::default();
        let other = ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},"observables":{"h":{"quantity":"x","x_min":0.,"x_max":1.,"n_bins":1}}})).unwrap()).unwrap();
        let request = EvaluationRequest {
            observables: true,
            ..EvaluationRequest::values(vec!["real".into()])
        };
        let response = |definition: &ObservableBundleDefinition| {
            let mut sample = SampleOutput::values(vec![2.]);
            sample.observable_sample = Some(SampleContribution {
                definition: definition.clone(),
                sample: definition
                    .worker()
                    .prepare_sample(&Vec::<Vec<Event<f64>>>::new(), &1.0)
                    .unwrap(),
            });
            EvaluationResponse {
                samples: Some(vec![sample]),
                ..Default::default()
            }
        };
        let decode = |decoder: &mut Decoder, definition| {
            decoder.decode(response(definition), &[], 1, &request, &mut |_| Ok(()))
        };
        let schema = serde_json::to_value(&declared).unwrap();
        let mut decoder = Decoder::with_schema(Some(schema));
        decode(&mut decoder, &declared).unwrap();
        let error = decode(&mut decoder, &other).unwrap_err().to_string();
        assert!(error.contains("differs from the descriptor"), "{error}");
        assert!(
            decode(
                &mut Decoder::with_schema(Some(serde_json::to_value(&declared).unwrap())),
                &other
            )
            .is_err()
        );
        // Without a descriptor schema, the first response pins the stream.
        let mut decoder = Decoder::default();
        decode(&mut decoder, &other).unwrap();
        assert!(decode(&mut decoder, &declared).is_err());
    }
}
