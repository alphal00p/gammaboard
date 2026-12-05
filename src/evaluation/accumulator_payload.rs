//! Versioned, lossless queue payloads. Public task outputs/checkpoints remain JSON.
use super::AccumulatorState;
use crate::core::StoreError;
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
#[cfg(feature = "gammaloop")]
use serde::Deserialize;
use serde::{Serialize, de::DeserializeOwned};
#[cfg(feature = "gammaloop")]
use sha2::{Digest, Sha256};
use std::io::{Cursor, Write};
use std::sync::Arc;

const MAGIC: &[u8] = b"GBAC\x01";
const HEADER: usize = MAGIC.len() + 16;
// PostgreSQL's varlena limit also bounds corrupt/untrusted decompression headers.
const MAX_SIZE: u64 = 1 << 30;

#[derive(Debug, Clone)]
pub enum AccumulatorPayload {
    Decoded(Box<AccumulatorState>),
    Compact(Vec<u8>),
    LegacyJson(String),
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
            Self::LegacyJson(json) => serde_json::from_str(&json)
                .map_err(|e| StoreError::store(format!("invalid legacy batch accumulator: {e}"))),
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
    pack(state)
}

fn pack<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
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

fn unpack<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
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
    #[cfg(feature = "gammaloop")]
    bundles: Vec<Arc<crate::evaluation::observables::ObservableSnapshotBundle>>,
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

#[cfg(feature = "gammaloop")]
#[derive(Serialize, Deserialize)]
struct BundleData {
    samples: Vec<usize>,
    #[serde(with = "byte_blob")]
    values: Vec<u8>,
}

#[cfg(feature = "gammaloop")]
#[derive(Serialize, Deserialize)]
struct SharedAccumulator {
    state: AccumulatorState,
    bundles: Vec<BundleData>,
}

/// One recent layout per evaluator store; cloning the store shares this bounded cache.
#[derive(Default)]
pub(crate) struct QueueEncoder {
    #[cfg(feature = "gammaloop")]
    cached: Option<CachedLayout>,
}
#[cfg(feature = "gammaloop")]
struct CachedLayout {
    layouts: Vec<crate::evaluation::observables::ObservableSnapshotBundle>,
    record: Arc<SchemaRecord>,
}

impl QueueEncoder {
    pub(crate) fn encode(
        &mut self,
        state: &AccumulatorState,
    ) -> Result<EncodedAccumulator, StoreError> {
        #[cfg(feature = "gammaloop")]
        {
            use crate::evaluation::observable_wire::{append_statistics, same_layout};
            let bundles: Vec<_> = match state {
                AccumulatorState::Gammaloop(g) if !g.bundle.histograms.is_empty() => {
                    vec![&g.bundle]
                }
                AccumulatorState::Stratified(g)
                    if g.pooled
                        .as_ref()
                        .is_some_and(|p| !p.bundle.histograms.is_empty()) =>
                {
                    std::iter::once(&g.pooled.as_ref().unwrap().bundle)
                        .chain(g.histograms.iter())
                        .collect()
                }
                _ => Vec::new(),
            };
            if !bundles.is_empty() {
                if !self.cached.as_ref().is_some_and(|c| {
                    c.layouts.len() == bundles.len()
                        && c.layouts
                            .iter()
                            .zip(&bundles)
                            .all(|(layout, bundle)| same_layout(layout, bundle))
                }) {
                    let layouts: Vec<_> = bundles
                        .iter()
                        .map(|b| crate::GammaLoopAccumulatorState::cleared_bundle(b))
                        .collect();
                    let bytes = pack(&layouts)?;
                    let id = format!("{:x}", Sha256::digest(&bytes));
                    self.cached = Some(CachedLayout {
                        layouts,
                        record: Arc::new(SchemaRecord { id, bytes }),
                    });
                }
                let mut data = Vec::with_capacity(bundles.len());
                for bundle in bundles {
                    let samples = bundle.histograms.values().map(|h| h.sample_count).collect();
                    let mut values = Vec::new();
                    append_statistics(bundle, &mut values)
                        .map_err(|e| StoreError::store(e.to_string()))?;
                    data.push(BundleData { samples, values });
                }
                return Ok(EncodedAccumulator {
                    bytes: pack(&SharedAccumulator {
                        state: without_histograms(state),
                        bundles: data,
                    })?,
                    schema: Some(self.cached.as_ref().unwrap().record.clone()),
                });
            }
        }
        Ok(EncodedAccumulator {
            bytes: encode(state)?,
            schema: None,
        })
    }
}

#[cfg(feature = "gammaloop")]
fn without_histograms(state: &AccumulatorState) -> AccumulatorState {
    use crate::evaluation::accumulator::StratifiedAccumulatorState;
    fn pooled(g: &crate::GammaLoopAccumulatorState) -> crate::GammaLoopAccumulatorState {
        let crate::GammaLoopAccumulatorState {
            bundle: _,
            estimate,
            training_projection,
            training_norm_sqr,
            diagnostics,
        } = g;
        crate::GammaLoopAccumulatorState {
            bundle: Default::default(),
            estimate: estimate.clone(),
            training_projection: *training_projection,
            training_norm_sqr: training_norm_sqr.clone(),
            diagnostics: diagnostics.clone(),
        }
    }
    match state {
        AccumulatorState::Gammaloop(g) => AccumulatorState::Gammaloop(pooled(g)),
        AccumulatorState::Stratified(s) => {
            let StratifiedAccumulatorState {
                plan,
                config,
                strata,
                pooled: reference,
                histograms: _,
            } = s.as_ref();
            AccumulatorState::Stratified(Box::new(StratifiedAccumulatorState {
                plan: plan.clone(),
                config: config.clone(),
                strata: strata.clone(),
                pooled: reference.as_ref().map(|p| Box::new(pooled(p))),
                histograms: Vec::new(),
            }))
        }
        _ => unreachable!("only histogram accumulators use shared layouts"),
    }
}

#[cfg(feature = "gammaloop")]
mod byte_blob {
    use serde::{
        Deserializer, Serializer,
        de::{Error, SeqAccess, Visitor},
    };
    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl<'de> Visitor<'de> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a byte blob or a legacy byte sequence")
            }
            fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }
            fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(v)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
                while let Some(byte) = seq.next_element()? {
                    bytes.push(byte)
                }
                Ok(bytes)
            }
        }
        deserializer.deserialize_byte_buf(Bytes)
    }
}

#[cfg(test)]
pub(crate) fn encode_for_queue(state: &AccumulatorState) -> Result<EncodedAccumulator, StoreError> {
    QueueEncoder::default().encode(state)
}

pub(crate) fn load_schema(id: &str, bytes: &[u8]) -> Result<AccumulatorSchema, StoreError> {
    #[cfg(feature = "gammaloop")]
    {
        let actual = format!("{:x}", Sha256::digest(bytes));
        if actual != id {
            return Err(StoreError::store("accumulator schema hash mismatch"));
        }
        let layouts: Vec<crate::evaluation::observables::ObservableSnapshotBundle> = unpack(bytes)?;
        for layout in &layouts {
            if crate::GammaLoopAccumulatorState::cleared_bundle(layout) != *layout {
                return Err(StoreError::store("accumulator schema contains sample data"));
            }
        }
        Ok(AccumulatorSchema {
            bundles: layouts.into_iter().map(Arc::new).collect(),
        })
    }
    #[cfg(not(feature = "gammaloop"))]
    {
        let _ = (id, bytes);
        Err(StoreError::store(
            "histogram batch payload requires the gammaloop feature",
        ))
    }
}

fn decode_shared(bytes: &[u8], schema: &AccumulatorSchema) -> Result<AccumulatorState, StoreError> {
    #[cfg(feature = "gammaloop")]
    {
        use crate::evaluation::{observable_wire::Decoder, wire::Input};
        let mut payload: SharedAccumulator = unpack(bytes)?;
        if payload.bundles.len() != schema.bundles.len() || payload.bundles.is_empty() {
            return Err(StoreError::store(
                "accumulator schema layout count mismatch",
            ));
        }
        let mut bundles = Vec::new();
        for (data, layout) in payload.bundles.into_iter().zip(&schema.bundles) {
            let decoder = Decoder::with_cached_schema(layout.clone());
            let mut input = Input(&data.values);
            let mut bundle = decoder
                .read_bundle(&mut input)
                .map_err(|e| StoreError::store(e.to_string()))?;
            if !input.0.is_empty() || data.samples.len() != bundle.histograms.len() {
                return Err(StoreError::store("invalid accumulated histogram row"));
            }
            for (h, count) in bundle.histograms.values_mut().zip(data.samples) {
                h.sample_count = count;
            }
            bundles.push(bundle);
        }
        let mut bundles = bundles.into_iter();
        match &mut payload.state {
            AccumulatorState::Gammaloop(g) if schema.bundles.len() == 1 => {
                g.bundle = bundles.next().unwrap()
            }
            AccumulatorState::Stratified(g) if g.pooled.is_some() => {
                g.pooled.as_mut().unwrap().bundle = bundles.next().unwrap();
                g.histograms = bundles.collect();
            }
            _ => {
                return Err(StoreError::store(
                    "accumulator schema does not match accumulator kind",
                ));
            }
        }
        payload
            .state
            .validate_values()
            .map_err(|e| StoreError::store(e.to_string()))?;
        Ok(payload.state)
    }
    #[cfg(not(feature = "gammaloop"))]
    {
        let _ = (bytes, schema);
        Err(StoreError::store(
            "histogram batch payload requires the gammaloop feature",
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
    assert_eq!(decoded.to_json().unwrap(), state.to_json().unwrap());
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "gammaloop")]
    fn histogram_state() -> AccumulatorState {
        use serde_json::json;
        let empty = json!({"x_min":null,"x_max":null,"bin_id":null,"label":null,"entry_count":0,"sum_weights":0.0,"sum_weights_squared":0.0,"mitigated_fill_count":0});
        let histogram = json!({"kind":"continuous","title":"H E","type_description":"AL","phase":"real","value_transform":"identity","supports_misbinning_mitigation":true,"x_min":0.0,"x_max":1.0,"sample_count":2,"log_x_axis":false,"log_y_axis":false,"discrete_min_bin_id":null,"discrete_ordering":null,"bins":[{"x_min":0.0,"x_max":1.0,"bin_id":null,"label":null,"entry_count":2,"sum_weights":3.0,"sum_weights_squared":5.0,"mitigated_fill_count":0}],"underflow_bin":empty,"overflow_bin":empty,"statistics":{"in_range_entry_count":2,"nan_value_count":0,"mitigated_pair_count":0}});
        let mut state = crate::GammaLoopAccumulatorState {
            bundle: serde_json::from_value(
                json!({"histograms":{"h_002":histogram,"h_010":histogram}}),
            )
            .unwrap(),
            ..Default::default()
        };
        for value in [1., 2.] {
            state
                .estimate
                .ingest_vector(&[value, 0.], &crate::Point::new(vec![0.5], vec![], 1.))
                .unwrap();
        }
        AccumulatorState::Gammaloop(state)
    }

    #[cfg(feature = "gammaloop")]
    fn unpack_queue(encoded: &EncodedAccumulator) -> AccumulatorState {
        let schema = encoded.schema.as_ref().unwrap();
        decode_shared(
            &encoded.bytes,
            &load_schema(&schema.id, &schema.bytes).unwrap(),
        )
        .unwrap()
    }

    #[cfg(feature = "gammaloop")]
    #[test]
    fn byte_blobs_preserve_both_directions_of_v1_compatibility() {
        #[derive(Serialize, Deserialize)]
        struct LegacyBundle {
            samples: Vec<usize>,
            values: Vec<u8>,
        }
        #[derive(Serialize, Deserialize)]
        struct LegacyShared {
            state: AccumulatorState,
            bundles: Vec<LegacyBundle>,
        }
        let state = histogram_state();
        let mut encoded = QueueEncoder::default().encode(&state).unwrap();
        // Old Vec<u8> readers accept binary blobs. New readers accept old arrays.
        let legacy: LegacyShared = unpack(&encoded.bytes).unwrap();
        assert!(!legacy.bundles[0].values.is_empty());
        assert_eq!(
            unpack_queue(&encoded).to_json().unwrap(),
            state.to_json().unwrap()
        );
        encoded.bytes = pack(&legacy).unwrap();
        assert_eq!(
            unpack_queue(&encoded).to_json().unwrap(),
            state.to_json().unwrap()
        );
    }

    #[cfg(feature = "gammaloop")]
    #[test]
    fn schema_cache_reuses_numeric_updates_and_detects_layout_changes() {
        let original = histogram_state();
        let mut encoder = QueueEncoder::default();
        let first = encoder.encode(&original).unwrap();
        let mut changed = original.clone();
        let AccumulatorState::Gammaloop(state) = &mut changed else {
            unreachable!()
        };
        state.bundle.histograms.get_mut("h_002").unwrap().bins[0].sum_weights = 4.;
        let second = encoder.encode(&changed).unwrap();
        assert!(Arc::ptr_eq(
            first.schema.as_ref().unwrap(),
            second.schema.as_ref().unwrap()
        ));
        assert_eq!(
            unpack_queue(&second).to_json().unwrap(),
            changed.to_json().unwrap()
        );
        for change in 0..5 {
            let mut changed = original.clone();
            let AccumulatorState::Gammaloop(state) = &mut changed else {
                unreachable!()
            };
            let histogram = state.bundle.histograms.get_mut("h_002").unwrap();
            match change {
                0 => histogram.title = "new title".into(),
                1 => histogram.log_y_axis = true,
                2 => histogram.bins[0].label = Some("new label".into()),
                3 => histogram.bins[0].x_max = Some(0.5),
                _ => {
                    let h = state.bundle.histograms.remove("h_002").unwrap();
                    state.bundle.histograms.insert("h_020".into(), h);
                }
            }
            let encoded = encoder.encode(&changed).unwrap();
            assert_ne!(
                encoded.schema.as_ref().unwrap().id,
                first.schema.as_ref().unwrap().id
            );
            assert_eq!(
                unpack_queue(&encoded).to_json().unwrap(),
                changed.to_json().unwrap()
            );
        }
    }

    #[test]
    fn versioned_payload_roundtrips_and_rejects_corruption() {
        let state = AccumulatorState::empty_scalar();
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
        assert_eq!(
            state.to_json().unwrap(),
            AccumulatorPayload::LegacyJson(state.to_json().unwrap().to_string())
                .decode()
                .unwrap()
                .to_json()
                .unwrap()
        );
    }

    #[test]
    fn compressed_frame_must_finish_exactly_at_its_declared_boundary() {
        let encoded = encode(&AccumulatorState::empty_scalar()).unwrap();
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
