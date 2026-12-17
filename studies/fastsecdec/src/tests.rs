use super::*;
use std::sync::OnceLock;

fn native() -> KernelSet {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    KernelSet::from_bytes(BYTES.get_or_init(|| fixture::kernels().unwrap().to_bytes().unwrap()))
        .unwrap()
}

fn worker(mode: CoordinateMode) -> Worker {
    let mut worker = Worker::from_kernels(native()).unwrap();
    worker.mark_dimension_fixture();
    worker.set_scale(1.0).unwrap();
    worker.set_coordinate_mode(mode);
    worker
}

fn request(worker: &Worker, ids: &[usize], padding: f64) -> (Value, Vec<u8>) {
    let mut binary = Vec::new();
    for &id in ids {
        binary.extend_from_slice(&(id as i64).to_le_bytes());
    }
    let mut offsets = vec![0];
    let maximum = *worker.dimensions.iter().max().unwrap();
    for &id in ids {
        let native = worker.dimensions[id];
        let width = match worker.coordinate_mode {
            CoordinateMode::Padded => maximum,
            CoordinateMode::Explicit => native,
        };
        for coordinate in 0..width {
            let x = if coordinate < native {
                0.21 + coordinate as f64 * 0.26
            } else {
                padding
            };
            binary.extend_from_slice(&x.to_le_bytes());
        }
        offsets.push(offsets.last().unwrap() + width);
    }
    (
        json!({"nr_samples": ids.len(), "xs_continuous_offsets": offsets,
        "outputs": {"components": COMPONENTS}}),
        binary,
    )
}

/// Decode a request as the SDK runner does, evaluate it and return the
/// sample-major values.
fn evaluate(worker: &mut Worker, params: &Value, binary: &[u8]) -> sdk::Result<Vec<f64>> {
    let mut params = params.clone();
    let outputs = params.as_object_mut().unwrap().remove("outputs").unwrap();
    let request: EvaluationRequest = serde_json::from_value(outputs)?;
    let descriptor = worker.descriptor();
    request.validate(&descriptor)?;
    let codec = sdk::BatchCodec::new(descriptor.domain)?;
    let batch = codec.decode_evaluate(serde_json::from_value(params)?, binary)?;
    let result = Evaluator::evaluate(worker, &batch, &request)?;
    result.validate(&request, batch.len())?;
    Ok(result.values)
}

fn assert_values_close(actual: &[f64], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(expected) {
        assert!(
            (actual - expected).abs() <= 1e-12 * expected.abs().max(1.0),
            "{actual} != {expected}"
        );
    }
}

#[test]
fn native_mixed_dimensions_preserve_rows_vectors_and_ignore_padding() {
    let mut padded = worker(CoordinateMode::Padded);
    let mut explicit = worker(CoordinateMode::Explicit);
    assert!(padded.dimensions.contains(&0));
    assert!(padded.dimensions.contains(&1));
    assert!(padded.dimensions.contains(&2));
    let mut ids: Vec<_> = (0..padded.dimensions.len()).rev().collect();
    ids.extend([0, padded.sectors.len(), 0]);
    let (params, data) = request(&padded, &ids, 0.03);
    let baseline = evaluate(&mut padded, &params, &data).unwrap();
    assert_eq!(baseline.len(), ids.len() * 3);
    let (params, data) = request(&padded, &ids, 0.97);
    assert_values_close(&evaluate(&mut padded, &params, &data).unwrap(), &baseline);
    let (mut params, data) = request(&explicit, &ids, 0.0);
    assert_values_close(&evaluate(&mut explicit, &params, &data).unwrap(), &baseline);
    params["outputs"]["components"] = json!(["eps_0", "eps_m2"]);
    let subset = evaluate(&mut explicit, &params, &data).unwrap();
    let expected: Vec<f64> = baseline
        .chunks_exact(3)
        .flat_map(|row| [row[2], row[0]])
        .collect();
    assert_values_close(&subset, &expected);
    for (row, &id) in ids.iter().enumerate() {
        if id == padded.sectors.len() {
            assert_eq!(baseline[row * 3..row * 3 + 3], padded.exact);
        }
    }
    assert_eq!(
        serde_json::to_value(explicit.descriptor().domain).unwrap()["discrete"]["branches"]
            .as_array()
            .unwrap()
            .len(),
        padded.dimensions.len()
    );
    assert_eq!(explicit.metadata["coordinate_mode"], "explicit");
    assert!(explicit.set_scale(4.0).is_err());
}

#[test]
fn malformed_shapes_are_rejected_before_native_evaluation() {
    let mut worker = worker(CoordinateMode::Explicit);
    let ids: Vec<_> = (0..worker.dimensions.len()).collect();
    let (params, data) = request(&worker, &ids, 0.0);
    for invalid in [
        json!(null),
        json!([]),
        json!([1]),
        json!([0, -1]),
        json!([0, 0.5]),
        json!([0, "1"]),
    ] {
        let mut bad = params.clone();
        bad["xs_continuous_offsets"] = invalid;
        assert!(evaluate(&mut worker, &bad, &data).is_err());
    }
    let mut bad = params.clone();
    bad.as_object_mut().unwrap().remove("xs_continuous_offsets");
    assert!(evaluate(&mut worker, &bad, &data).is_err());
    for length in [0, data.len() - 1, data.len() + 1] {
        let mut bytes = data.clone();
        bytes.resize(length, 0);
        assert!(evaluate(&mut worker, &params, &bytes).is_err());
    }
    let mut bad = params.clone();
    bad["nr_samples"] = json!(u64::MAX);
    assert!(evaluate(&mut worker, &bad, &data).is_err());
    let mut bad = params.clone();
    bad["xs_discrete_offsets"] = json!(vec![0; ids.len() + 1]);
    assert!(evaluate(&mut worker, &bad, &data).is_err());
    // Same total number of coordinates, but assigned to the wrong sector rows.
    let mut bad = params.clone();
    let mut widths: Vec<_> = ids.iter().map(|&id| worker.dimensions[id]).collect();
    let first = widths.iter().position(|&n| n == 1).unwrap();
    let last = widths.iter().position(|&n| n == 2).unwrap();
    widths.swap(first, last);
    let offsets: Vec<_> = std::iter::once(0)
        .chain(widths.iter().scan(0, |sum, n| {
            *sum += n;
            Some(*sum)
        }))
        .collect();
    bad["xs_continuous_offsets"] = json!(offsets);
    assert!(evaluate(&mut worker, &bad, &data).is_err());
    let mut bytes = data.clone();
    bytes[..8].copy_from_slice(&(-1i64).to_le_bytes());
    assert!(evaluate(&mut worker, &params, &bytes).is_err());
    let mut bytes = data.clone();
    bytes[..8].copy_from_slice(&(worker.dimensions.len() as i64).to_le_bytes());
    assert!(evaluate(&mut worker, &params, &bytes).is_err());
    let mut bytes = data.clone();
    bytes[ids.len() * 8..(ids.len() + 1) * 8].copy_from_slice(&f64::NAN.to_le_bytes());
    assert!(evaluate(&mut worker, &params, &bytes).is_err());
    // Errors do not poison the worker.
    assert!(evaluate(&mut worker, &params, &data).is_ok());
}

#[test]
fn defaults_zero_rows_and_mode_validation() {
    assert_eq!(
        CoordinateMode::from_args(&json!({})).unwrap(),
        CoordinateMode::Padded
    );
    for value in [
        json!(null),
        json!(false),
        json!(1),
        json!({}),
        json!("summed"),
        json!("Explicit"),
    ] {
        assert!(CoordinateMode::from_args(&json!({"coordinate_mode": value})).is_err());
    }
    for mode in [CoordinateMode::Padded, CoordinateMode::Explicit] {
        let mut worker = worker(mode);
        let (mut params, bytes) = request(&worker, &[], 0.0);
        assert!(evaluate(&mut worker, &params, &bytes).unwrap().is_empty());
        params
            .as_object_mut()
            .unwrap()
            .remove("xs_continuous_offsets");
        assert_eq!(
            evaluate(&mut worker, &params, &bytes).is_ok(),
            mode == CoordinateMode::Padded
        );
    }
}

#[test]
fn native_fixture_integral_matches_independent_laurent_expansion() {
    let mut kernels = native();
    let mut total = kernels.exact_coefficients().to_vec();
    // Midpoints after x=t³ smooth the logarithmic 1D boundary terms. This
    // independent deterministic check uses native kernels and an explicit Jacobian.
    let n = 96usize;
    for sector in kernels.sectors_mut() {
        let dimension = sector.dimension();
        let samples = n.pow(dimension as u32);
        for mut index in 0..samples {
            let mut point = Vec::new();
            let mut weight = 1.0 / samples as f64;
            for _ in 0..dimension {
                let t = ((index % n) as f64 + 0.5) / n as f64;
                index /= n;
                point.push(t * t * t);
                weight *= 3.0 * t * t;
            }
            let mut values = [0.0; 3];
            sector.evaluate(&point, &mut values).unwrap();
            for (sum, value) in total.iter_mut().zip(values) {
                *sum += weight * value;
            }
        }
    }
    let expected = [
        1.0,
        -2.0 * 2.0_f64.ln(),
        2.0_f64.ln().powi(2) + std::f64::consts::PI.powi(2) / 6.0,
    ];
    for (actual, expected) in total.iter().zip(expected) {
        assert!((actual - expected).abs() < 0.001, "{total:?}");
    }
}

#[test]
fn fixture_sidecar_labels_reference_and_rejects_missing_or_wrong_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.fsd");
    let path = path.to_str().unwrap();
    let kernels = native();
    std::fs::write(path, kernels.to_bytes().unwrap()).unwrap();
    assert!(
        fixture::load(path).is_err(),
        "missing fixture sidecar must not select triangle scaling"
    );
    fixture::write_manifest(path, "dimension_fixture", kernels.content_id()).unwrap();
    let mut loaded = fixture::load(path).unwrap();
    assert_eq!(loaded.metadata["integral_kind"], "dimension_fixture");
    assert!(loaded.set_scale(0.25).is_err());
    fixture::write_manifest(path, "dimension_fixture", "mismatch").unwrap();
    assert!(fixture::load(path).is_err());
    std::fs::remove_file(format!("{path}.gammaboard.json")).unwrap();
    assert!(fixture::load(path).is_err());
}
