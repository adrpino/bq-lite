use std::cmp::Ordering;
use std::collections::VecDeque;

use crate::error::{BqError, BqResult};
use crate::executor::evaluator::compare_values;
use crate::types::BqValue;

use super::window_fns::set_out;

pub(super) fn is_monotonic_bounds(bounds: &[(usize, usize)], n: usize) -> bool {
    let mut prev: Option<(usize, usize)> = None;
    for &(s, e) in bounds {
        if s > e || e >= n {
            continue;
        }
        if let Some((ps, pe)) = prev {
            if s < ps || e < pe {
                return false;
            }
        }
        prev = Some((s, e));
    }
    true
}

/// Partial SUM/AVG state. `non_finite` counts `inf`/`NaN` inputs so an infinite sum of
/// finite inputs (an overflow) can be told apart from a propagated infinite input.
#[derive(Clone, Copy)]
struct FloatAgg {
    sum: f64,
    cnt: u64,
    non_finite: u64,
}

impl FloatAgg {
    const EMPTY: Self = Self {
        sum: 0.0,
        cnt: 0,
        non_finite: 0,
    };

    fn input(value: f64) -> Self {
        Self {
            sum: value,
            cnt: 1,
            non_finite: u64::from(!value.is_finite()),
        }
    }

    fn combine(self, other: Self) -> Self {
        match (self.cnt, other.cnt) {
            (0, _) => other,
            (_, 0) => self,
            (a, b) => Self {
                sum: self.sum + other.sum,
                cnt: a + b,
                non_finite: self.non_finite + other.non_finite,
            },
        }
    }
}

struct FloatWindowQueue {
    front: Vec<(FloatAgg, FloatAgg)>,
    back: Vec<(FloatAgg, FloatAgg)>,
}

impl FloatWindowQueue {
    const fn new() -> Self {
        Self {
            front: Vec::new(),
            back: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.front.clear();
        self.back.clear();
    }

    fn push(&mut self, item: FloatAgg) {
        let agg = self
            .back
            .last()
            .map_or(item, |&(_, prev)| prev.combine(item));
        self.back.push((item, agg));
    }

    fn pop(&mut self) {
        if self.front.is_empty() {
            while let Some((item, _)) = self.back.pop() {
                let agg = self
                    .front
                    .last()
                    .map_or(item, |&(_, prev)| item.combine(prev));
                self.front.push((item, agg));
            }
        }
        let _ = self.front.pop();
    }

    fn agg(&self) -> FloatAgg {
        let f = self.front.last().map_or(FloatAgg::EMPTY, |&(_, a)| a);
        let b = self.back.last().map_or(FloatAgg::EMPTY, |&(_, a)| a);
        f.combine(b)
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "SUM/AVG over mixed INT64/FLOAT64 uses IEEE-754 FLOAT64 in GoogleSQL"
)]
pub(super) fn eval_bounds_float_queue(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
    is_avg: bool,
) -> BqResult<()> {
    let n = vals.len();
    let mut queue = FloatWindowQueue::new();
    let mut cur_s = 0_usize;
    let mut cur_e = 0_usize;
    for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
        if s > e || e >= n {
            set_out(out, row_idx, BqValue::Null);
            continue;
        }
        if cur_e <= s {
            queue.clear();
            cur_s = s;
            cur_e = s;
        }
        while cur_e <= e {
            let item = match vals.get(cur_e) {
                Some(BqValue::Int64(x)) => FloatAgg::input(*x as f64),
                Some(BqValue::Float64(f)) => FloatAgg::input(*f),
                _ => FloatAgg::EMPTY,
            };
            queue.push(item);
            cur_e += 1;
        }
        while cur_s < s {
            queue.pop();
            cur_s += 1;
        }
        let a = queue.agg();
        let val = if a.cnt == 0 {
            BqValue::Null
        } else if is_avg {
            BqValue::Float64(a.sum / (a.cnt as f64))
        } else if a.sum.is_infinite() && a.non_finite == 0 {
            return Err(BqError::semantic("FLOAT64 overflow in SUM"));
        } else {
            BqValue::Float64(a.sum)
        };
        set_out(out, row_idx, val);
    }
    Ok(())
}

fn push_min_max_deque(
    deque: &mut VecDeque<usize>,
    vals: &[BqValue],
    idx: usize,
    is_min: bool,
) -> BqResult<()> {
    let Some(v) = vals.get(idx) else {
        return Ok(());
    };
    if v.is_null() || matches!(v, BqValue::Float64(f) if f.is_nan()) {
        return Ok(());
    }
    while let Some(&back_idx) = deque.back() {
        let Some(back_v) = vals.get(back_idx) else {
            break;
        };
        let ord = compare_values(v, back_v)?;
        // Equal values can differ (30 days and 1 month): the first one is the result.
        let better = if is_min {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        if ord == Some(better) {
            let _ = deque.pop_back();
        } else {
            break;
        }
    }
    deque.push_back(idx);
    Ok(())
}

pub(super) fn eval_bounds_min_max(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
    is_min: bool,
) -> BqResult<bool> {
    let n = vals.len();
    if !is_monotonic_bounds(bounds, n) {
        return Ok(false);
    }
    let mut p_nan = Vec::with_capacity(n + 1);
    p_nan.push(0_usize);
    let mut nans = 0_usize;
    for v in vals {
        if matches!(v, BqValue::Float64(f) if f.is_nan()) {
            nans += 1;
        }
        p_nan.push(nans);
    }
    let mut deque: VecDeque<usize> = VecDeque::new();
    let mut pushed = 0_usize;
    for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
        if s > e || e >= n {
            set_out(out, row_idx, BqValue::Null);
            continue;
        }
        if pushed < s {
            deque.clear();
            pushed = s;
        }
        while pushed <= e {
            push_min_max_deque(&mut deque, vals, pushed, is_min)?;
            pushed += 1;
        }
        while deque.front().is_some_and(|&i| i < s) {
            let _ = deque.pop_front();
        }
        let has_nan = p_nan.get(e + 1).copied().unwrap_or(0) > p_nan.get(s).copied().unwrap_or(0);
        let val = if has_nan {
            BqValue::Float64(f64::NAN)
        } else if let Some(&best_idx) = deque.front() {
            vals.get(best_idx).cloned().unwrap_or(BqValue::Null)
        } else {
            BqValue::Null
        };
        set_out(out, row_idx, val);
    }
    Ok(true)
}

#[cfg(test)]
mod float_queue_tests {
    use super::eval_bounds_float_queue;
    use crate::error::BqErrorKind;
    use crate::types::BqValue;

    fn run(vals: &[BqValue], bounds: &[(usize, usize)], is_avg: bool) -> Vec<BqValue> {
        let indices: Vec<usize> = (0..bounds.len()).collect();
        let mut out = vec![BqValue::Null; bounds.len()];
        eval_bounds_float_queue(vals, &indices, bounds, &mut out, is_avg).unwrap();
        out
    }

    #[test]
    fn sliding_sum_and_avg_happy_path_with_nulls() {
        let vals = [BqValue::Float64(1.5), BqValue::Null, BqValue::Int64(2)];
        let bounds = [(0, 0), (0, 1), (1, 2)];
        assert_eq!(
            run(&vals, &bounds, false),
            vec![
                BqValue::Float64(1.5),
                BqValue::Float64(1.5),
                BqValue::Float64(2.0)
            ]
        );
        assert_eq!(run(&vals, &bounds, true)[1], BqValue::Float64(1.5));
        assert_eq!(run(&[BqValue::Null], &[(0, 0)], false), vec![BqValue::Null]);
    }

    #[test]
    fn sliding_sum_overflow_of_finite_inputs_errors() {
        let vals = [BqValue::Float64(1.1e308), BqValue::Float64(1.2e308)];
        let mut out = vec![BqValue::Null; 2];
        let err = eval_bounds_float_queue(&vals, &[0, 1], &[(0, 0), (0, 1)], &mut out, false)
            .unwrap_err();
        assert_eq!(err.kind, BqErrorKind::Semantic);
        assert_eq!(err.message, "FLOAT64 overflow in SUM");
    }

    #[test]
    fn sliding_sum_propagates_infinite_input_and_frames_after_it() {
        let vals = [
            BqValue::Float64(f64::INFINITY),
            BqValue::Float64(1.0e308),
            BqValue::Float64(1.0),
        ];
        let out = run(&vals, &[(0, 1), (1, 2)], false);
        assert_eq!(
            out,
            vec![
                BqValue::Float64(f64::INFINITY),
                BqValue::Float64(1.0e308 + 1.0)
            ]
        );
    }
}
