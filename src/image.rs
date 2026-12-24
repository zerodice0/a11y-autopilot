//! Pixel buffers for screenshots: PNG encoding, cropping and scaling down.

/// An RGBA image, 8 bits per channel, rows top to bottom without padding.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({}x{})", self.width, self.height)
    }
}

impl Pixels {
    /// `None` when the buffer does not have the size the dimensions ask for.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        let size = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        (size > 0 && rgba.len() == size).then_some(Self {
            width,
            height,
            rgba,
        })
    }

    pub fn from_png(bytes: &[u8]) -> Result<Self, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(
            png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            png::ColorType::GrayscaleAlpha => buf
                .chunks_exact(2)
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            other => return Err(format!("unsupported PNG color type {other:?}")),
        };
        Self::new(info.width, info.height, rgba).ok_or_else(|| "a truncated PNG".to_string())
    }

    pub fn to_png(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer
            .write_image_data(&self.rgba)
            .map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// The part of the image inside the rectangle (clamped to the image);
    /// `None` when nothing of it is.
    pub fn crop(&self, x: i64, y: i64, width: i64, height: i64) -> Option<Self> {
        let clamp = |v: i64, max: u32| v.clamp(0, i64::from(max)) as usize;
        let (left, right) = (
            clamp(x, self.width),
            clamp(x.saturating_add(width), self.width),
        );
        let (top, bottom) = (
            clamp(y, self.height),
            clamp(y.saturating_add(height), self.height),
        );
        if right <= left || bottom <= top {
            return None;
        }
        let stride = self.width as usize * 4;
        let mut rgba = Vec::with_capacity((right - left) * (bottom - top) * 4);
        for row in top..bottom {
            rgba.extend_from_slice(&self.rgba[row * stride + left * 4..row * stride + right * 4]);
        }
        Self::new((right - left) as u32, (bottom - top) as u32, rgba)
    }

    /// Scales the image down, keeping its proportions, until it fits. An image
    /// that fits already is returned as it is; it is never enlarged.
    pub fn fit(self, max_width: u32, max_height: u32) -> Self {
        if self.width <= max_width && self.height <= max_height {
            return self;
        }
        self.fit_ref(max_width, max_height)
    }

    pub(crate) fn fit_ref(&self, max_width: u32, max_height: u32) -> Self {
        let ratio = (f64::from(max_width.max(1)) / f64::from(self.width))
            .min(f64::from(max_height.max(1)) / f64::from(self.height));
        if ratio >= 1.0 {
            return self.clone();
        }
        let width = ((f64::from(self.width) * ratio).round() as u32).max(1);
        let height = ((f64::from(self.height) * ratio).round() as u32).max(1);
        let edges = |from: u32, to: u32| -> Vec<(usize, usize)> {
            (0..to)
                .map(|i| {
                    let start = (u64::from(i) * u64::from(from) / u64::from(to)) as usize;
                    let end = (u64::from(i + 1) * u64::from(from) / u64::from(to)) as usize;
                    (start, end.max(start + 1))
                })
                .collect()
        };
        let columns = edges(self.width, width);
        let stride = self.width as usize * 4;
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        let mut sums = vec![[0u32; 4]; width as usize];
        for (top, bottom) in edges(self.height, height) {
            sums.fill([0; 4]);
            for row in top..bottom {
                let line = &self.rgba[row * stride..(row + 1) * stride];
                for (sum, &(left, right)) in sums.iter_mut().zip(&columns) {
                    for pixel in line[left * 4..right * 4].chunks_exact(4) {
                        for (total, &channel) in sum.iter_mut().zip(pixel) {
                            *total += u32::from(channel);
                        }
                    }
                }
            }
            for (sum, &(left, right)) in sums.iter().zip(&columns) {
                let count = ((right - left) * (bottom - top)) as u32;
                rgba.extend(sum.map(|total| ((total + count / 2) / count) as u8));
            }
        }
        Self {
            width,
            height,
            rgba,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(width: u32, height: u32) -> Pixels {
        let rgba = (0..width * height)
            .flat_map(|i| [i as u8, (i * 3) as u8, (i * 7) as u8, 255])
            .collect();
        Pixels::new(width, height, rgba).unwrap()
    }

    #[test]
    fn png_round_trip_and_size_check() {
        let image = numbered(5, 3);
        assert_eq!(Pixels::from_png(&image.to_png().unwrap()).unwrap(), image);
        assert!(Pixels::new(2, 2, vec![0; 15]).is_none());
        assert!(Pixels::new(0, 2, Vec::new()).is_none());
        assert!(Pixels::from_png(b"nonsense").is_err());
    }

    #[test]
    fn crop_is_clamped_to_the_image() {
        let image = numbered(4, 4);
        let part = image.crop(2, 1, 10, 2).unwrap();
        assert_eq!((part.width, part.height), (2, 2));
        assert_eq!(part.rgba[0], 6, "the pixel in column 2 of row 1");
        assert!(image.crop(4, 0, 2, 2).is_none());
        assert!(image.crop(-5, 0, 3, 2).is_none());
    }

    #[test]
    fn fit_averages_and_never_enlarges() {
        let image = Pixels::new(
            4,
            2,
            [
                [0u8, 0, 0, 255],
                [100, 0, 0, 255],
                [10, 0, 0, 255],
                [30, 0, 0, 255],
            ]
            .repeat(2)
            .concat(),
        )
        .unwrap();
        let small = image.clone().fit(2, 2);
        assert_eq!((small.width, small.height), (2, 1));
        assert_eq!(small.rgba, [50, 0, 0, 255, 20, 0, 0, 255]);
        assert_eq!(image.clone().fit(100, 100), image);
        let odd = numbered(7, 5).fit(3, 100);
        assert_eq!((odd.width, odd.height), (3, 2));
    }
}
