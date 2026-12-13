use gammaboard_process::{Error, Result};

/// The integrand: a different linear or quadratic form on each discrete path.
pub fn branching_domain_value(discrete: &[i64], continuous: &[f64]) -> Result<f64> {
    match (discrete, continuous) {
        ([0], [x, y, z]) => Ok(x + 2.0 * y + 3.0 * z),
        ([1, 0], [x]) => Ok(10.0 + x * x),
        ([1, 1, d2], xs) if (0..=4).contains(d2) && xs.len() == 5 => Ok(20.0
            + *d2 as f64
            + xs.iter()
                .enumerate()
                .map(|(index, value)| (index as f64 + 1.0) * value)
                .sum::<f64>()),
        _ => Err(Error::msg(format!(
            "unsupported discrete path {discrete:?} with {} continuous coordinates",
            continuous.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::branching_domain_value;

    #[test]
    fn evaluates_all_branch_shapes() {
        assert_eq!(
            branching_domain_value(&[0], &[1.0, 2.0, 3.0]).unwrap(),
            14.0
        );
        assert_eq!(branching_domain_value(&[1, 0], &[4.0]).unwrap(), 26.0);
        assert_eq!(
            branching_domain_value(&[1, 1, 3], &[1.0, 1.0, 1.0, 1.0, 1.0]).unwrap(),
            38.0
        );
        assert!(branching_domain_value(&[1, 0], &[4.0, 1.0]).is_err());
        assert!(branching_domain_value(&[1, 1, 5], &[1.0; 5]).is_err());
        assert!(branching_domain_value(&[2], &[1.0]).is_err());
    }
}
