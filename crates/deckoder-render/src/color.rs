//! Colour correction for the deck's screen, as Automation did it: a 3D LUT
//! (`.cube`, e.g. from an ArgyllCMS calibration) applied to the supersampled
//! key, then a subpixel ("ClearType") downscale that samples each colour where
//! its subpixel sits on the panel.

use std::path::Path;

/// Subpixel pattern of the Stream Deck XL, at 3× supersampling (2×2 pixels):
/// columns blue, green, red, with a half-pixel stagger from one column of pixels
/// to the next. Automation's `ClearType3.png`.
const XL_KERNEL: [[[u8; 3]; 6]; 6] = [
    [
        [20, 0, 255],
        [0, 128, 0],
        [255, 0, 0],
        [14, 0, 126],
        [0, 255, 0],
        [137, 0, 0],
    ],
    [
        [20, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
        [20, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
    ],
    [
        [14, 0, 126],
        [0, 255, 0],
        [137, 0, 0],
        [20, 0, 255],
        [0, 128, 0],
        [255, 0, 0],
    ],
    [
        [20, 0, 255],
        [0, 128, 0],
        [255, 0, 0],
        [14, 0, 126],
        [0, 255, 0],
        [137, 0, 0],
    ],
    [
        [20, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
        [20, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
    ],
    [
        [14, 0, 126],
        [0, 255, 0],
        [137, 0, 0],
        [20, 0, 255],
        [0, 128, 0],
        [255, 0, 0],
    ],
];

/// A 3D colour lookup table in the `.cube` format.
#[derive(Clone, Debug)]
pub struct Lut {
    size: usize,
    min: [f32; 3],
    max: [f32; 3],
    /// Red varies fastest, then green, then blue.
    table: Vec<[f32; 3]>,
}

impl Lut {
    pub fn load(path: &Path) -> Result<Lut, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("LUT {} : {e}", path.display()))?;
        Lut::parse(&text).map_err(|e| format!("LUT {} : {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Lut, String> {
        let mut size = 0;
        let (mut min, mut max) = ([0.0; 3], [1.0; 3]);
        let mut table = Vec::new();
        let triple = |parts: &[&str], line: usize| -> Result<[f32; 3], String> {
            if parts.len() != 3 {
                return Err(format!("ligne {line} : trois nombres attendus"));
            }
            let mut v = [0.0; 3];
            for (o, p) in v.iter_mut().zip(parts) {
                *o = p
                    .parse()
                    .map_err(|_| format!("ligne {line} : « {p} » n'est pas un nombre"))?;
            }
            Ok(v)
        };
        for (i, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts[0] {
                "LUT_3D_SIZE" => {
                    size = parts
                        .get(1)
                        .and_then(|s| s.parse().ok())
                        .filter(|n| (2..=256).contains(n))
                        .ok_or_else(|| format!("ligne {} : LUT_3D_SIZE invalide", i + 1))?;
                }
                "DOMAIN_MIN" => min = triple(&parts[1..], i + 1)?,
                "DOMAIN_MAX" => max = triple(&parts[1..], i + 1)?,
                // The same domain for the three channels (Resolve's form).
                "LUT_3D_INPUT_RANGE" => {
                    let [lo, hi] = parts[1..]
                        .iter()
                        .map(|p| p.parse::<f32>().ok())
                        .collect::<Option<Vec<_>>>()
                        .and_then(|v| <[f32; 2]>::try_from(v).ok())
                        .ok_or_else(|| {
                            format!("ligne {} : LUT_3D_INPUT_RANGE attend deux nombres", i + 1)
                        })?;
                    (min, max) = ([lo; 3], [hi; 3]);
                }
                "LUT_1D_SIZE" | "LUT_1D_INPUT_RANGE" => {
                    return Err("seules les LUT 3D sont prises en charge".into());
                }
                "TITLE" => {}
                _ => table.push(triple(&parts, i + 1)?),
            }
        }
        if size == 0 {
            return Err("LUT_3D_SIZE manquant".into());
        }
        if (0..3).any(|k| !(min[k].is_finite() && max[k].is_finite() && min[k] < max[k])) {
            return Err(format!("domaine d'entrée invalide : de {min:?} à {max:?}"));
        }
        if table.len() != size * size * size {
            return Err(format!(
                "{} valeurs pour une LUT de {size}³ = {}",
                table.len(),
                size * size * size
            ));
        }
        Ok(Lut {
            size,
            min,
            max,
            table,
        })
    }

    fn at(&self, r: usize, g: usize, b: usize) -> [f32; 3] {
        self.table[r + self.size * (g + self.size * b)]
    }

    /// Maps a colour (0..1 per channel), with trilinear interpolation.
    pub fn map(&self, c: [f32; 3]) -> [f32; 3] {
        let n = (self.size - 1) as f32;
        let mut idx = [0usize; 3];
        let mut frac = [0f32; 3];
        for k in 0..3 {
            let span = (self.max[k] - self.min[k]).max(f32::EPSILON);
            let x = ((c[k] - self.min[k]) / span).clamp(0.0, 1.0) * n;
            let i = (x.floor() as usize).min(self.size - 2);
            idx[k] = i;
            frac[k] = x - i as f32;
        }
        let [r, g, b] = idx;
        let [fr, fg, fb] = frac;
        let mut out = [0f32; 3];
        for (dr, wr) in [(0, 1.0 - fr), (1, fr)] {
            for (dg, wg) in [(0, 1.0 - fg), (1, fg)] {
                for (db, wb) in [(0, 1.0 - fb), (1, fb)] {
                    let w = wr * wg * wb;
                    if w == 0.0 {
                        continue;
                    }
                    let v = self.at(r + dr, g + dg, b + db);
                    for k in 0..3 {
                        out[k] += w * v[k];
                    }
                }
            }
        }
        out
    }

    /// Applies the table to premultiplied RGBA pixels.
    pub fn apply(&self, rgba: &mut [u8]) {
        for px in rgba.as_chunks_mut::<4>().0 {
            let a = px[3] as f32 / 255.0;
            if a == 0.0 {
                continue;
            }
            let c = [0, 1, 2].map(|k| (px[k] as f32 / 255.0 / a).min(1.0));
            let m = self.map(c);
            for k in 0..3 {
                px[k] = (m[k].clamp(0.0, 1.0) * a * 255.0).round() as u8;
            }
        }
    }
}

/// Subpixel downscale by `factor` (the supersampling).
#[derive(Clone, Debug)]
pub struct ClearType {
    /// Kernel colours (0..1), `width` × `height` supersampled pixels.
    kernel: Vec<[f32; 3]>,
    width: usize,
    height: usize,
    blur: f32,
    /// Keeps the white of a white key white.
    gain: f32,
    /// Kernel tiled and blurred, for the last size asked.
    mask: Option<(usize, Vec<[f32; 3]>)>,
}

impl ClearType {
    /// The Stream Deck XL pattern.
    pub fn xl(blur: f32) -> ClearType {
        let kernel = XL_KERNEL
            .iter()
            .flatten()
            .map(|p| p.map(|v| v as f32 / 255.0))
            .collect();
        ClearType::new(kernel, 6, 6, blur)
    }

    /// A pattern drawn in an image, at the supersampled scale.
    pub fn load(path: &Path, blur: f32) -> Result<ClearType, String> {
        let img = image::open(path)
            .map_err(|e| format!("motif ClearType {} : {e}", path.display()))?
            .into_rgb8();
        let (w, h) = (img.width() as usize, img.height() as usize);
        let kernel = img
            .pixels()
            .map(|p| p.0.map(|v| v as f32 / 255.0))
            .collect();
        Ok(ClearType::new(kernel, w, h, blur))
    }

    fn new(kernel: Vec<[f32; 3]>, width: usize, height: usize, blur: f32) -> ClearType {
        let sum: f32 = kernel.iter().flatten().sum();
        let gain = if sum > 0.0 {
            3.0 * (width * height) as f32 / sum
        } else {
            1.0
        };
        ClearType {
            kernel,
            width,
            height,
            // Bounded when the profile is read; again here, since the cost of
            // the blur grows with it.
            blur: if blur.is_finite() {
                blur.clamp(0.0, deckoder_model::MAX_CLEARTYPE_BLUR)
            } else {
                0.0
            },
            gain,
            mask: None,
        }
    }

    fn mask(&mut self, side: usize) -> &[[f32; 3]] {
        if self.mask.as_ref().is_none_or(|(s, _)| *s != side) {
            let mut m: Vec<[f32; 3]> = (0..side * side)
                .map(|i| self.kernel[(i / side % self.height) * self.width + i % side % self.width])
                .collect();
            if self.blur > 0.0 {
                gaussian_blur(&mut m, side, self.blur);
            }
            self.mask = Some((side, m));
        }
        &self.mask.as_ref().expect("set above").1
    }

    /// Downscales premultiplied RGBA pixels, `side` × `side`, by `factor`. The
    /// result is opaque: transparent areas come out black, as on the device.
    pub fn downscale(&mut self, rgba: &[u8], side: usize, factor: usize) -> image::RgbaImage {
        let gain = self.gain;
        let mask = self.mask(side).to_vec();
        let out_side = side / factor;
        let area = (factor * factor) as f32;
        let mut out = image::RgbaImage::new(out_side as u32, out_side as u32);
        for (oy, row) in out.rows_mut().enumerate() {
            for (ox, px) in row.enumerate() {
                let mut acc = [0f32; 3];
                for y in oy * factor..(oy + 1) * factor {
                    for x in ox * factor..(ox + 1) * factor {
                        let i = y * side + x;
                        for k in 0..3 {
                            acc[k] += rgba[i * 4 + k] as f32 / 255.0 * mask[i][k];
                        }
                    }
                }
                let c = acc.map(|v| ((v / area * gain).clamp(0.0, 1.0) * 255.0).round() as u8);
                px.0 = [c[0], c[1], c[2], 255];
            }
        }
        out
    }
}

/// Separable Gaussian blur, edges clamped.
fn gaussian_blur(px: &mut [[f32; 3]], side: usize, sigma: f32) {
    let radius = (sigma * 3.0).ceil() as isize;
    let weights: Vec<f32> = (-radius..=radius)
        .map(|d| (-(d * d) as f32 / (2.0 * sigma * sigma)).exp())
        .collect();
    let total: f32 = weights.iter().sum();
    let weights: Vec<f32> = weights.iter().map(|w| w / total).collect();
    let last = side as isize - 1;
    for horizontal in [true, false] {
        let src = px.to_vec();
        for y in 0..side {
            for x in 0..side {
                let mut acc = [0f32; 3];
                for (j, w) in weights.iter().enumerate() {
                    let d = j as isize - radius;
                    let (sx, sy) = if horizontal {
                        ((x as isize + d).clamp(0, last) as usize, y)
                    } else {
                        (x, (y as isize + d).clamp(0, last) as usize)
                    };
                    let s = src[sy * side + sx];
                    for k in 0..3 {
                        acc[k] += w * s[k];
                    }
                }
                px[y * side + x] = acc;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY_2: &str = "# test\nLUT_3D_SIZE 2\n\
        0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

    #[test]
    fn parses_and_interpolates_a_cube() {
        let lut = Lut::parse(IDENTITY_2).unwrap();
        let c = lut.map([0.25, 0.5, 0.75]);
        for (a, b) in c.iter().zip([0.25, 0.5, 0.75]) {
            assert!((a - b).abs() < 1e-6, "{c:?}");
        }
        // Red is the fastest index: a table that swaps red and blue.
        let swap = "LUT_3D_SIZE 2\n0 0 0\n0 0 1\n0 1 0\n0 1 1\n1 0 0\n1 0 1\n1 1 0\n1 1 1\n";
        let lut = Lut::parse(swap).unwrap();
        assert_eq!(lut.map([1.0, 0.0, 0.0]), [0.0, 0.0, 1.0]);
        let mut px = [255, 0, 0, 255, 0, 0, 0, 0];
        lut.apply(&mut px);
        assert_eq!(px, [0, 0, 255, 255, 0, 0, 0, 0]);
        assert!(Lut::parse("LUT_3D_SIZE 2\n0 0 0\n").is_err());
        assert!(Lut::parse("0 0 0\n").is_err());
    }

    /// `LUT_3D_INPUT_RANGE lo hi` is `DOMAIN_MIN lo lo lo` / `DOMAIN_MAX hi hi hi`.
    #[test]
    fn input_range_is_the_domain() {
        let body = IDENTITY_2.replace("# test\n", "");
        let range = Lut::parse(&format!("LUT_3D_INPUT_RANGE 0.25 0.75\n{body}")).unwrap();
        let domain = Lut::parse(&format!(
            "DOMAIN_MIN 0.25 0.25 0.25\nDOMAIN_MAX 0.75 0.75 0.75\n{body}"
        ))
        .unwrap();
        for c in [[0.25, 0.5, 0.75], [0.0, 0.3, 1.0]] {
            assert_eq!(range.map(c), domain.map(c));
        }
        assert_eq!(range.map([0.25, 0.25, 0.25]), [0.0, 0.0, 0.0]);
        assert_eq!(range.map([0.5, 0.5, 0.5]), [0.5, 0.5, 0.5]);
        for bad in [
            "LUT_3D_INPUT_RANGE 0.5\n",
            "LUT_3D_INPUT_RANGE 1 0\n",
            "LUT_3D_INPUT_RANGE 0 inf\n",
            "DOMAIN_MAX 1 1 0\n",
            "LUT_1D_INPUT_RANGE 0 1\n",
        ] {
            assert!(Lut::parse(&format!("{bad}{body}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn cleartype_blur_is_bounded() {
        for blur in [f32::INFINITY, f32::NAN, 1e9, -3.0] {
            let ct = ClearType::xl(blur);
            assert!((0.0..=deckoder_model::MAX_CLEARTYPE_BLUR).contains(&ct.blur));
        }
    }

    #[test]
    fn reads_automation_calibration() {
        // Header and first rows of the ArgyllCMS file Automation used.
        let mut text = String::from(
            "# Created by ArgyllCMS\nLUT_3D_SIZE 5\nDOMAIN_MIN 0.0 0.0 0.0\nDOMAIN_MAX 1.0 1.0 1.0\n\n",
        );
        for i in 0..125 {
            text.push_str(&format!("{} 0 0\n", (i % 5) as f32 / 4.0));
        }
        let lut = Lut::parse(&text).unwrap();
        assert_eq!(lut.size, 5);
        assert!((lut.map([0.5, 0.0, 0.0])[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn cleartype_keeps_white_white_and_black_black() {
        let side = 12;
        let mut ct = ClearType::xl(1.0);
        let white = vec![255u8; side * side * 4];
        let out = ct.downscale(&white, side, 3);
        assert_eq!(out.dimensions(), (4, 4));
        // The pattern has more red than blue: the gain is global, as in
        // Automation, whose calibration LUT was measured through it and makes up
        // for the balance.
        for p in out.pixels() {
            assert!(p.0[..3].iter().all(|c| *c > 120), "{:?}", p.0);
        }
        let black = vec![0u8; side * side * 4];
        assert!(
            ct.downscale(&black, side, 3)
                .pixels()
                .all(|p| p.0 == [0, 0, 0, 255])
        );
    }

    #[test]
    fn cleartype_samples_each_colour_at_its_subpixel() {
        // A 1-supersampled-pixel-wide white line on the left of each pixel lights
        // the blue subpixel (left column) and not the red one (right column).
        let side = 6;
        let mut img = vec![0u8; side * side * 4];
        for y in 0..side {
            for x in [0, 3] {
                img[(y * side + x) * 4..][..4].copy_from_slice(&[255; 4]);
            }
        }
        let out = ClearType::xl(0.0).downscale(&img, side, 3);
        let p = out.get_pixel(0, 0).0;
        assert!(p[2] > 100 && p[0] < 30, "{p:?}");
    }
}
