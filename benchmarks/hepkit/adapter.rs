//! The migration-specific snapshot boundary; main uses an already dense bundle.
use crate::AccumulatorState;
use anyhow::Result;
use serde_json::Value;

pub(super) fn persistent(state: &AccumulatorState) -> Result<Value> {
    // A worker result is still a sparse delta; the first-reference check needs
    // its published form. Live receivers serialize directly at publication.
    if matches!(state, AccumulatorState::Gammaloop(g) if g.observable_batch.is_some()) {
        let mut state = state.clone();
        if let AccumulatorState::Gammaloop(g) = &mut state {
            g.materialize_observables()?;
        }
        return Ok(state.to_persistent_json()?);
    }
    Ok(state.to_persistent_json()?)
}
