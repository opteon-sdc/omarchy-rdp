//! Area-averaging downscaler for 32-bit pixels, used when the client's desktop
//! is smaller than the shared output (see `view.rs`).

use crate::view::Rect16;

/// Fixed-point weights sum to 1 << SHIFT.
const SHIFT: u32 = 16;

/// For one destination pixel: the first source pixel and its weights.
struct Taps {
    start: usize,
    weights: Vec<u32>,
}

/// Box-filter taps mapping `n_src` pixels onto `n_dst` (n_dst <= n_src).
fn taps(n_src: usize, n_dst: usize) -> Vec<Taps> {
    let r = n_src as f64 / n_dst as f64;
    (0..n_dst)
        .map(|i| {
            let a = i as f64 * r;
            let b = ((i + 1) as f64 * r).min(n_src as f64);
            let start = a.floor() as usize;
            let end = (b.ceil() as usize).clamp(start + 1, n_src);
            let mut weights: Vec<u32> = (start..end)
                .map(|s| {
                    let overlap = (b.min(s as f64 + 1.0) - a.max(s as f64)).max(0.0);
                    (overlap / (b - a) * f64::from(1u32 << SHIFT)).round() as u32
                })
                .collect();
            // Make the weights sum to exactly 1 so flat areas stay exact.
            let sum: u32 = weights.iter().sum();
            let big = (0..weights.len()).max_by_key(|&k| weights[k]).unwrap();
            weights[big] = (weights[big] + (1 << SHIFT)).saturating_sub(sum);
            Taps { start, weights }
        })
        .collect()
}

/// Source size, desktop size and placement the cached taps were built for.
type Key = ((u16, u16), (u16, u16), Rect16);

#[derive(Default)]
pub struct Scaler {
    key: Option<Key>,
    xt: Vec<Taps>,
    yt: Vec<Taps>,
    tmp: Vec<u8>,
    acc: Vec<u32>,
}

impl Scaler {
    /// Scales `src` (`src_size`, tightly packed 4-byte pixels) into a new
    /// `desktop`-sized image, drawn at `place`, with black around it.
    pub fn scale(&mut self, src: &[u8], src_size: (u16, u16), desktop: (u16, u16), place: Rect16) -> Vec<u8> {
        let (sw, sh) = (usize::from(src_size.0), usize::from(src_size.1));
        let (dw, dh) = (usize::from(desktop.0), usize::from(desktop.1));
        let (pw, ph) = (usize::from(place.w), usize::from(place.h));
        let (px, py) = (usize::from(place.x), usize::from(place.y));
        debug_assert_eq!(src.len(), sw * sh * 4);

        let key = (src_size, desktop, place);
        if self.key != Some(key) {
            self.xt = taps(sw, pw);
            self.yt = taps(sh, ph);
            self.key = Some(key);
        }

        // Horizontal pass: every source row down to `pw` pixels.
        self.tmp.resize(pw * sh * 4, 0);
        for y in 0..sh {
            let row = &src[y * sw * 4..(y + 1) * sw * 4];
            let out = &mut self.tmp[y * pw * 4..(y + 1) * pw * 4];
            for (x, t) in self.xt.iter().enumerate() {
                let mut acc = [0u32; 4];
                for (k, &w) in t.weights.iter().enumerate() {
                    let p = &row[(t.start + k) * 4..(t.start + k) * 4 + 4];
                    for c in 0..4 {
                        acc[c] += u32::from(p[c]) * w;
                    }
                }
                for c in 0..4 {
                    out[x * 4 + c] = ((acc[c] + (1 << (SHIFT - 1))) >> SHIFT) as u8;
                }
            }
        }

        // Vertical pass, straight into the desktop image.
        let mut dst = vec![0u8; dw * dh * 4];
        if place.w != desktop.0 || place.h != desktop.1 {
            // Opaque black bars (the 4th byte is alpha in the A formats).
            for p in dst.as_chunks_mut::<4>().0 {
                *p = [0, 0, 0, 0xff];
            }
        }
        let n = pw * 4;
        self.acc.resize(n, 0);
        for (y, t) in self.yt.iter().enumerate() {
            self.acc.fill(1 << (SHIFT - 1));
            for (k, &w) in t.weights.iter().enumerate() {
                let row = &self.tmp[(t.start + k) * n..(t.start + k + 1) * n];
                for (a, &v) in self.acc.iter_mut().zip(row) {
                    *a += u32::from(v) * w;
                }
            }
            let off = ((py + y) * dw + px) * 4;
            for (d, &a) in dst[off..off + n].iter_mut().zip(&self.acc) {
                *d = (a >> SHIFT) as u8;
            }
        }
        dst
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::View;

    #[test]
    fn flat_colour_stays_exact_and_bars_are_black() {
        let (sw, sh) = (1920u16, 1080u16);
        let src: Vec<u8> = [10u8, 200, 77, 255].repeat(usize::from(sw) * usize::from(sh));
        let v = View { output: (sw, sh), client: Some((1470, 923)) };
        let place = v.placement();
        let start = std::time::Instant::now();
        let dst = Scaler::default().scale(&src, (sw, sh), v.desktop(), place);
        eprintln!("1920x1080 -> 1470x827 in {:?}", start.elapsed());
        assert_eq!(dst.len(), 1470 * 923 * 4);
        let px = |x: usize, y: usize| &dst[(y * 1470 + x) * 4..(y * 1470 + x) * 4 + 4];
        assert_eq!(px(0, 0), &[0, 0, 0, 255]);
        assert_eq!(px(700, 922), &[0, 0, 0, 255]);
        for y in [48, 400, 48 + 826] {
            for x in [0, 735, 1469] {
                assert_eq!(px(x, y), &[10, 200, 77, 255], "at {x},{y}");
            }
        }
    }

    #[test]
    fn weights_cover_every_source_pixel() {
        for (s, d) in [(1920, 1470), (1080, 827), (7, 3), (5, 5)] {
            let t = taps(s, d);
            assert_eq!(t.len(), d);
            assert_eq!(t[0].start, 0);
            let last = t.last().unwrap();
            assert_eq!(last.start + last.weights.len(), s);
            for tap in &t {
                assert_eq!(tap.weights.iter().sum::<u32>(), 1 << SHIFT);
            }
        }
    }
}
