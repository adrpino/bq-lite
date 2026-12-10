use std::cmp::Ordering;
use std::collections::VecDeque;

use crate::error::BqResult;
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

#[derive(Clone, Copy)]
struct FloatAgg {
    sum: f64,
    cnt: u64,
}

impl FloatAgg {
    const EMPTY: Self = Self { sum: 0.0, cnt: 0 };

    fn combine(self, other: Self) -> Self {
        match (self.cnt, other.cnt) {
            (0, _) => other,
            (_, 0) => self,
            (a, b) => Self {
                sum: self.sum + other.sum,
                cnt: a + b,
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
) {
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
                Some(BqValue::Int64(x)) => FloatAgg {
                    sum: *x as f64,
                    cnt: 1,
                },
                Some(BqValue::Float64(f)) => FloatAgg { sum: *f, cnt: 1 },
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
        } else {
            BqValue::Float64(a.sum)
        };
        set_out(out, row_idx, val);
    }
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
        let drop_back = if is_min {
            matches!(ord, Some(Ordering::Less | Ordering::Equal))
        } else {
            matches!(ord, Some(Ordering::Greater | Ordering::Equal))
        };
        if drop_back {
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
