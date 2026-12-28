//! Reading QR codes from a camera's picture.
//!
//! What makes it work with a phone's camera is from Sanctum and Barkeep: only
//! the middle of the picture is used (see [`crate::capture`]), and every other
//! one is enlarged and sharpened first.

/// A picture in shades of gray, `width` bytes a row.
pub struct Gray {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Gray {
    pub fn from_rgba(width: u32, height: u32, stride: usize, data: &[u8]) -> Self {
        let (width, height) = (width as usize, height as usize);
        // Green is as good as brightness here.
        let row = |y: usize| (0..width).map(move |x| y * stride + x * 4 + 1);
        let at = |i: usize| data.get(i).copied().unwrap_or(0);
        Self {
            width,
            height,
            data: (0..height).flat_map(row).map(at).collect(),
        }
    }

    /// What a QR code in it says, if there is one.
    pub fn read(&self) -> Option<Vec<u8>> {
        let shade = |x: usize, y: usize| self.data[y * self.width + x];
        let mut picture =
            rqrr::PreparedImage::prepare_from_greyscale(self.width, self.height, shade);
        picture.detect_grids().iter().find_map(|grid| {
            let mut said = Vec::new();
            grid.decode_to(&mut said).ok().map(|_| said)
        })
    }

    /// Twice as wide and high.
    pub fn enlarged(&self) -> Self {
        let (w, h) = (self.width, self.height);
        let mut data = Vec::with_capacity(4 * w * h);
        for y in 0..2 * h {
            let row = &self.data[y / 2 * w..][..w];
            let below = &self.data[y.div_ceil(2).min(h - 1) * w..][..w];
            for x in 0..2 * w {
                let next = x.div_ceil(2).min(w - 1);
                let x = x / 2;
                let four = [row[x], row[next], below[x], below[next]];
                data.push((four.map(u16::from).iter().sum::<u16>() / 4) as u8);
            }
        }
        Self {
            width: 2 * w,
            height: 2 * h,
            data,
        }
    }

    /// With each spot's difference from what's around it made larger, which
    /// brings back squares that a camera out of focus has smeared.
    pub fn sharpened(&self) -> Self {
        const AROUND: usize = 5;
        const MORE: i32 = 3;
        const AREA: i32 = ((2 * AROUND + 1) * (2 * AROUND + 1)) as i32;
        let (w, h) = (self.width, self.height);
        let mut data = self.data.clone();
        if w > 2 * AROUND && h > 2 * AROUND {
            // The sum of each column of the rows around, kept as they go by.
            let mut columns = vec![0i32; w];
            let add = |columns: &mut [i32], y: usize, sign: i32| {
                for (sum, &shade) in columns.iter_mut().zip(&self.data[y * w..][..w]) {
                    *sum += sign * i32::from(shade);
                }
            };
            for y in 0..2 * AROUND {
                add(&mut columns, y, 1);
            }
            for y in AROUND..h - AROUND {
                add(&mut columns, y + AROUND, 1);
                let mut sum: i32 = columns[..2 * AROUND].iter().sum();
                for x in AROUND..w - AROUND {
                    sum += columns[x + AROUND];
                    let shade = i32::from(self.data[y * w + x]);
                    let more = shade + MORE * (shade - sum / AREA);
                    data[y * w + x] = more.clamp(0, 255) as u8;
                    sum -= columns[x - AROUND];
                }
                add(&mut columns, y - AROUND, -1);
            }
        }
        Self {
            width: w,
            height: h,
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAYS: [u8; 110] = [0xa7; 110];

    /// A code about as long as those that verify a device, in the middle of a
    /// picture, `scale` spots a square.
    fn picture(scale: f64, blur: usize) -> Gray {
        let code = qrcode::QrCode::new(SAYS).unwrap();
        let (side, squares) = (code.width(), code.to_colors());
        let (width, height) = (640, 360);
        let size = side as f64 * scale;
        let (left, top) = ((640.0 - size) / 2.0, (360.0 - size) / 2.0);
        let mut data = vec![225u8; width * height];
        for y in 0..height {
            for x in 0..width {
                let (cx, cy) = ((x as f64 - left) / scale, (y as f64 - top) / scale);
                let inside = |c: f64| c >= 0.0 && c < side as f64;
                if inside(cx) && inside(cy) {
                    let dark = squares[cy as usize * side + cx as usize] == qrcode::Color::Dark;
                    data[y * width + x] = if dark { 40 } else { 225 };
                }
            }
        }
        let sharp = Gray {
            width,
            height,
            data,
        };
        (0..blur).fold(sharp, |g, _| smeared(&g))
    }

    fn smeared(g: &Gray) -> Gray {
        let at = |x: usize, y: usize| u32::from(g.data[y * g.width + x]);
        let mut data = g.data.clone();
        for y in 1..g.height - 1 {
            for x in 1..g.width - 1 {
                let sum: u32 = (0..9).map(|i| at(x + i % 3 - 1, y + i / 3 - 1)).sum();
                data[y * g.width + x] = (sum / 9) as u8;
            }
        }
        Gray { data, ..*g }
    }

    #[test]
    fn reads_a_clear_code() {
        assert_eq!(picture(5.0, 0).read().as_deref(), Some(&SAYS[..]));
    }

    #[test]
    fn enlarging_and_sharpening_reads_a_blurred_one() {
        let blurred = picture(4.0, 4);
        assert_eq!(blurred.read(), None);
        let better = blurred.enlarged().sharpened();
        assert_eq!(better.read().as_deref(), Some(&SAYS[..]));
    }
}
