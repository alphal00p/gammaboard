//! GammaBoard FastSecDec reference integration, with no integration loop.
//! Prepare: `fastsecdec-worker prepare /absolute/path/triangle.fsd`.
//! Worker args: {"artifact":"/absolute/path/triangle.fsd","q2":1.0,
//!               "coordinate_mode":"padded"} (or "explicit").
//! The discrete axis enumerates native sectors followed by one exact-offset sector.
//! GammaBoard alone applies the sampling weights and reduces Laurent vectors.
use std::{io::Write, ops::ControlFlow};

use fastsecdec::{
    Atom,
    generation::{GenerationOptions, generate},
    kernel::{KernelSet, WeightedEvaluationContext},
    parametric::{
        FactorRole, ParametricDomain, ParametricIntegrand, ParametricTerm, PolynomialFactor,
    },
};
use serde_json::{Value, json};
use symbolica::{parse, symbol};

#[path = "coordinates.rs"]
mod coordinates;
#[path = "fixture.rs"]
mod fixture;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
#[path = "../../common/wire.rs"]
mod wire;
use coordinates::CoordinateMode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const COMPONENTS: [&str; 3] = ["eps_m2", "eps_m1", "eps_0"];

fn prepare(path: &str) -> Result<Value> {
    // Standard projective massless triangle at p1²=p2²=0, s=-1, D=4-2ε,
    // with measure d^Dk/(i*pi^(D/2)); no exp(gamma_E*epsilon) rescaling.
    let factor =
        |polynomial, exponent| PolynomialFactor::new(polynomial, exponent, FactorRole::Singularity);
    let input = ParametricIntegrand::new(
        vec![symbol!("x"), symbol!("y"), symbol!("z")],
        symbol!("eps"),
        ParametricDomain::ProjectiveSimplex,
        vec![ParametricTerm::new(
            parse!("-gamma(1+eps)"),
            vec![Atom::Zero; 3],
            vec![
                factor(parse!("x+y+z"), parse!("-1+2*eps")),
                factor(parse!("x*z"), parse!("-1-eps")),
            ],
        )],
    )?;
    let generated = generate(
        &input,
        &GenerationOptions {
            max_order: 0,
            ..Default::default()
        },
        |_| ControlFlow::Continue(()),
    )?;
    let kernels = generated.compile()?;
    std::fs::write(path, kernels.to_bytes()?)?;
    fixture::write_manifest(path, "massless_triangle", kernels.content_id())?;
    let mut worker = Worker::new(kernels)?;
    worker.set_scale(1.0)?;
    Ok(json!({"descriptor": worker.descriptor(), "metadata": worker.metadata}))
}

struct Worker {
    sectors: Vec<WeightedEvaluationContext>,
    exact: Vec<f64>,
    dimensions: Vec<usize>,
    coordinate_mode: CoordinateMode,
    q2: f64,
    dimension_fixture: bool,
    metadata: Value,
    evaluated: usize,
}

impl Worker {
    fn new(kernels: KernelSet) -> Result<Self> {
        if kernels.orders() != [-2, -1, 0]
            || kernels
                .components()
                .iter()
                .any(|c| *c != fastsecdec::status::CoefficientComponent::Real)
            || !kernels.parameters_bound()
        {
            return Err("expected bound real artifact with orders [-2,-1,0]".into());
        }
        let mut dimensions: Vec<_> = kernels.sectors().iter().map(|s| s.dimension()).collect();
        dimensions.push(0); // The exact-offset branch has no native coordinates.
        let gamma = std::f64::consts::EULER_GAMMA;
        let metadata = json!({
            "engine": "FastSecDec native Rust",
            "integral_kind": "massless_triangle",
            "integral": "massless one-loop triangle, p1^2=p2^2=0, s=-1, D=4-2*epsilon",
            "normalization": "d^Dk/(i*pi^(D/2)); no Euler-gamma measure multiplier",
            "analytic_formula": "-Gamma(1+epsilon)*Gamma(1-epsilon)^2/(epsilon^2*Gamma(1-2*epsilon))",
            "components": COMPONENTS,
            "orders": kernels.orders(),
            "analytic_coefficients": [-1.0, gamma, std::f64::consts::PI.powi(2)/12.0-gamma*gamma/2.0],
            "native_sector_count": kernels.sectors().len(),
            "native_sector_dimensions": kernels.sectors().iter().map(|s| s.dimension()).collect::<Vec<_>>(),
            "exact_sector_id": kernels.sectors().len(),
            "exact_coefficients": kernels.exact_coefficients(),
            "content_id": kernels.content_id(),
            "sampling": "counting measure over native sectors plus exact-offset sector; unit cube continuous measure; GammaBoard applies outer weights",
            "precision": "native FastSecDec complete-vector precision rescue; unit evaluation weight because process API does not supply outer sampling weights"
        });
        let mut worker = Self {
            sectors: (0..kernels.sectors().len())
                .map(|id| kernels.evaluation_context(id, Default::default()))
                .collect::<std::result::Result<_, _>>()?,
            exact: kernels.exact_coefficients().to_vec(),
            dimensions,
            coordinate_mode: CoordinateMode::default(),
            q2: 1.0,
            dimension_fixture: false,
            metadata,
            evaluated: 0,
        };
        worker.set_coordinate_mode(CoordinateMode::default());
        Ok(worker)
    }

    fn set_coordinate_mode(&mut self, mode: CoordinateMode) {
        self.coordinate_mode = mode;
        self.metadata["coordinate_mode"] = json!(mode.name());
        self.metadata["sector_dimensions"] = json!(self.dimensions);
        self.metadata["coordinate_layout"] = json!(match mode {
            CoordinateMode::Padded =>
                "common maximum-dimensional unit cube; each native sector uses its leading coordinates; exact branch ignores coordinates",
            CoordinateMode::Explicit =>
                "one branch per sector with its native dimension; exact-offset branch has dimension zero; variable-width rows require continuous offsets",
        });
    }

    fn set_scale(&mut self, q2: f64) -> Result<()> {
        if !q2.is_finite() || q2 <= 0.0 {
            return Err("q2 must be finite and positive".into());
        }
        if self.dimension_fixture {
            if q2 != 1.0 {
                return Err("dimension fixture only supports q2=1".into());
            }
            self.metadata["q2"] = json!(1.0);
            return Ok(());
        }
        self.q2 = q2;
        let gamma = std::f64::consts::EULER_GAMMA;
        let reference = self.scale([
            -1.0,
            gamma,
            std::f64::consts::PI.powi(2) / 12.0 - gamma * gamma / 2.0,
        ]);
        if reference.iter().any(|v| !v.is_finite()) {
            return Err("q2 causes reference overflow".into());
        }
        self.metadata["q2"] = json!(q2);
        self.metadata["integral"] =
            json!("massless one-loop triangle, p1^2=p2^2=0, s=-q2, D=4-2*epsilon");
        self.metadata["scale_rule"] = json!(
            "exact homogeneity: I(q2,epsilon)=(q2)^(-1-epsilon)*I(1,epsilon); apply triangular Laurent-vector mixing after native evaluation"
        );
        self.metadata["analytic_formula"] = json!(
            "-(q2)^(-1-epsilon)*Gamma(1+epsilon)*Gamma(1-epsilon)^2/(epsilon^2*Gamma(1-2*epsilon))"
        );
        self.metadata["analytic_coefficients"] = json!(reference);
        Ok(())
    }

    fn mark_dimension_fixture(&mut self) {
        self.dimension_fixture = true;
        self.metadata["fixture_construction"] = json!(
            "analytic endpoint subtraction into exact 1/epsilon², native 1D -2*x^epsilon/(epsilon*(1+x)), and native 2D (x*y)^epsilon/((1+x)*(1+y)); each generated and compiled by FastSecDec, combined with its public indexed artifact API"
        );
        self.metadata["integral_kind"] = json!("dimension_fixture");
        self.metadata["integral"] = json!(
            "unit-square endpoint fixture: integral x^(epsilon-1)*y^(epsilon-1)/((1+x)*(1+y)) dx dy"
        );
        self.metadata["normalization"] =
            json!("ordinary unit-square measure dx dy; no loop-integral normalization");
        self.metadata["analytic_formula"] = json!("[integral_0^1 x^(epsilon-1)/(1+x) dx]^2");
        self.metadata["analytic_coefficients"] = json!([
            1.0,
            -2.0 * 2.0_f64.ln(),
            2.0_f64.ln().powi(2) + std::f64::consts::PI.powi(2) / 6.0
        ]);
        self.metadata["scale_rule"] =
            json!("fixture has no momentum scale; only q2=1 is supported");
    }

    fn scale(&self, v: [f64; 3]) -> [f64; 3] {
        let l = self.q2.ln();
        [
            v[0] / self.q2,
            (v[1] - l * v[0]) / self.q2,
            (v[2] - l * v[1] + l * l * v[0] / 2.0) / self.q2,
        ]
    }

    fn descriptor(&self) -> Value {
        json!({
            "domain": self.coordinate_mode.domain(&self.dimensions),
            "components": COMPONENTS,
            "observables": false, "details": false, "diagnostics": false
        })
    }

    fn evaluate(
        &mut self,
        params: &Value,
        binary: &[u8],
        selected: bool,
    ) -> Result<(Value, Vec<u8>)> {
        let batch = self
            .coordinate_mode
            .decode(params, binary, &self.dimensions)?;
        let count = batch.sectors.len();
        let selection = if selected { &params["outputs"] } else { params };
        for channel in ["observables", "details", "diagnostics"] {
            if selection[channel].as_bool().unwrap_or(false) {
                return Err(format!("unsupported output channel {channel}").into());
            }
        }
        let names: Vec<String> = match selection.get("components") {
            Some(value) => serde_json::from_value(value.clone())?,
            None if !selected => COMPONENTS.iter().map(|s| s.to_string()).collect(),
            None => return Err("missing output components".into()),
        };
        let columns: Vec<usize> = names
            .iter()
            .map(|name| {
                COMPONENTS
                    .iter()
                    .position(|candidate| candidate == name)
                    .ok_or_else(|| format!("unknown component {name}"))
            })
            .collect::<std::result::Result<_, _>>()?;
        let encoding = params["encoding"].as_str();
        if selected && !matches!(encoding, Some("json" | "gammaboard-evaluation-binary-v1")) {
            return Err("unsupported selected-output encoding".into());
        }
        // Group native vector batches by sector, then restore original sample order.
        let mut grouped = vec![Vec::new(); self.sectors.len() + 1];
        for (row, &sector) in batch.sectors.iter().enumerate() {
            grouped[sector].push(row);
        }
        let mut values = vec![[0.0; 3]; count];
        for (id, rows) in grouped.iter().enumerate() {
            if id == self.sectors.len() {
                for &row in rows {
                    values[row].copy_from_slice(&self.exact);
                }
                continue;
            }
            if rows.is_empty() {
                continue;
            }
            let context = &mut self.sectors[id];
            let dimension = context.dimension();
            let points: Vec<f64> = rows
                .iter()
                .flat_map(|&row| {
                    batch.continuous
                        [batch.continuous_offsets[row]..batch.continuous_offsets[row] + dimension]
                        .iter()
                        .copied()
                })
                .collect();
            let mut output = vec![0.0; rows.len() * 3];
            context.evaluate_weighted_batch(&points, &vec![1.0; rows.len()], &mut output)?;
            for (&row, value) in rows.iter().zip(output.chunks_exact(3)) {
                values[row].copy_from_slice(value);
            }
        }
        for row in &mut values {
            *row = self.scale(*row);
        }
        if values.iter().flatten().any(|v| !v.is_finite()) {
            return Err("nonfinite result".into());
        }
        self.evaluated += count;
        if selected && encoding == Some("json") {
            let samples: Vec<_> = values
                .iter()
                .map(|row| {
                    json!({
                        "values": columns.iter().map(|&column| row[column]).collect::<Vec<_>>()
                    })
                })
                .collect();
            Ok((json!({"samples": samples}), Vec::new()))
        } else {
            let data = values
                .iter()
                .flat_map(|row| columns.iter().flat_map(move |&c| row[c].to_le_bytes()))
                .collect();
            let reply = if selected {
                json!({"encoding": "gammaboard-evaluation-binary-v1"})
            } else {
                json!({})
            };
            Ok((reply, data))
        }
    }
}

fn serve(writer: &mut impl Write) -> Result<()> {
    let mut reader = std::io::stdin().lock();
    let mut worker: Option<Worker> = None;
    while let Some(request) = wire::read_request(&mut reader)? {
        let shutdown = request.method == "shutdown";
        let result = (|| -> Result<(Value, Vec<u8>)> {
            match request.method.as_str() {
                "initialize" => {
                    if worker.is_some() {
                        return Err("already initialized".into());
                    }
                    if request.params["protocol"] != "gammaboard-jsonrpc-v10"
                        || request.params["role"] != "evaluator"
                    {
                        return Err("unsupported protocol or role".into());
                    }
                    if !request.binary.is_empty() {
                        return Err("initialize takes no binary data".into());
                    }
                    let path = request.params["args"]["artifact"]
                        .as_str()
                        .ok_or("args.artifact is required")?;
                    let mut loaded = fixture::load(path)?;
                    let q2 = match request.params["args"].get("q2") {
                        Some(value) => value.as_f64().ok_or("q2 must be numeric")?,
                        None => 1.0,
                    };
                    loaded.set_scale(q2)?;
                    loaded.set_coordinate_mode(CoordinateMode::from_args(&request.params["args"])?);
                    let reply = json!({
                        "ok": true, "evaluation_protocol": "gammaboard-evaluation-v1",
                        "evaluation_encodings": ["gammaboard-evaluation-binary-v1", "json"], "descriptor": loaded.descriptor(),
                        "metadata": loaded.metadata
                    });
                    worker = Some(loaded);
                    Ok((reply, Vec::new()))
                }
                "evaluate" | "eval_batch" => worker.as_mut().ok_or("not initialized")?.evaluate(
                    &request.params,
                    &request.binary,
                    request.method == "evaluate",
                ),
                "metadata" => Ok((
                    worker.as_ref().ok_or("not initialized")?.metadata.clone(),
                    Vec::new(),
                )),
                "diagnostics" => {
                    worker.as_ref().ok_or("not initialized")?;
                    Ok((json!({"diagnostics": {}}), Vec::new()))
                }
                "shutdown" => {
                    worker.as_ref().ok_or("not initialized")?;
                    Ok((json!({"ok": true}), Vec::new()))
                }
                other => Err(format!("unknown method: {other}").into()),
            }
        })();
        match result {
            Ok((value, bytes)) => wire::send_result(writer, request.id, value, &bytes)?,
            Err(error) => wire::send_error(writer, request.id, &error.to_string())?,
        }
        if shutdown {
            break;
        }
    }
    Ok(())
}

// Native algebra libraries can log to stdout. Keep protocol bytes on a private
// descriptor, and redirect ordinary native stdout to stderr before loading.
#[cfg(unix)]
fn protocol_stdout() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
    }
    std::io::stdout().flush()?;
    // SAFETY: dup returns a new owned descriptor; stdout/stderr are standard FDs.
    let fd = unsafe { dup(1) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    if unsafe { dup2(2, 1) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

fn main() -> Result<()> {
    let mut output = protocol_stdout()?;
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("prepare") if args.len() == 3 => writeln!(
            output,
            "{}",
            serde_json::to_string_pretty(&prepare(&args[2])?)?
        )?,
        Some("prepare-dimension-fixture") if args.len() == 3 => writeln!(
            output,
            "{}",
            serde_json::to_string_pretty(&fixture::prepare(&args[2])?)?
        )?,
        Some("inspect") if args.len() == 3 => {
            let mut worker = fixture::load(&args[2])?;
            worker.set_scale(1.0)?;
            writeln!(
                output,
                "{}",
                json!({"descriptor": worker.descriptor(), "metadata": worker.metadata})
            )?;
        }
        None => serve(&mut output)?,
        _ => {
            return Err(
                "usage: fastsecdec-worker [prepare|prepare-dimension-fixture|inspect ARTIFACT]"
                    .into(),
            );
        }
    }
    Ok(())
}
