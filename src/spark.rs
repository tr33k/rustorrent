//! Small numeric helpers for the live display: a rolling history, sparklines, a smoothed rate.

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The last `cap` samples of something, oldest first.
#[derive(Debug, Clone)]
pub struct History {
    cap: usize,
    v: Vec<u64>,
}

impl History {
    pub fn new(cap: usize) -> Self {
        History { cap: cap.max(1), v: Vec::new() }
    }
    pub fn push(&mut self, x: u64) {
        if self.v.len() == self.cap {
            self.v.remove(0);
        }
        self.v.push(x);
    }
    pub fn samples(&self) -> &[u64] {
        &self.v
    }
    pub fn max(&self) -> u64 {
        self.v.iter().copied().max().unwrap_or(0)
    }
}

/// Draw `samples` as `width` block characters, scaled to `scale` (0 = scale to the largest sample).
/// Fewer samples than `width` are right-aligned, so the newest value is always at the right edge;
/// a sample of zero is a space, anything above zero gets at least the lowest block.
pub fn sparkline(samples: &[u64], width: usize, scale: u64) -> String {
    if width == 0 {
        return String::new();
    }
    let shown = &samples[samples.len().saturating_sub(width)..];
    let top = if scale == 0 { shown.iter().copied().max().unwrap_or(0) } else { scale };
    let mut out = " ".repeat(width - shown.len());
    for &x in shown {
        out.push(if x == 0 || top == 0 {
            ' '
        } else {
            let level = ((u128::from(x.min(top)) * 8).div_ceil(u128::from(top))).clamp(1, 8) as usize;
            BLOCKS[level - 1]
        });
    }
    out
}

/// Exponentially weighted average, for a rate that should not jump with every sample (an ETA, say).
#[derive(Debug, Clone, Copy)]
pub struct Ewma {
    alpha: f64,
    value: Option<f64>,
}

impl Ewma {
    /// `alpha` in (0, 1]: the weight of the newest sample.
    pub fn new(alpha: f64) -> Self {
        Ewma { alpha: alpha.clamp(0.001, 1.0), value: None }
    }
    pub fn push(&mut self, x: f64) -> f64 {
        let v = match self.value {
            None => x,
            Some(old) => old + self.alpha * (x - old),
        };
        self.value = Some(v);
        v
    }
    pub fn get(&self) -> f64 {
        self.value.unwrap_or(0.0)
    }
}

/// A fixed-width bar of `width` cells for `part` of `whole`, using eighth-block characters for the edge.
pub fn bar(part: u64, whole: u64, width: usize) -> String {
    const EIGHTHS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    if width == 0 {
        return String::new();
    }
    let eighths =
        if whole == 0 { 0 } else { (u128::from(part.min(whole)) * width as u128 * 8 / u128::from(whole)) as usize };
    let (full, rem) = (eighths / 8, eighths % 8);
    let mut s = "█".repeat(full);
    if full < width {
        s.push(EIGHTHS[rem]);
        s.push_str(&" ".repeat(width - full - 1));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_the_newest_samples() {
        let mut h = History::new(3);
        assert_eq!(h.max(), 0);
        for x in [5, 1, 9, 2] {
            h.push(x);
        }
        assert_eq!(h.samples(), &[1, 9, 2]);
        assert_eq!(h.max(), 9);
    }

    #[test]
    fn sparklines_scale_align_right_and_keep_zero_blank() {
        assert_eq!(sparkline(&[], 4, 0), "    ");
        assert_eq!(sparkline(&[0, 0], 3, 0), "   ");
        assert_eq!(sparkline(&[8], 3, 0), "  █", "the newest sample sits at the right edge");
        assert_eq!(sparkline(&[1, 2, 4, 8], 4, 0), "▁▂▄█");
        assert_eq!(sparkline(&[1, 2, 4, 8], 4, 16), "▁▁▂▄", "an explicit scale keeps charts comparable");
        assert_eq!(sparkline(&[1, 1000], 2, 0), "▁█", "a tiny non-zero value is still visible");
        assert_eq!(sparkline(&[5, 1, 2, 3], 2, 0), "▆█", "only the newest `width` samples are drawn");
        assert_eq!(sparkline(&[100], 1, 10), "█", "values above the scale clamp");
        assert_eq!(sparkline(&[1, 2], 0, 0), "");
        assert_eq!(sparkline(&[u64::MAX, u64::MAX / 2], 2, 0), "█▄");
    }

    #[test]
    fn ewma_moves_toward_new_values_without_jumping() {
        let mut e = Ewma::new(0.5);
        assert_eq!(e.get(), 0.0);
        assert_eq!(e.push(100.0), 100.0, "the first sample is taken as it is");
        assert_eq!(e.push(0.0), 50.0);
        assert_eq!(e.push(0.0), 25.0);
        let mut slow = Ewma::new(0.1);
        slow.push(10.0);
        assert!((slow.push(20.0) - 11.0).abs() < 1e-9);
    }

    #[test]
    fn bars_fill_in_eighths_and_never_overflow() {
        assert_eq!(bar(0, 100, 4), "    ");
        assert_eq!(bar(100, 100, 4), "████");
        assert_eq!(bar(50, 100, 4), "██  ");
        assert_eq!(bar(1, 8, 1), "▏");
        assert_eq!(bar(3, 8, 1), "▍");
        assert_eq!(bar(9, 0, 3), "   ");
        assert_eq!(bar(500, 100, 3), "███", "more than the whole clamps");
        assert_eq!(bar(1, 2, 0), "");
        for part in 0..=20 {
            assert_eq!(bar(part, 20, 7).chars().count(), 7, "always exactly the requested width");
        }
    }
}
