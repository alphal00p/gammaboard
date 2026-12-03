//! GammaBoard wire layouts; numerical evaluation remains with FastSecDec.
use super::{Result, Value, json};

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

    pub(super) fn domain(self, dimensions: &[usize]) -> Value {
        match self {
            Self::Padded => json!({"rectangular": {
                "discrete_cardinalities": [dimensions.len()],
                "continuous_dims": dimensions.iter().copied().max().unwrap_or(0)
            }}),
            Self::Explicit => json!({"discrete": {
                "axis_label": "sector", "axis_role": "integrand",
                "branches": dimensions.iter().enumerate().map(|(index, &dimension)| json!({
                    "index": index,
                    "domain": {"rectangular": {"discrete_cardinalities": [], "continuous_dims": dimension}}
                })).collect::<Vec<_>>()
            }}),
        }
    }

    fn fixed_width(self, dimensions: &[usize]) -> Option<usize> {
        match self {
            Self::Padded => Some(dimensions.iter().copied().max().unwrap_or(0)),
            Self::Explicit => dimensions
                .first()
                .copied()
                .filter(|first| dimensions.iter().all(|width| width == first)),
        }
    }

    pub(super) fn decode(
        self,
        params: &Value,
        binary: &[u8],
        dimensions: &[usize],
    ) -> Result<Batch> {
        let count = usize::try_from(params["nr_samples"].as_u64().ok_or("invalid nr_samples")?)?;
        let discrete_bytes = count.checked_mul(8).ok_or("batch too large")?;
        // Bound all subsequent count-dependent allocations by received data.
        if discrete_bytes > binary.len() || binary.len() % 8 != 0 {
            return Err("coordinate binary length mismatch".into());
        }
        offsets(params, "xs_discrete_offsets", count, Some(1), count)?;
        let continuous_len = (binary.len() - discrete_bytes) / 8;
        let fixed_width = self.fixed_width(dimensions);
        let continuous_offsets = offsets(
            params,
            "xs_continuous_offsets",
            count,
            fixed_width,
            continuous_len,
        )?;
        let sectors: Vec<usize> = binary[..discrete_bytes]
            .chunks_exact(8)
            .map(|bytes| {
                let sector = usize::try_from(i64::from_le_bytes(bytes.try_into().unwrap()))
                    .map_err(|_| "negative sector index")?;
                if sector >= dimensions.len() {
                    return Err("invalid sector index");
                }
                Ok(sector)
            })
            .collect::<std::result::Result<_, _>>()?;
        for (row, &sector) in sectors.iter().enumerate() {
            let expected = fixed_width.unwrap_or(dimensions[sector]);
            if continuous_offsets[row + 1] - continuous_offsets[row] != expected {
                return Err(format!(
                    "continuous row {row} for sector {sector} must have width {expected}"
                )
                .into());
            }
        }
        let continuous: Vec<f64> = binary[discrete_bytes..]
            .chunks_exact(8)
            .map(|bytes| f64::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        if continuous
            .iter()
            .any(|x| !x.is_finite() || !(0.0..=1.0).contains(x))
        {
            return Err("coordinates must lie in the finite unit cube".into());
        }
        Ok(Batch {
            sectors,
            continuous,
            continuous_offsets,
        })
    }
}

pub(super) struct Batch {
    pub(super) sectors: Vec<usize>,
    pub(super) continuous: Vec<f64>,
    pub(super) continuous_offsets: Vec<usize>,
}

fn offsets(
    params: &Value,
    field: &str,
    count: usize,
    fixed: Option<usize>,
    total: usize,
) -> Result<Vec<usize>> {
    let length = count.checked_add(1).ok_or("batch too large")?;
    let offsets = match params.get(field) {
        Some(value) => serde_json::from_value::<Vec<usize>>(value.clone())?,
        None => {
            let width = fixed.ok_or_else(|| format!("missing {field} for ragged domain"))?;
            if count.checked_mul(width) != Some(total) {
                return Err(format!("invalid {field} extent").into());
            }
            (0..=count).map(|row| row * width).collect()
        }
    };
    if offsets.len() != length
        || offsets.first() != Some(&0)
        || offsets.last() != Some(&total)
        || offsets.windows(2).any(|pair| pair[0] > pair[1])
    {
        return Err(format!("invalid {field}").into());
    }
    if let Some(width) = fixed {
        if offsets.windows(2).any(|pair| pair[1] - pair[0] != width) {
            return Err(format!("invalid fixed-width {field}").into());
        }
    }
    Ok(offsets)
}
