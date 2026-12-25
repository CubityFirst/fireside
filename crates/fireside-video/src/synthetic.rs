//! A generated test picture: a "desktop" with windows, text-like stripes, and moving parts.
//! Used by tests, the headless probe and UI scenes, so nothing has to capture a real screen.

/// Renders frames of a test picture, in BGRA.
pub struct TestPattern {
    width: u32,
    height: u32,
    /// The still parts, drawn once.
    background: Vec<u8>,
}

impl TestPattern {
    pub fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width.max(2), height.max(2));
        Self { width, height, background: background(width as usize, height as usize) }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The picture at `t_ms` milliseconds.
    pub fn render(&mut self, t_ms: u64) -> Vec<u8> {
        let mut out = Vec::new();
        self.render_into(t_ms, &mut out);
        out
    }

    /// [`TestPattern::render`], as the encoders take it.
    #[cfg(test)]
    pub(crate) fn i420(&mut self, t_ms: u64) -> Vec<u8> {
        let (w, h) = self.size();
        let mut i420 = Vec::new();
        crate::convert::bgra_to_i420(&self.render(t_ms), w, h, w as usize * 4, &mut i420);
        i420
    }

    pub fn render_into(&mut self, t_ms: u64, out: &mut Vec<u8>) {
        let (w, h) = (self.width as usize, self.height as usize);
        out.clear();
        out.extend_from_slice(&self.background);
        let t = t_ms as f32 / 1000.0;
        let u = unit(w, h);
        // A square gliding left and right, and a line sweeping down: stutter is easy to see.
        let sq = (t * 0.8).sin() * 0.5 + 0.5;
        let size = (14.0 * u) as usize;
        let x0 = ((8.0 * u) + sq * (w as f32 - 30.0 * u)) as usize;
        let y0 = ((60.0 * u) as usize).min(h.saturating_sub(size));
        fill(out, w, x0, y0, size, size, [40, 200, 255]);
        // A clock hand: a block stepping around a ring once a second.
        let step = (t_ms / 100 % 10) as f32 / 10.0 * std::f32::consts::TAU;
        let (cx, cy, r) = (w as f32 - 16.0 * u, 16.0 * u, 9.0 * u);
        let b = (3.0 * u) as usize;
        let (bx, by) = ((cx + r * step.sin()) as usize, (cy - r * step.cos()) as usize);
        fill(out, w, bx.saturating_sub(b / 2), by.saturating_sub(b / 2), b, b, [80, 255, 120]);
        let sweep = ((t * 40.0 * u) as usize) % h;
        fill(out, w, 0, sweep, w, (u * 0.6).max(1.0) as usize, [255, 255, 255]);
    }
}

/// 1/100 of the shorter side, so the layout scales with the size.
fn unit(w: usize, h: usize) -> f32 {
    (w.min(h) as f32 / 100.0).max(1.0)
}

/// Fills a rectangle (clipped) with an opaque BGR colour.
fn fill(out: &mut [u8], w: usize, x: usize, y: usize, rw: usize, rh: usize, bgr: [u8; 3]) {
    let h = out.len() / (w * 4);
    for row in y.min(h)..(y + rh).min(h) {
        for col in x.min(w)..(x + rw).min(w) {
            let i = (row * w + col) * 4;
            out[i..i + 4].copy_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }
    }
}

fn background(w: usize, h: usize) -> Vec<u8> {
    let u = unit(w, h);
    let mut out = vec![0u8; w * h * 4];
    let inside =
        |fx: f32, fy: f32, (wx, wy, ww, wh): (f32, f32, f32, f32)| fx >= wx && fx < wx + ww && fy >= wy && fy < wy + wh;
    let windows = [(6.0, 6.0, 58.0, 40.0), (50.0, 30.0, 70.0, 50.0)];
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 / u, y as f32 / u);
            // Wallpaper: a diagonal gradient.
            let g = (fx + fy) * 0.8 % 160.0;
            let mut px = [(40.0 + g * 0.5) as u8, (30.0 + g * 0.3) as u8, (60.0 + g * 0.2) as u8];
            // Two "windows" with title bars and text-like stripes; the later one is on top.
            for &(wx, wy, ww, wh) in &windows {
                if inside(fx, fy, (wx, wy, ww, wh)) {
                    let title = fy < wy + 4.0;
                    let text = ((fy * 2.0) as u32).is_multiple_of(3)
                        && ((fx * 3.0) as u32 * 7 + (fy * 2.0) as u32 * 3) % 11 > 2;
                    px = if title {
                        [200, 120, 60]
                    } else if text {
                        [70, 70, 70]
                    } else {
                        [245, 242, 238]
                    };
                }
            }
            out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    out
}
