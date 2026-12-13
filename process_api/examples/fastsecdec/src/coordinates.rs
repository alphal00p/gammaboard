//! The two GammaBoard domains a FastSecDec sector decomposition can be sampled on.
use super::{Result, Value};
use gammaboard_process::{Domain, DomainBranch};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CoordinateMode {
    #[default]
    Padded,
    Explicit,
}

impl CoordinateMode {
    pub(super) fn from_args(args: &Value) -> Result<Self> {
        match args.get("coordinate_mode") {
            None => Ok(Self::default()),
            Some(value) => Ok(serde_json::from_value(value.clone())?),
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Padded => "padded",
            Self::Explicit => "explicit",
        }
    }

    pub(super) fn domain(self, dimensions: &[usize]) -> Domain {
        match self {
            Self::Padded => Domain::rectangular_with_cardinalities(
                dimensions.iter().copied().max().unwrap_or(0),
                [dimensions.len()],
            ),
            Self::Explicit => Domain::discrete(
                Some("sector".to_string()),
                dimensions.iter().enumerate().map(|(index, &dimension)| {
                    DomainBranch::new(index, Domain::continuous(dimension))
                }),
            ),
        }
    }
}
