//! A native endpoint-subtraction fixture with a known analytic Laurent vector.
use super::*;

pub(super) fn kernels() -> Result<KernelSet> {
    use fastsecdec::kernel::indexed::{IndexedWriter, write_unit};
    use std::io::Cursor;

    // Exact endpoint identity J(eps)=1/eps-integral_0^1 x^eps/(1+x) dx.
    // Generate each native-dimensional term of J(eps)^2 separately: the
    // general generator keeps the original common integration support.
    // The public indexed writer merges native programs and Laurent schemas.
    let x = symbol!("fixture_x");
    let y = symbol!("fixture_y");
    let pieces = [
        (vec![x], parse!("1/fixture_eps^2"), vec![Atom::Zero], vec![]),
        (
            vec![x],
            parse!("-2/fixture_eps"),
            vec![parse!("fixture_eps")],
            vec![PolynomialFactor::new(
                parse!("1+fixture_x"),
                parse!("-1"),
                FactorRole::Singularity,
            )],
        ),
        (
            vec![x, y],
            Atom::one(),
            vec![parse!("fixture_eps"), parse!("fixture_eps")],
            vec![PolynomialFactor::new(
                parse!("(1+fixture_x)*(1+fixture_y)"),
                parse!("-1"),
                FactorRole::Singularity,
            )],
        ),
    ];
    let mut writer = IndexedWriter::new(Cursor::new(Vec::new()))?;
    let mut source_index = 0;
    for (parameters, prefactor, powers, factors) in pieces {
        let input = ParametricIntegrand::new(
            parameters,
            symbol!("fixture_eps"),
            ParametricDomain::UnitCube,
            vec![ParametricTerm::new(prefactor, powers, factors)],
        )?;
        let generated = generate(
            &input,
            &GenerationOptions {
                max_order: 0,
                ..Default::default()
            },
            |_| ControlFlow::Continue(()),
        )?;
        let local = generated.compile()?;
        let source_count = local
            .generation_metadata()
            .ok_or("missing generated metadata")?
            .charts()
            .len();
        let mut records = Cursor::new(Vec::new());
        let receipts = write_unit(
            &mut records,
            &local,
            (source_index..source_index + source_count).collect(),
        )?;
        source_index += source_count;
        let mut bytes = records.get_ref().as_slice();
        for receipt in receipts {
            writer.append_record(&mut bytes, receipt)?;
        }
    }
    let (bytes, _) = writer.finish()?;
    let kernels = KernelSet::from_bytes(bytes.get_ref())?;
    let dimensions: Vec<_> = kernels.sectors().iter().map(|s| s.dimension()).collect();
    if !dimensions.contains(&1)
        || !dimensions.contains(&2)
        || kernels.exact_coefficients().iter().all(|x| *x == 0.0)
    {
        return Err(format!("dimension fixture must retain 1D, 2D, and nonzero exact contributions: dimensions={dimensions:?}, exact={:?}", kernels.exact_coefficients()).into());
    }
    Ok(kernels)
}

pub(super) fn prepare(path: &str) -> Result<Value> {
    let kernels = kernels()?;
    std::fs::write(path, kernels.to_bytes()?)?;
    write_manifest(path, "dimension_fixture", kernels.content_id())?;
    let mut worker = Worker::from_kernels(kernels)?;
    worker.mark_dimension_fixture();
    worker.set_scale(1.0)?;
    Ok(json!({"descriptor": worker.descriptor(), "metadata": worker.metadata}))
}

pub(super) fn write_manifest(path: &str, kind: &str, content_id: &str) -> Result<()> {
    std::fs::write(
        format!("{path}.gammaboard.json"),
        serde_json::to_vec_pretty(&json!({
            "kind": kind, "content_id": content_id
        }))?,
    )?;
    Ok(())
}

pub(super) fn load(path: &str) -> Result<Worker> {
    let mut worker = Worker::from_kernels(KernelSet::from_bytes(&std::fs::read(path)?)?)?;
    match std::fs::read(format!("{path}.gammaboard.json")) {
        Ok(bytes) => {
            let manifest: Value = serde_json::from_slice(&bytes)?;
            if manifest["content_id"] != worker.metadata["content_id"] {
                return Err("GammaBoard artifact sidecar content_id mismatch".into());
            }
            match manifest["kind"].as_str() {
                Some("dimension_fixture") => worker.mark_dimension_fixture(),
                Some("massless_triangle") => (),
                _ => return Err("unknown GammaBoard artifact sidecar kind".into()),
            }
        }
        // Never infer scientific interpretation from the Laurent schema alone.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(
                "GammaBoard artifact requires its matching .gammaboard.json sidecar".into(),
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(worker)
}
