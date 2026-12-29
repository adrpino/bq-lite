//! The number of distinct values that a sketch stands for.

use std::sync::OnceLock;

const FIRST_PRECISION: u32 = 10;
const NEIGHBORS: usize = 6;

/// Largest result of linear counting that is better than the raw estimate, from precision 10 on.
const LINEAR_COUNTING_LIMITS: [f64; 9] = [
    900.0, 1800.0, 3100.0, 6500.0, 11500.0, 20000.0, 50000.0, 120_000.0, 350_000.0,
];

/// Raw estimates and their biases.
type BiasTable = (Vec<f64>, Vec<f64>);

fn bias_tables() -> &'static [BiasTable] {
    static TABLES: OnceLock<Vec<BiasTable>> = OnceLock::new();
    TABLES.get_or_init(|| {
        let numbers = |line: &str| line.split(' ').filter_map(|n| n.parse().ok()).collect();
        let mut lines = include_str!("bias.txt")
            .lines()
            .filter(|line| !line.starts_with('#'));
        std::iter::from_fn(|| Some((numbers(lines.next()?), numbers(lines.next()?)))).collect()
    })
}

fn position(precision: u32) -> usize {
    usize::try_from(precision.saturating_sub(FIRST_PRECISION)).unwrap_or(usize::MAX)
}

/// The average bias of the closest estimates in the table.
fn bias(estimate: f64, precision: u32) -> f64 {
    let Some((estimates, biases)) = bias_tables().get(position(precision)) else {
        return 0.0;
    };
    let in_table = estimates.first().is_some_and(|first| *first <= estimate)
        && estimates.last().is_some_and(|last| estimate <= *last);
    if !in_table {
        return 0.0;
    }
    let mut closest: Vec<(f64, f64)> = estimates
        .iter()
        .zip(biases)
        .map(|(known, bias)| ((known - estimate).powi(2), *bias))
        .collect();
    closest.sort_by(|a, b| a.0.total_cmp(&b.0));
    closest.truncate(NEIGHBORS);
    if let Some((distance, bias)) = closest.first() {
        if *distance <= 0.0 {
            return *bias;
        }
    }
    let weights: f64 = closest.iter().map(|(distance, _)| 1.0 / distance).sum();
    let sum: f64 = closest.iter().map(|(distance, bias)| bias / distance).sum();
    sum / weights
}

/// `buckets` and `empty` of a sketch that has no collisions to correct.
pub(super) fn linear_counting(precision: u32, used: usize) -> f64 {
    let buckets = 2.0_f64.powi(exponent(precision));
    let used = u32::try_from(used).map_or(f64::INFINITY, f64::from);
    if used >= buckets {
        return f64::INFINITY;
    }
    buckets * (buckets / (buckets - used)).ln()
}

fn exponent(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

pub(super) fn from_registers(precision: u32, registers: &[u8]) -> f64 {
    let used = registers.iter().filter(|rank| **rank != 0).count();
    let linear = linear_counting(precision, used);
    let buckets = 2.0_f64.powi(exponent(precision));
    let limit = LINEAR_COUNTING_LIMITS
        .get(position(precision))
        .copied()
        .unwrap_or(2.5 * buckets);
    if linear <= limit {
        return linear;
    }
    let sum: f64 = registers
        .iter()
        .map(|rank| 2.0_f64.powi(-i32::from(*rank)))
        .sum();
    let alpha = 0.7213 / (1.0 + 1.079 / buckets);
    let raw = alpha * buckets * buckets / sum;
    raw - bias(raw, precision)
}
