//! The evaluation contract's compact encoding. The observable model is accessed
//! only through the model boundary; scalar/vector hosts need no physics library.
use super::{EvaluationRequest, SampleOutput};
use crate::EngineError;
use serde::{Deserialize, Serialize};

fn fail(s: impl Into<String>) -> EngineError {
    EngineError::eval(s)
}

/// JSON half of an evaluate response; the samples travel in the binary block.
#[derive(Default, Serialize, Deserialize)]
pub struct EvaluationResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observable_schema: Option<serde_json::Value>,
}

/// A batch of host outputs as the SDK's response batch, for programs that serve
/// a host evaluator as a process worker.
pub fn response_batch(
    samples: &[SampleOutput],
    request: &EvaluationRequest,
) -> Result<gammaboard_process::EvaluationBatch, EngineError> {
    let mut batch = gammaboard_process::EvaluationBatch::default();
    #[cfg(feature = "symbolica")]
    let (mut snapshots, mut contributions, mut definition) = (Vec::new(), Vec::new(), None);
    for sample in samples {
        super::contract::validate_sample(request, sample)?;
        batch.values.extend_from_slice(&sample.values);
        #[cfg(feature = "symbolica")]
        if request.observables {
            if let Some(contribution) = &sample.observable_sample {
                match &definition {
                    Some(known) if known != &contribution.definition => {
                        return Err(fail("observable definition changed"));
                    }
                    None => definition = Some(contribution.definition.clone()),
                    _ => (),
                }
                contributions.push(
                    contribution
                        .sample
                        .to_bytes()
                        .map_err(|e| fail(e.to_string()))?,
                );
            } else {
                snapshots.push(
                    serde_json::to_value(sample.observables.as_ref().unwrap())
                        .map_err(|e| fail(e.to_string()))?,
                );
            }
        }
    }
    #[cfg(feature = "symbolica")]
    if request.observables {
        batch.observables = Some(match definition {
            Some(_) if !snapshots.is_empty() => {
                return Err(fail("mixed observable representations in one batch"));
            }
            Some(definition) => gammaboard_process::Observables::Samples {
                // The SDK requires every batch to send the same definition JSON.
                #[cfg(feature = "gammaloop")]
                definition: gammaboard_gammaloop::metadata::to_value_without_defaults(&definition)
                    .map_err(|e| fail(e.to_string()))?,
                #[cfg(not(feature = "gammaloop"))]
                definition: serde_json::to_value(&definition).map_err(|e| fail(e.to_string()))?,
                samples: contributions,
            },
            None => gammaboard_process::Observables::Snapshots(snapshots),
        });
    }
    if request.details {
        batch.details = Some(samples.iter().map(|s| s.evaluation.unwrap()).collect());
    }
    if request.diagnostics {
        batch.diagnostics = Some(
            samples
                .iter()
                .map(|s| s.diagnostics.clone().unwrap())
                .collect(),
        );
    }
    Ok(batch)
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
    /// one received. Every later schema must match it.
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
        // The row readers fill the sample in place: one row is a few hundred
        // bytes, and this loop runs once per sample.
        let mut rows = gammaboard_process::ResponseRows::new(bytes, count, request);
        for _ in 0..count {
            let mut sample = SampleOutput::values(rows.read_values().map_err(wire_error)?);
            #[cfg(feature = "symbolica")]
            if request.observables {
                let (tag, payload) = rows.read_observable().map_err(wire_error)?;
                match tag {
                    gammaboard_process::evaluation::OBSERVABLE_SNAPSHOT => {
                        sample.observables = Some(
                            serde_json::from_slice(payload)
                                .map_err(|e| fail(format!("invalid observable snapshot: {e}")))?,
                        )
                    }
                    gammaboard_process::evaluation::OBSERVABLE_SAMPLE => {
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
            }
            if request.details {
                sample.evaluation = Some(rows.read_details().map_err(wire_error)?);
            }
            if request.diagnostics {
                sample.diagnostics = Some(rows.read_diagnostics().map_err(wire_error)?);
            }
            validate_received(request, &sample)?;
            emit(sample)?;
        }
        rows.finish().map_err(wire_error)
    }
}

fn wire_error(error: gammaboard_process::Error) -> EngineError {
    fail(error.to_string())
}

fn validate_received(
    request: &EvaluationRequest,
    sample: &SampleOutput,
) -> Result<(), EngineError> {
    super::contract::validate_sample(request, sample)?;
    #[cfg(feature = "symbolica")]
    if let Some(bundle) = &sample.observables {
        super::reduction::validate_sample_bundle(bundle)?;
    }
    Ok(())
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
        sample.evaluation = Some(crate::SampleEvaluation {
            integrand_value_re: 2.,
            integrand_value_im: -4. / 3.,
            parameterization_jacobian: Some(3.),
        });
        sample.diagnostics = Some(gammaboard_process::SampleDiagnostics {
            total_generated_events: 3,
            total_accepted_events: 2,
            total_eval_time_ms: 1.25,
            total_canonical_sampling_preparation_time_ms: Some(0.),
            ..Default::default()
        });
        (request, sample)
    }
    /// One response as a worker built with the SDK sends it.
    fn encode(
        encoder: &mut gammaboard_process::evaluation::EvaluationEncoder,
        samples: &[SampleOutput],
        request: &EvaluationRequest,
    ) -> (EvaluationResponse, Vec<u8>) {
        let batch = response_batch(samples, request).unwrap();
        let (response, bytes) = encoder.encode(&batch, request, samples.len()).unwrap();
        (serde_json::from_value(response).unwrap(), bytes)
    }
    #[test]
    fn selected_outputs_preserve_details_and_missing_optional_timings() {
        let (request, sample) = fixture();
        let expected = serde_json::to_value(&sample).unwrap();
        let mut encoder = Default::default();
        let (response, bytes) = encode(&mut encoder, &[sample], &request);
        let mut decoder = Decoder::default();
        let mut check = |row| {
            assert_eq!(serde_json::to_value(row).unwrap(), expected);
            Ok(())
        };
        decoder
            .decode(response, &bytes, 1, &request, &mut check)
            .unwrap();
        // Output selection can change on the same worker/connection.
        let values = EvaluationRequest::values(["real"]);
        let (response, bytes) = encode(&mut encoder, &[SampleOutput::values(vec![6.])], &values);
        decoder
            .decode(response, &bytes, 1, &values, &mut |row| {
                assert!(row.diagnostics.is_none());
                assert!(row.evaluation.is_none());
                Ok(())
            })
            .unwrap();
    }
    #[test]
    fn malformed_or_missing_channels_fail() {
        let (request, sample) = fixture();
        let (_, mut bytes) = encode(&mut Default::default(), &[sample], &request);
        for n in 0..bytes.len() {
            assert!(
                Decoder::default()
                    .decode(
                        EvaluationResponse::default(),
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
                    EvaluationResponse::default(),
                    &bytes,
                    1,
                    &request,
                    &mut |_| Ok(())
                )
                .is_err()
        );
        let validate_sample =
            |sample: &SampleOutput| super::super::contract::validate_sample(&request, sample);
        assert!(validate_sample(&SampleOutput::values(vec![1., 2.])).is_err());
        let (_, mut sample) = fixture();
        sample.diagnostics.as_mut().unwrap().count_total = 0;
        assert!(validate_sample(&sample).is_err());
        sample.diagnostics.as_mut().unwrap().count_total = 1;
        sample.diagnostics.as_mut().unwrap().total_eval_time_ms = -1.;
        assert!(validate_sample(&sample).is_err());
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
            ..EvaluationRequest::values(["real"])
        };
        let mut decoder = Decoder::with_schema(Some(schema));
        for _ in 0..2 {
            decoder
                .decode(
                    EvaluationResponse::default(),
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
    fn response_schemas_must_match_the_pinned_definition() {
        use super::super::observables::*;
        let declared = ObservableBundleDefinition::default();
        let other = ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},"observables":{"h":{"quantity":"x","x_min":0.,"x_max":1.,"n_bins":1}}})).unwrap()).unwrap();
        let request = EvaluationRequest {
            observables: true,
            ..EvaluationRequest::values(["real"])
        };
        let decode = |decoder: &mut Decoder, definition: &ObservableBundleDefinition| {
            let mut sample = SampleOutput::values(vec![2.]);
            sample.observable_sample = Some(SampleContribution {
                definition: definition.clone(),
                sample: definition
                    .worker()
                    .prepare_sample(&Vec::<Vec<Event<f64>>>::new(), &1.0)
                    .unwrap(),
            });
            let batch = response_batch(&[sample], &request).unwrap();
            let (response, bytes) = gammaboard_process::evaluation::EvaluationEncoder::default()
                .encode(&batch, &request, 1)
                .unwrap();
            decoder.decode(
                serde_json::from_value(response).unwrap(),
                &bytes,
                1,
                &request,
                &mut |_| Ok(()),
            )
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
