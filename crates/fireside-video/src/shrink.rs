//! Shrinks a plane of 8-bit samples by area averaging: each sample that comes out is the average of
//! exactly the area it covers.
//!
//! The loops are plain ones over slices, written so that compilers turn them into vector
//! instructions on any processor. Going down, whole rows are mixed. Going across, the samples each
//! one is made of lie in different places, so those are gathered first, two at a time, and mixed
//! after that.

/// Which samples along one side make up one that comes out, and how much each counts for, in 256ths
/// that add up to 256.
struct Taps {
    /// The first sample, and where its share is in `shares`, for each one that comes out. One more
    /// ends the last.
    starts: Vec<(usize, usize)>,
    shares: Vec<u16>,
}

impl Taps {
    /// From `from` samples to `to`, which may not be more.
    fn new(from: usize, to: usize) -> Self {
        let (mut starts, mut shares) = (Vec::with_capacity(to + 1), Vec::new());
        for i in 0..to {
            // In units of a `to`th of a sample, so nothing is rounded yet.
            let (start, end) = (i * from, (i + 1) * from);
            starts.push((start / to, shares.len()));
            let mut given = 0;
            for n in start / to..end.div_ceil(to) {
                // What it comes to so far, less what's been given out: they always add up.
                let covered = end.min((n + 1) * to) - start;
                let upto = (covered * 256 + from / 2) / from;
                shares.push((upto - given) as u16);
                given = upto;
            }
        }
        starts.push((from, shares.len()));
        Self { starts, shares }
    }

    /// The first sample the `i`th is made of, and the shares from there on.
    fn of(&self, i: usize) -> (usize, &[u16]) {
        let (first, at) = self.starts[i];
        (first, &self.shares[at..self.starts[i + 1].1])
    }
}

/// Sums start at a half, for rounding. With samples up to 255 and shares that add up to 256 they
/// fit, so nothing really wraps: saying so spares debug builds the checks.
const HALF: u16 = 128;

fn part(sample: u8, share: u16) -> u16 {
    u16::from(sample).wrapping_mul(share)
}

/// Mixes the rows at the start of `rows`, as long as `out`, one for each share.
fn mix_rows(out: &mut [u8], rows: &[u8], shares: &[u16], sums: &mut Vec<u16>) {
    let len = out.len();
    match *shares {
        [_] => out.copy_from_slice(&rows[..len]),
        // By far the most common.
        [x, y] => {
            for ((out, &a), &b) in out.iter_mut().zip(&rows[..len]).zip(&rows[len..]) {
                *out = (HALF.wrapping_add(part(a, x)).wrapping_add(part(b, y)) >> 8) as u8;
            }
        }
        _ => {
            sums.clear();
            sums.resize(len, HALF);
            for (row, &share) in rows.chunks_exact(len).zip(shares) {
                for (sum, &sample) in sums.iter_mut().zip(row) {
                    *sum = sum.wrapping_add(part(sample, share));
                }
            }
            for (out, sum) in out.iter_mut().zip(sums) {
                *out = (*sum >> 8) as u8;
            }
        }
    }
}

/// A row, with enough room after it that no `u16` and the one after it are out of bounds, which
/// spares the checks where samples are gathered.
type Row = [u8; (1 << 16) + 1];

/// Two neighbours for each sample that comes out: where the first is, and the share of each. Kept
/// apart, as vector instructions like it.
struct Pairs {
    from: Vec<u16>,
    first: Vec<u16>,
    second: Vec<u16>,
}

impl Pairs {
    /// Calls `mix` with what each pair comes to, and the place for it in `out`. `found` is scratch space.
    fn mix<T>(&self, row: &Row, found: &mut [u16], out: &mut [T], mix: impl Fn(&mut T, u16)) {
        for (pair, &from) in found.iter_mut().zip(&self.from) {
            let from = usize::from(from);
            *pair = u16::from_le_bytes([row[from], row[from + 1]]);
        }
        let shares = self.first.iter().zip(&self.second);
        for ((out, &pair), (&first, &second)) in out.iter_mut().zip(&*found).zip(shares) {
            let [a, b] = [pair & 255, pair >> 8];
            mix(out, a.wrapping_mul(first).wrapping_add(b.wrapping_mul(second)));
        }
    }
}

/// The way across.
enum Across {
    Same,
    Half,
    /// For the first two samples that each one is made of, then the next two and so on.
    Pairs(Vec<Pairs>),
}

impl Across {
    fn new(w: usize, dw: usize) -> Self {
        assert!(w <= usize::from(u16::MAX), "no screen is this wide");
        if w == dw {
            return Self::Same;
        } else if w == dw * 2 {
            return Self::Half;
        }
        let taps = Taps::new(w, dw);
        let most = (0..dw).map(|i| taps.of(i).1.len()).max().expect("there's something to make");
        let share = |i: usize, n: usize| taps.of(i).1.get(n).copied().unwrap_or(0);
        let pairs = |n: usize| Pairs {
            // Those made of fewer than others get nothing of whatever's at the end.
            from: (0..dw).map(|i| (taps.of(i).0 + n).min(w) as u16).collect(),
            first: (0..dw).map(|i| share(i, n)).collect(),
            second: (0..dw).map(|i| share(i, n + 1)).collect(),
        };
        Self::Pairs((0..most).step_by(2).map(pairs).collect())
    }

    /// `found` and `sums` are scratch space.
    fn mix(&self, out: &mut [u8], row: &Row, found: &mut Vec<u16>, sums: &mut Vec<u16>) {
        let done = |sum: u16| (sum.wrapping_add(HALF) >> 8) as u8;
        match self {
            Self::Same => out.copy_from_slice(&row[..out.len()]),
            Self::Half => {
                for (out, &pair) in out.iter_mut().zip(row.as_chunks().0) {
                    let pair = u16::from_le_bytes(pair);
                    *out = (((pair & 255) + (pair >> 8) + 1) >> 1) as u8;
                }
            }
            Self::Pairs(all) => {
                found.resize(out.len(), 0);
                if let [only] = &all[..] {
                    return only.mix(row, found, out, |out, sum| *out = done(sum));
                }
                sums.clear();
                sums.resize(out.len(), 0);
                for pairs in all {
                    pairs.mix(row, found, sums, |out, sum| *out = out.wrapping_add(sum));
                }
                for (out, &sum) in out.iter_mut().zip(&*sums) {
                    *out = done(sum);
                }
            }
        }
    }
}

/// Shrinks a plane of `w` x `h` without gaps between its rows into `out`, `dw` x `dh`. Neither side
/// may get larger.
pub fn plane(src: &[u8], (w, h): (usize, usize), out: &mut [u8], (dw, dh): (usize, usize)) {
    assert!(dw > 0 && dh > 0 && dw <= w && dh <= h);
    let (src, out) = (&src[..w * h], &mut out[..dw * dh]);
    let (across, down) = (Across::new(w, dw), Taps::new(h, dh));
    let mut row: Box<Row> = vec![0; size_of::<Row>()].into_boxed_slice().try_into().expect("made that long");
    let (mut found, mut sums) = (Vec::new(), Vec::new());
    for (i, out) in out.chunks_exact_mut(dw).enumerate() {
        let (first, shares) = down.of(i);
        mix_rows(&mut row[..w], &src[first * w..], shares, &mut sums);
        across.mix(out, &row, &mut found, &mut sums);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize) -> Vec<u8> {
        let mut seed = 7u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        };
        (0..n).map(|_| next()).collect()
    }

    /// The samples along a side that the `i`th of `to` covers, and which part of it each is.
    fn cover(i: usize, from: usize, to: usize) -> Vec<(usize, f64)> {
        let (start, end) = (i * from, (i + 1) * from);
        (start / to..end.div_ceil(to))
            .map(|n| (n, (end.min((n + 1) * to) - start.max(n * to)) as f64 / from as f64))
            .collect()
    }

    #[test]
    fn each_sample_is_the_average_of_what_it_covers() {
        for ((w, h), (dw, dh)) in [
            ((256, 144), (192, 108)),
            ((320, 200), (160, 100)),
            ((333, 201), (200, 150)),
            ((64, 64), (64, 64)),
            ((40, 9), (31, 9)),
            ((17, 300), (16, 41)),
            ((301, 5), (43, 1)),
            ((9, 7), (1, 1)),
        ] {
            let src = noise(w * h);
            let mut out = vec![0; dw * dh];
            plane(&src, (w, h), &mut out, (dw, dh));
            for (i, &got) in out.iter().enumerate() {
                let (across, down) = (cover(i % dw, w, dw), cover(i / dw, h, dh));
                let row = |y: usize| across.iter().map(|&(x, part)| part * f64::from(src[y * w + x])).sum::<f64>();
                let want: f64 = down.iter().map(|&(y, part)| part * row(y)).sum();
                assert!((f64::from(got) - want).abs() <= 2.0, "{w}x{h} to {dw}x{dh}, {i}: {got} for {want:.2}");
            }
        }
    }

    #[test]
    fn flat_stays_flat_however_far_down() {
        for value in [0, 1, 77, 254, 255] {
            for (dw, dh) in [(640, 360), (639, 359), (213, 120), (3, 2)] {
                let mut out = vec![9; dw * dh];
                plane(&vec![value; 640 * 360], (640, 360), &mut out, (dw, dh));
                assert!(out.iter().all(|&v| v == value), "{value} to {dw}x{dh}");
            }
        }
    }
}
