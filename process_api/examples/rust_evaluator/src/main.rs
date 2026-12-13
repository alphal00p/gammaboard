//! A process evaluator over a nested, ragged domain, built on the Rust SDK.

mod evaluator;

use evaluator::branching_domain_value;
use gammaboard_process::{
    ensure, run_evaluator, Batch, Domain, DomainBranch, Error, EvaluationBatch, EvaluationRequest,
    Evaluator, EvaluatorDescriptor, Result,
};
use serde_json::Value;

struct BranchingDomainEvaluator {
    scale: f64,
}

/// `[0]` has three continuous coordinates, `[1, 0]` one, and `[1, 1, d2]` five.
fn domain() -> Domain {
    Domain::discrete(
        Some("d0".to_owned()),
        [
            DomainBranch::new(0, Domain::continuous(3)),
            DomainBranch::new(
                1,
                Domain::discrete(
                    Some("d1".to_owned()),
                    [
                        DomainBranch::new(0, Domain::continuous(1)),
                        DomainBranch::new(1, Domain::rectangular_with_cardinalities(5, [5])),
                    ],
                ),
            ),
        ],
    )
}

impl Evaluator for BranchingDomainEvaluator {
    fn new(_domain: Option<&Domain>, args: Value) -> Result<Self> {
        let scale = match args.get("scale") {
            None => 1.0,
            Some(scale) => scale
                .as_f64()
                .ok_or_else(|| Error::msg("args.scale must be a number"))?,
        };
        ensure!(scale.is_finite(), "args.scale must be finite");
        Ok(Self { scale })
    }

    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor::values(domain(), ["value"])
    }

    fn evaluate(&mut self, batch: &Batch, _request: &EvaluationRequest) -> Result<EvaluationBatch> {
        let values = batch
            .rows()
            .map(|row| Ok(self.scale * branching_domain_value(row.discrete, row.continuous)?))
            .collect::<Result<_>>()?;
        Ok(EvaluationBatch::values(values))
    }
}

fn main() {
    run_evaluator::<BranchingDomainEvaluator>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gammaboard_process::{serve_evaluator, wire};
    use serde_json::json;

    #[test]
    fn serves_ragged_batches_over_the_wire() {
        let mut binary: Vec<u8> = [0_i64, 1, 0, 1, 1, 4]
            .into_iter()
            .flat_map(i64::to_le_bytes)
            .collect();
        binary.extend(
            [1.0_f64, 2.0, 3.0, 4.0, 1.0, 1.0, 1.0, 1.0, 1.0]
                .into_iter()
                .flat_map(f64::to_le_bytes),
        );
        let requests = [
            (
                "initialize",
                json!({"protocol": wire::PROTOCOL, "role": "evaluator", "domain": domain(),
                       "args": {"scale": 2.0}}),
                vec![],
            ),
            (
                "evaluate",
                json!({"nr_samples": 3, "outputs": {"components": ["value"]},
                       "xs_discrete_offsets": [0, 1, 3, 6], "xs_continuous_offsets": [0, 3, 4, 9]}),
                binary,
            ),
        ];
        let mut input = Vec::new();
        for (id, (method, params, binary)) in requests.iter().enumerate() {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            wire::write_frame(&mut input, &serde_json::to_vec(&request).unwrap(), binary).unwrap();
        }
        let mut output = Vec::new();
        serve_evaluator::<BranchingDomainEvaluator>(&mut input.as_slice(), &mut output).unwrap();
        let mut output = output.as_slice();
        let mut result = || -> (Value, Vec<u8>) {
            let (json, binary) = wire::read_frame(&mut output).unwrap().unwrap();
            let result = serde_json::from_slice::<Value>(&json).unwrap()["result"].take();
            (result, binary)
        };
        assert_eq!(result().0["descriptor"]["components"], json!(["value"]));
        let values: Vec<u8> = [28.0_f64, 52.0, 78.0]
            .into_iter()
            .flat_map(f64::to_le_bytes)
            .collect();
        assert_eq!(result().1, values);
    }
}
