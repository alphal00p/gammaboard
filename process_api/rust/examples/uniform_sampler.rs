//! A uniform sampler over a fixed-width domain, with exact recovery.
//!
//! ```toml
//! [sampler]
//! kind = "process_sampler"
//! command = ["/path/to/uniform_sampler"]
//! args = { seed = 7 }
//! ```

use gammaboard_process::{
    ensure, run_sampler, Batch, Error, Feedback, Generation, Result, SampleBatch, Sampler,
    SamplerInit,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Everything needed to continue the stream exactly where it stopped.
#[derive(Serialize, Deserialize)]
struct State {
    rng: u64,
    generated: usize,
    sum: f64,
}

struct Uniform {
    continuous_dims: usize,
    cardinalities: Vec<usize>,
    state: State,
}

impl Uniform {
    /// SplitMix64: small, and its whole state is one integer.
    fn next(&mut self) -> u64 {
        self.state.rng = self.state.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn with_state(init: SamplerInit, state: State) -> Result<Self> {
        let (continuous_dims, _) = init
            .domain
            .fixed_rectangular_dims()
            .ok_or_else(|| Error::msg("this sampler needs a fixed-width domain"))?;
        let cardinalities = init
            .domain
            .fixed_discrete_cardinalities()
            .ok_or_else(|| Error::msg("this sampler needs fixed discrete cardinalities"))?;
        Ok(Self {
            continuous_dims,
            cardinalities,
            state,
        })
    }
}

impl Sampler for Uniform {
    fn new(init: SamplerInit) -> Result<Self> {
        let seed = match init.args.get("seed") {
            None => 0,
            Some(seed) => seed
                .as_u64()
                .ok_or_else(|| Error::msg("args.seed must be an unsigned integer"))?,
        };
        let state = State {
            rng: seed,
            generated: 0,
            sum: 0.0,
        };
        Self::with_state(init, state)
    }

    fn from_snapshot(snapshot: Value, init: SamplerInit) -> Result<Self> {
        Self::with_state(init, serde_json::from_value(snapshot)?)
    }

    fn generate(&mut self, max_samples: usize) -> Result<Generation> {
        ensure!(max_samples > 0, "max_samples must be positive");
        // Uniform over the discrete cells: each has probability 1 / cells.
        let cells: usize = self.cardinalities.iter().product();
        let mut batch = Batch::with_capacity(max_samples);
        let (mut discrete, mut continuous) = (Vec::new(), Vec::new());
        for _ in 0..max_samples {
            discrete.clear();
            continuous.clear();
            for index in 0..self.cardinalities.len() {
                let cardinality = self.cardinalities[index] as u64;
                discrete.push((self.next() % cardinality) as i64);
            }
            for _ in 0..self.continuous_dims {
                continuous.push((self.next() >> 11) as f64 / (1_u64 << 53) as f64);
            }
            batch.push(&discrete, &continuous, cells as f64);
        }
        self.state.generated += max_samples;
        // Nothing is learned, so no feedback is needed: report inference.
        Ok(Generation::Batch(SampleBatch {
            batch,
            training_remaining: None,
        }))
    }

    fn feedback(&mut self, feedback: Feedback) -> Result<()> {
        self.state.sum += feedback.values().iter().sum::<f64>();
        Ok(())
    }

    fn snapshot(&mut self) -> Result<Value> {
        Ok(serde_json::to_value(&self.state)?)
    }

    fn diagnostics(&mut self) -> Value {
        json!({"generated": self.state.generated})
    }
}

fn main() {
    run_sampler::<Uniform>()
}
