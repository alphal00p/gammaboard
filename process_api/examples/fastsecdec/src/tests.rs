use super::*;
use std::sync::OnceLock;

fn native() -> KernelSet {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    KernelSet::from_bytes(BYTES.get_or_init(|| fixture::kernels().unwrap().to_bytes().unwrap()))
        .unwrap()
}

fn worker(mode: CoordinateMode) -> Worker {
    let mut worker = Worker::new(native()).unwrap();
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
        "outputs": {"components": COMPONENTS}, "encoding": "json"}),
        binary,
    )
}

fn assert_samples_close(actual: &Value, expected: &Value) {
    let actual = actual["samples"].as_array().unwrap();
    let expected = expected["samples"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(expected) {
        let actual = actual["values"].as_array().unwrap();
        let expected = expected["values"].as_array().unwrap();
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            let (actual, expected) = (actual.as_f64().unwrap(), expected.as_f64().unwrap());
            assert!(
                (actual - expected).abs() <= 1e-12 * expected.abs().max(1.0),
                "{actual} != {expected}"
            );
        }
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
    let (baseline, _) = padded.evaluate(&params, &data, true).unwrap();
    let (params, data) = request(&padded, &ids, 0.97);
    assert_samples_close(&padded.evaluate(&params, &data, true).unwrap().0, &baseline);
    let (mut params, data) = request(&explicit, &ids, 0.0);
    assert_samples_close(
        &explicit.evaluate(&params, &data, true).unwrap().0,
        &baseline,
    );
    params["outputs"]["components"] = json!(["eps_0", "eps_m2"]);
    let (subset, _) = explicit.evaluate(&params, &data, true).unwrap();
    for (full, subset) in baseline["samples"]
        .as_array()
        .unwrap()
        .iter()
        .zip(subset["samples"].as_array().unwrap())
    {
        assert_samples_close(
            &json!({"samples": [subset]}),
            &json!({"samples": [{
                "values": [full["values"][2], full["values"][0]]
            }]}),
        );
    }
    params["encoding"] = json!("gammaboard-evaluation-binary-v1");
    let (_, binary) = explicit.evaluate(&params, &data, true).unwrap();
    let expected: Vec<u8> = subset["samples"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|sample| {
            sample["values"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|value| value.as_f64().unwrap().to_le_bytes())
        })
        .collect();
    assert_eq!(binary, expected);
    for (row, &id) in ids.iter().enumerate() {
        if id == padded.sectors.len() {
            assert_eq!(baseline["samples"][row]["values"], json!(padded.exact));
        }
    }
    assert_eq!(
        explicit.descriptor()["domain"]["discrete"]["branches"]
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
        assert!(worker.evaluate(&bad, &data, true).is_err());
    }
    let mut bad = params.clone();
    bad.as_object_mut().unwrap().remove("xs_continuous_offsets");
    assert!(worker.evaluate(&bad, &data, true).is_err());
    for length in [0, data.len() - 1, data.len() + 1] {
        let mut bytes = data.clone();
        bytes.resize(length, 0);
        assert!(worker.evaluate(&params, &bytes, true).is_err());
    }
    let mut bad = params.clone();
    bad["nr_samples"] = json!(u64::MAX);
    assert!(worker.evaluate(&bad, &data, true).is_err());
    let mut bad = params.clone();
    bad["xs_discrete_offsets"] = json!(vec![0; ids.len() + 1]);
    assert!(worker.evaluate(&bad, &data, true).is_err());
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
    assert!(worker.evaluate(&bad, &data, true).is_err());
    let mut bytes = data.clone();
    bytes[..8].copy_from_slice(&(-1i64).to_le_bytes());
    assert!(worker.evaluate(&params, &bytes, true).is_err());
    let mut bytes = data.clone();
    bytes[..8].copy_from_slice(&(worker.dimensions.len() as i64).to_le_bytes());
    assert!(worker.evaluate(&params, &bytes, true).is_err());
    let mut bytes = data.clone();
    bytes[ids.len() * 8..(ids.len() + 1) * 8].copy_from_slice(&f64::NAN.to_le_bytes());
    assert!(worker.evaluate(&params, &bytes, true).is_err());
    // Errors do not poison the worker.
    assert!(worker.evaluate(&params, &data, true).is_ok());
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
        assert_eq!(
            worker.evaluate(&params, &bytes, true).unwrap(),
            (json!({"samples": []}), vec![])
        );
        params
            .as_object_mut()
            .unwrap()
            .remove("xs_continuous_offsets");
        assert_eq!(
            worker.evaluate(&params, &bytes, true).is_ok(),
            mode == CoordinateMode::Padded
        );
    }
    let params = json!({"nr_samples": 2});
    let bytes: Vec<_> = [0i64, 1].into_iter().flat_map(i64::to_le_bytes).collect();
    assert!(
        CoordinateMode::Explicit
            .decode(&params, &bytes, &[0, 0])
            .is_ok()
    );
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
