//! Versioned, lossless queue payloads. Public task outputs/checkpoints remain JSON.
use super::AccumulatorState;
use crate::core::StoreError;
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
#[cfg(feature = "symbolica")]
use serde::Deserialize;
use serde::{Serialize, de::DeserializeOwned};
#[cfg(feature = "symbolica")]
use sha2::{Digest, Sha256};
use std::io::{Cursor, Write};
use std::sync::Arc;

const MAGIC: &[u8] = b"GBAC\x03";
const HEADER: usize = MAGIC.len() + 16;
// PostgreSQL's varlena limit also bounds corrupt/untrusted decompression headers.
const MAX_SIZE: u64 = 1 << 30;

#[derive(Debug, Clone)]
pub enum AccumulatorPayload {
    Decoded(Box<AccumulatorState>),
    Compact(Vec<u8>),
    Referenced {
        bytes: Vec<u8>,
        id: String,
        schema: Option<Arc<AccumulatorSchema>>,
    },
}

impl AccumulatorPayload {
    pub(crate) fn compact(bytes: Vec<u8>, schema_id: Option<String>) -> Self {
        match schema_id {
            Some(id) => Self::Referenced {
                bytes,
                id,
                schema: None,
            },
            None => Self::Compact(bytes),
        }
    }
    pub(crate) fn schema_id(&self) -> Option<&str> {
        match self {
            Self::Referenced { id, .. } => Some(id),
            _ => None,
        }
    }
    pub(crate) fn attach_schema(&mut self, schema: Arc<AccumulatorSchema>) {
        if let Self::Referenced { schema: slot, .. } = self {
            *slot = Some(schema);
        }
    }
    pub fn decode(self) -> Result<AccumulatorState, StoreError> {
        match self {
            Self::Decoded(state) => Ok(*state),
            Self::Compact(bytes) => decode(&bytes),
            Self::Referenced { bytes, id, schema } => {
                let schema = schema
                    .ok_or_else(|| StoreError::store(format!("missing accumulator schema {id}")))?;
                decode_shared(&bytes, schema.as_ref())
            }
        }
    }
}

pub(crate) fn encode(state: &AccumulatorState) -> Result<Vec<u8>, StoreError> {
    // Upstream settings may elide defaults under a global display flag. JSON
    // buffers the actual fields instead of trusting a transient SerializeStruct length.
    let value = serde_json::to_value(state).map_err(|e| StoreError::store(e.to_string()))?;
    pack(&value)
}

pub(crate) fn pack<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
    // Internally tagged accumulators buffer nested values through Serde's
    // human-readable Content deserializer. Use matching enum representations,
    // while MessagePack still stores numbers as binary integers/floats.
    let mut raw = Vec::new();
    value
        .serialize(
            &mut rmp_serde::Serializer::new(&mut raw)
                .with_struct_map()
                .with_human_readable(),
        )
        .map_err(|e| StoreError::store(format!("encoding batch payload: {e}")))?;
    if raw.len() as u64 > MAX_SIZE {
        return Err(StoreError::store(
            "batch accumulator exceeds PostgreSQL field limit",
        ));
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&raw)
        .map_err(|e| StoreError::store(e.to_string()))?;
    let compressed = encoder
        .finish()
        .map_err(|e| StoreError::store(e.to_string()))?;
    let mut out = Vec::with_capacity(HEADER + compressed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
    out.extend(compressed);
    Ok(out)
}

fn decode(bytes: &[u8]) -> Result<AccumulatorState, StoreError> {
    unpack(bytes)
}

pub(crate) fn unpack<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    if bytes.len() < HEADER || !bytes.starts_with(MAGIC) {
        return Err(StoreError::store(
            "unsupported batch accumulator payload version",
        ));
    }
    let size = u64::from_le_bytes(bytes[MAGIC.len()..MAGIC.len() + 8].try_into().unwrap());
    let compressed_size = u64::from_le_bytes(bytes[MAGIC.len() + 8..HEADER].try_into().unwrap());
    if compressed_size != (bytes.len() - HEADER) as u64 {
        return Err(StoreError::store(
            "batch accumulator compressed size mismatch",
        ));
    }
    if size > MAX_SIZE {
        return Err(StoreError::store("invalid batch accumulator payload size"));
    }
    let mut decoder = Decompress::new(true);
    let mut raw = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let before = (decoder.total_in(), decoder.total_out());
        let status = decoder
            .decompress(
                &bytes[HEADER + before.0 as usize..],
                &mut buffer,
                FlushDecompress::None,
            )
            .map_err(|e| StoreError::store(format!("decompressing batch accumulator: {e}")))?;
        if decoder.total_out() > size {
            return Err(StoreError::store("batch accumulator payload size mismatch"));
        }
        raw.extend_from_slice(&buffer[..(decoder.total_out() - before.1) as usize]);
        if status == Status::StreamEnd {
            if decoder.total_in() != compressed_size {
                return Err(StoreError::store("trailing compressed accumulator data"));
            }
            break;
        }
        if before == (decoder.total_in(), decoder.total_out()) {
            return Err(StoreError::store("incomplete compressed accumulator frame"));
        }
    }
    if raw.len() as u64 != size {
        return Err(StoreError::store("batch accumulator payload size mismatch"));
    }
    let mut cursor = Cursor::new(raw.as_slice());
    let state =
        T::deserialize(&mut rmp_serde::Deserializer::new(&mut cursor).with_human_readable())
            .map_err(|e| StoreError::store(format!("decoding batch accumulator: {e}")))?;
    if cursor.position() != size {
        return Err(StoreError::store("trailing bytes after batch accumulator"));
    }
    Ok(state)
}

#[derive(Debug)]
pub struct AccumulatorSchema {
    #[cfg(feature = "symbolica")]
    definitions: Vec<crate::evaluation::observables::ObservableBundleDefinition>,
}

#[derive(Debug, Clone)]
pub(crate) struct SchemaRecord {
    pub id: String,
    pub bytes: Vec<u8>,
}
pub(crate) struct EncodedAccumulator {
    pub bytes: Vec<u8>,
    pub schema: Option<Arc<SchemaRecord>>,
}

#[cfg(feature = "symbolica")]
#[derive(Serialize, Deserialize)]
struct BatchData {
    definition: usize,
    #[serde(with = "crate::evaluation::observables::delta_bytes")]
    delta: crate::evaluation::observables::ObservableBatchDelta,
}
#[cfg(feature = "symbolica")]
#[derive(Serialize, Deserialize)]
struct SharedAccumulator {
    state: AccumulatorState,
    pooled: Option<BatchData>,
    strata: Vec<BatchData>,
}

#[cfg(feature = "symbolica")]
fn binary_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(bytes)
}
#[cfg(feature = "symbolica")]
#[derive(Serialize)]
struct BatchBytes<'a> {
    definition: usize,
    #[serde(serialize_with = "binary_bytes")]
    delta: &'a [u8],
}
#[cfg(feature = "symbolica")]
#[derive(Serialize)]
struct SharedBytes<'a> {
    state: &'a AccumulatorState,
    pooled: Option<BatchBytes<'a>>,
    strata: Vec<BatchBytes<'a>>,
}

#[derive(Default)]
pub(crate) struct QueueEncoder {
    #[cfg(feature = "symbolica")]
    scratch: Vec<Vec<u8>>,
    #[cfg(feature = "symbolica")]
    cached: Option<(
        Vec<crate::evaluation::observables::ObservableBundleDefinition>,
        Arc<SchemaRecord>,
    )>,
}
impl QueueEncoder {
    pub(crate) fn encode(
        &mut self,
        state: &AccumulatorState,
    ) -> Result<EncodedAccumulator, StoreError> {
        #[cfg(feature = "symbolica")]
        {
            let mut stripped = state.clone();
            let (pooled, strata) = match &mut stripped {
                AccumulatorState::Gammaloop(g) => (g.observable_batch.take(), Vec::new()),
                AccumulatorState::Stratified(g) => (
                    g.pooled.as_mut().and_then(|p| p.observable_batch.take()),
                    std::mem::take(&mut g.histogram_batches),
                ),
                _ => (None, Vec::new()),
            };
            if pooled.is_some() || !strata.is_empty() {
                let mut definitions = Vec::new();
                let mut capture = |batch: crate::evaluation::observables::BatchContribution| {
                    let index = definitions
                        .iter()
                        .position(|d| d == &batch.definition)
                        .unwrap_or_else(|| {
                            definitions.push(batch.definition);
                            definitions.len() - 1
                        });
                    BatchData {
                        definition: index,
                        delta: batch.delta,
                    }
                };
                let pooled = pooled.map(&mut capture);
                let strata = strata.into_iter().map(&mut capture).collect::<Vec<_>>();
                if self
                    .cached
                    .as_ref()
                    .is_none_or(|(old, _)| old != &definitions)
                {
                    // Hashes and later loads need the same bytes for the same
                    // definitions, whatever the process-wide default policy is.
                    #[cfg(feature = "gammaloop")]
                    let bytes = gammaboard_gammaloop::metadata::to_vec_with_defaults(&definitions);
                    #[cfg(not(feature = "gammaloop"))]
                    let bytes = serde_json::to_vec(&definitions);
                    let bytes = bytes.map_err(|e| StoreError::store(e.to_string()))?;
                    let id = format!("{:x}", Sha256::digest(&bytes));
                    self.cached = Some((definitions, Arc::new(SchemaRecord { id, bytes })));
                }
                let count = usize::from(pooled.is_some()) + strata.len();
                self.scratch.resize_with(count, Vec::new);
                for (batch, buffer) in pooled.iter().chain(&strata).zip(&mut self.scratch) {
                    buffer.clear();
                    batch
                        .delta
                        .write_to(&mut *buffer)
                        .map_err(|e| StoreError::store(e.to_string()))?;
                }
                let mut buffers = self.scratch.iter();
                let pooled = pooled.as_ref().map(|batch| BatchBytes {
                    definition: batch.definition,
                    delta: buffers.next().unwrap(),
                });
                let strata = strata
                    .iter()
                    .zip(buffers)
                    .map(|(batch, bytes)| BatchBytes {
                        definition: batch.definition,
                        delta: bytes,
                    })
                    .collect();
                return Ok(EncodedAccumulator {
                    bytes: pack(&SharedBytes {
                        state: &stripped,
                        pooled,
                        strata,
                    })?,
                    schema: Some(self.cached.as_ref().unwrap().1.clone()),
                });
            }
        }
        // Already accumulated snapshots retain all upstream covariance/provenance fields.
        Ok(EncodedAccumulator {
            bytes: encode(state)?,
            schema: None,
        })
    }
}

#[cfg(test)]
pub(crate) fn encode_for_queue(state: &AccumulatorState) -> Result<EncodedAccumulator, StoreError> {
    QueueEncoder::default().encode(state)
}

pub(crate) fn load_schema(id: &str, bytes: &[u8]) -> Result<AccumulatorSchema, StoreError> {
    #[cfg(feature = "symbolica")]
    {
        if format!("{:x}", Sha256::digest(bytes)) != id {
            return Err(StoreError::store("accumulator schema hash mismatch"));
        }
        Ok(AccumulatorSchema {
            definitions: serde_json::from_slice(bytes).map_err(|e| {
                StoreError::store(format!("invalid observable definition schema: {e}"))
            })?,
        })
    }
    #[cfg(not(feature = "symbolica"))]
    {
        let _ = (id, bytes);
        Err(StoreError::store(
            "histogram batch payload requires the symbolica feature",
        ))
    }
}

fn decode_shared(bytes: &[u8], schema: &AccumulatorSchema) -> Result<AccumulatorState, StoreError> {
    #[cfg(feature = "symbolica")]
    {
        let mut payload: SharedAccumulator = unpack(bytes)?;
        let restore = |data: BatchData| -> Result<crate::evaluation::observables::BatchContribution, StoreError> {
            let definition = schema.definitions.get(data.definition).ok_or_else(|| StoreError::store("missing observable definition"))?.clone();
            let batch = crate::evaluation::observables::BatchContribution { definition, delta: data.delta };
            batch.validate().map_err(|e|StoreError::store(e.to_string()))?;
            Ok(batch)
        };
        let pooled = payload.pooled.map(restore).transpose()?;
        let strata = payload
            .strata
            .into_iter()
            .map(restore)
            .collect::<Result<Vec<_>, _>>()?;
        match &mut payload.state {
            AccumulatorState::Gammaloop(g) if pooled.is_some() && strata.is_empty() => {
                g.observable_batch = pooled
            }
            AccumulatorState::Stratified(g) if g.pooled.is_some() && pooled.is_some() => {
                g.pooled.as_mut().unwrap().observable_batch = pooled;
                g.histogram_batches = strata;
            }
            _ => {
                return Err(StoreError::store(
                    "observable schema does not match accumulator kind",
                ));
            }
        }
        payload
            .state
            .validate_values()
            .map_err(|e| StoreError::store(e.to_string()))?;
        Ok(payload.state)
    }
    #[cfg(not(feature = "symbolica"))]
    {
        let _ = (bytes, schema);
        Err(StoreError::store(
            "histogram batch payload requires the symbolica feature",
        ))
    }
}

#[cfg(test)]
pub(crate) fn queue_roundtrip(state: &AccumulatorState) -> AccumulatorState {
    let encoded = encode_for_queue(state).unwrap();
    let mut payload =
        AccumulatorPayload::compact(encoded.bytes, encoded.schema.as_ref().map(|s| s.id.clone()));
    if let Some(schema) = encoded.schema {
        payload.attach_schema(Arc::new(load_schema(&schema.id, &schema.bytes).unwrap()));
    }
    let decoded = payload.decode().unwrap();
    assert_eq!(semantic_json(&decoded), semantic_json(state));
    decoded
}

#[cfg(test)]
fn semantic_json(state: &AccumulatorState) -> serde_json::Value {
    fn normalize(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                #[cfg(feature = "symbolica")]
                if let Some(definition) = fields.get_mut("definition")
                    && definition.is_object()
                    && let Ok(parsed) = serde_json::from_value::<
                        crate::evaluation::observables::ObservableBundleDefinition,
                    >(definition.clone())
                {
                    *definition = serde_json::json!(parsed.id());
                }
                fields.values_mut().for_each(normalize);
            }
            serde_json::Value::Array(values) => values.iter_mut().for_each(normalize),
            _ => (),
        }
    }
    let mut value = state.to_json().unwrap();
    normalize(&mut value);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "symbolica")]
    fn histogram_state_with(weight: f64, bins: usize) -> AccumulatorState {
        histogram_state_for(&[1], weight, bins)
    }
    /// An empty `pdgs` selects every outgoing particle.
    #[cfg(feature = "symbolica")]
    fn histogram_state_for(pdgs: &[isize], weight: f64, bins: usize) -> AccumulatorState {
        use crate::evaluation::observables::*;
        use serde_json::json;
        let histogram = json!({"quantity":"x","title":"H E","x_min":0.0,"x_max":1.0,"n_bins":bins,"covariance":{"type":"full"}});
        let settings = serde_json::from_value(json!({"quantities":{"x":{"type":"particle","pdgs":pdgs,"quantity":"Px"}},"observables":{"h_002":histogram,"h_010":histogram}})).unwrap();
        let definition = ObservableBundleDefinition::new(&settings).unwrap();
        let mut worker = definition.worker();
        let mut state = crate::GammaLoopAccumulatorState::default();
        for (x, w) in [(0.25, 1.0), (0.75, weight)] {
            let event = Event::<f64>::new(
                vec![],
                vec![[4., x, 0., 0.].into()],
                vec![],
                vec![1],
                w.into(),
                Default::default(),
            )
            .unwrap();
            worker.accumulate_sample(&[vec![event]], &1.0).unwrap();
            state
                .estimate
                .ingest_vector(&[w, 0.], &crate::Point::new(vec![x], vec![], 1.))
                .unwrap();
        }
        state.observable_batch = Some(BatchContribution {
            definition,
            delta: worker.take_delta(),
        });
        AccumulatorState::Gammaloop(Box::new(state))
    }
    #[cfg(feature = "symbolica")]
    fn histogram_state() -> AccumulatorState {
        histogram_state_with(2.0, 2)
    }

    #[cfg(feature = "symbolica")]
    #[test]
    fn receiver_reuses_storage_across_merges_and_snapshot_recovery() {
        let batch = histogram_state();
        let mut receiver = crate::AccumulatorState::empty_gammaloop();
        receiver.merge(batch.clone()).unwrap();
        let pointer = |state: &crate::AccumulatorState| {
            state
                .gammaloop()
                .unwrap()
                .observable_accumulator
                .as_ref()
                .unwrap()
                .histograms["h_002"]
                .bins()
                .as_ptr()
        };
        let bins = pointer(&receiver);
        for _ in 0..7 {
            receiver.merge(batch.clone()).unwrap();
            assert_eq!(
                pointer(&receiver),
                bins,
                "retained bin allocation must survive a merge"
            );
            assert!(receiver.gammaloop().unwrap().bundle.histograms.is_empty());
        }
        let saved = receiver.to_json().unwrap();
        assert!(saved.get("observable_accumulator").is_none());
        assert_eq!(
            saved["observable_receiver"]["statistics"]["histograms"]["h_002"]["sample_count"],
            16
        );
        assert_eq!(
            saved["observable_receiver"]["statistics"]["histograms"]["h_002"]["bins"][1]["sum_weights"],
            16.
        );
        let mut restored = crate::AccumulatorState::from_json(&saved).unwrap();
        restored.merge(batch.clone()).unwrap();
        receiver.merge(batch).unwrap();
        assert_eq!(semantic_json(&restored), semantic_json(&receiver));
        queue_roundtrip(&receiver);
        let before = semantic_json(&receiver);
        assert!(receiver.merge(histogram_state_with(2., 3)).is_err());
        assert_eq!(semantic_json(&receiver), before);
    }

    #[cfg(feature = "symbolica")]
    #[test]
    fn stratified_receivers_retain_storage_and_conditional_weighting() {
        use crate::{Batch, EvalBatchOptions, EvaluatorBatch, EvaluatorConfig, Point};
        let config: EvaluatorConfig = serde_json::from_value(serde_json::json!({
            "kind":"unit", "continuous_dims":1, "value_coordinate":0,
            "observables":{"histograms":2,"bins":8,"filled_bins_per_sample":2}
        }))
        .unwrap();
        let mut evaluator = config.build().unwrap();
        let plan = crate::core::StratificationPlan {
            proposal_id: "receiver-test".into(),
            partition: crate::core::StratificationConfig::Voronoi {
                domain: crate::Domain::strata(vec![2]),
                centers: [(vec![0], vec![0.1, 0.]), (vec![1], vec![0.9, 0.])].into(),
                scales: None,
            },
            probabilities: Some(vec![0.25, 0.75]),
            components: vec!["real".into(), "imag".into()],
        };
        let points = Batch::new(vec![
            Point::new(vec![0.1], vec![], 4.),
            Point::new(vec![0.9], vec![], 4. / 3.),
        ]);
        let batch = evaluator
            .eval_batch(
                &points,
                &crate::AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: Some((&plan, &[0, 1])),
                },
            )
            .unwrap()
            .accumulator;
        let mut receiver = AccumulatorState::Stratified(Box::new(
            crate::evaluation::accumulator::StratifiedAccumulatorState::new(
                plan,
                crate::AccumulatorConfig::Gammaloop,
            )
            .unwrap(),
        ));
        receiver.merge(batch.clone()).unwrap();
        let pointers = |state: &AccumulatorState| {
            let AccumulatorState::Stratified(state) = state else {
                panic!()
            };
            state
                .histogram_accumulators
                .iter()
                .map(|r| r.histograms.values().next().unwrap().bins().as_ptr())
                .collect::<Vec<_>>()
        };
        let bins = pointers(&receiver);
        for _ in 0..5 {
            receiver.merge(batch.clone()).unwrap();
            assert_eq!(pointers(&receiver), bins);
        }
        let saved = receiver.to_json().unwrap();
        let mut restored = AccumulatorState::from_json(&saved).unwrap();
        restored.merge(batch.clone()).unwrap();
        receiver.merge(batch.clone()).unwrap();
        // Restoring conditional snapshots reverses their allocation factor.
        // Permit rounding from that rescaling, but keep counts/layout exact.
        fn same(a: &serde_json::Value, b: &serde_json::Value, path: &str) {
            use serde_json::Value;
            match (a, b) {
                (Value::Object(a), Value::Object(b)) => {
                    assert_eq!(
                        a.keys().collect::<Vec<_>>(),
                        b.keys().collect::<Vec<_>>(),
                        "{path}"
                    );
                    for (key, a) in a {
                        same(a, &b[key], &format!("{path}/{key}"));
                    }
                }
                (Value::Array(a), Value::Array(b)) => {
                    assert_eq!(a.len(), b.len(), "{path}");
                    for (i, (a, b)) in a.iter().zip(b).enumerate() {
                        same(a, b, &format!("{path}/{i}"));
                    }
                }
                (Value::Number(a), Value::Number(b)) if a.is_f64() && b.is_f64() => {
                    let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
                    assert!(
                        (a - b).abs() <= 16. * f64::EPSILON * a.abs().max(b.abs()),
                        "{path}: {a} != {b}"
                    );
                }
                _ => assert_eq!(a, b, "{path}"),
            }
        }
        same(
            &semantic_json(&restored),
            &semantic_json(&receiver),
            "restored",
        );
        queue_roundtrip(&receiver);

        // A bad late stratum must not commit the earlier stratum or pooled data.
        let mut bad = batch;
        let AccumulatorState::Stratified(state) = &mut bad else {
            panic!()
        };
        let mut config = serde_json::to_value(config).unwrap();
        config["observables"]["bins"] = 16.into();
        let config: EvaluatorConfig = serde_json::from_value(config).unwrap();
        let replacement = config
            .build()
            .unwrap()
            .eval_batch(
                &points,
                &crate::AccumulatorConfig::Gammaloop,
                EvalBatchOptions {
                    require_training_values: false,
                    stratification: Some((&state.plan, &[0, 1])),
                },
            )
            .unwrap()
            .accumulator;
        let AccumulatorState::Stratified(mut replacement) = replacement else {
            panic!()
        };
        state.histogram_batches[1] = replacement.histogram_batches.pop().unwrap();
        state.validate().unwrap();
        let before = semantic_json(&receiver);
        assert!(receiver.merge(bad).is_err());
        assert_eq!(semantic_json(&receiver), before);
    }

    #[cfg(feature = "symbolica")]
    fn unpack_queue(encoded: &EncodedAccumulator) -> AccumulatorState {
        let schema = encoded.schema.as_ref().unwrap();
        decode_shared(
            &encoded.bytes,
            &load_schema(&schema.id, &schema.bytes).unwrap(),
        )
        .unwrap()
    }

    #[cfg(feature = "symbolica")]
    #[test]
    fn sparse_payload_preserves_covariance_and_rejects_wrong_definitions() {
        let state = histogram_state();
        let encoded = QueueEncoder::default().encode(&state).unwrap();
        let mut decoded = unpack_queue(&encoded);
        assert_eq!(semantic_json(&decoded), semantic_json(&state));
        let AccumulatorState::Gammaloop(g) = &mut decoded else {
            unreachable!()
        };
        assert!(g.bundle.histograms.is_empty());
        g.materialize_observables().unwrap();
        assert_eq!(g.bundle.histograms["h_002"].covariance(0, 1).unwrap(), -0.5);
        queue_roundtrip(&decoded);
        let changed = QueueEncoder::default()
            .encode(&histogram_state_with(2.0, 3))
            .unwrap();
        let wrong = changed.schema.unwrap();
        assert!(
            decode_shared(
                &encoded.bytes,
                &load_schema(&wrong.id, &wrong.bytes).unwrap()
            )
            .is_err()
        );
    }

    #[cfg(feature = "symbolica")]
    #[test]
    fn schema_cache_reuses_numeric_updates_and_detects_definition_changes() {
        let mut encoder = QueueEncoder::default();
        let first = encoder.encode(&histogram_state()).unwrap();
        let second = encoder.encode(&histogram_state_with(3.0, 2)).unwrap();
        assert!(Arc::ptr_eq(
            first.schema.as_ref().unwrap(),
            second.schema.as_ref().unwrap()
        ));
        queue_roundtrip(&unpack_queue(&second));
        let changed = encoder.encode(&histogram_state_with(2.0, 3)).unwrap();
        assert_ne!(first.schema.unwrap().id, changed.schema.unwrap().id);
    }

    #[cfg(feature = "gammaloop")]
    #[test]
    fn concurrent_default_policy_changes_cannot_change_or_corrupt_queue_schemas() {
        use gammalooprs::utils::serde_utils::ShowDefaultsGuard;
        use std::sync::atomic::{AtomicBool, Ordering};
        // `pdgs = []` is a default its type omits but cannot read back as absent.
        let states = [histogram_state(), histogram_state_for(&[], 2.0, 2)];
        let definition = |state: &AccumulatorState| {
            let AccumulatorState::Gammaloop(state) = state else {
                unreachable!()
            };
            state.observable_batch.as_ref().unwrap().definition.clone()
        };
        let bytes = |state: &AccumulatorState, show_defaults: bool| {
            let definitions = [definition(state)];
            let _defaults = ShowDefaultsGuard::new(show_defaults);
            serde_json::to_vec(&definitions).unwrap()
        };
        let id = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
        let compact = bytes(&states[1], false);
        assert!(
            load_schema(&id(&compact), &compact).is_err(),
            "a schema without its defaults must not load, or this test checks nothing"
        );
        let expected = states.each_ref().map(|state| bytes(state, true));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut show_defaults = false;
                while !stop.load(Ordering::Relaxed) {
                    let _defaults = ShowDefaultsGuard::new(show_defaults);
                    show_defaults = !show_defaults;
                    std::thread::yield_now();
                }
            });
            let encoders = scope.spawn(|| {
                // Briefly: the policy changes for every test running meanwhile.
                for _ in 0..20 {
                    for (state, expected) in states.iter().zip(&expected) {
                        let encoded = QueueEncoder::default().encode(state).unwrap();
                        let record = encoded.schema.as_ref().unwrap();
                        assert_eq!(&record.bytes, expected);
                        assert_eq!(record.id, id(expected));
                        assert_eq!(definition(&unpack_queue(&encoded)), definition(state));
                    }
                    // `semantic_json` reads definitions back from compact JSON,
                    // which other tests' policy changes make fail for `pdgs = []`.
                    queue_roundtrip(&states[0]);
                }
            });
            let result = encoders.join();
            stop.store(true, Ordering::Relaxed);
            result.unwrap();
        });
    }

    #[test]
    fn versioned_payload_roundtrips_and_rejects_corruption() {
        let state = AccumulatorState::from_config(&crate::AccumulatorConfig::scalar());
        queue_roundtrip(&state);
        let encoded = encode(&state).unwrap();
        assert_eq!(
            state.to_json().unwrap(),
            decode(&encoded).unwrap().to_json().unwrap()
        );
        assert!(decode(&encoded[1..]).is_err());
        assert!(decode(&encoded[..encoded.len() / 2]).is_err());
        for end in 0..encoded.len() {
            assert!(decode(&encoded[..end]).is_err());
        }
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        let mut invalid = encoded.clone();
        invalid[4] = 99;
        assert!(decode(&invalid).is_err());
        assert!(
            AccumulatorPayload::Compact(state.to_json().unwrap().to_string().into_bytes())
                .decode()
                .is_err()
        );
    }

    #[test]
    fn compressed_frame_must_finish_exactly_at_its_declared_boundary() {
        let encoded = encode(&AccumulatorState::from_config(
            &crate::AccumulatorConfig::scalar(),
        ))
        .unwrap();
        let with_body = |body: &[u8]| {
            let mut frame = encoded[..HEADER].to_vec();
            frame[MAGIC.len() + 8..HEADER].copy_from_slice(&(body.len() as u64).to_le_bytes());
            frame.extend_from_slice(body);
            frame
        };
        let compressed = &encoded[HEADER..];
        // Adjusting the header must not make a truncated zlib trailer valid.
        for end in 0..compressed.len() {
            assert!(decode(&with_body(&compressed[..end])).is_err(), "end={end}");
        }
        let mut trailing = compressed.to_vec();
        trailing.push(0);
        assert!(decode(&with_body(&trailing)).is_err());
        assert!(decode(&with_body(&[compressed, compressed].concat())).is_err());
        let mut corrupted = compressed.to_vec();
        *corrupted.last_mut().unwrap() ^= 1;
        assert!(decode(&with_body(&corrupted)).is_err());
    }

    #[test]
    fn full_values_retain_float_bits() {
        // Cross multiple decompression buffers, including very small and signed-zero values.
        let values = [-0.0, f64::from_bits(1), -1e-250, 1.2345678901234567, 1e300].repeat(4096);
        let original = AccumulatorState::FullVector(crate::FullVectorAccumulatorState {
            components: vec!["value".into()],
            values_row_major: values.clone(),
        });
        let AccumulatorState::FullVector(decoded) = decode(&encode(&original).unwrap()).unwrap()
        else {
            panic!("wrong variant")
        };
        assert_eq!(
            values.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            decoded
                .values_row_major
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>()
        );
    }
}
