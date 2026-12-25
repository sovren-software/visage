//! Frame type and image processing — YUYV conversion, dark detection, CLAHE.

/// A captured grayscale camera frame.
#[derive(Clone)]
pub struct Frame {
    /// Grayscale pixel data (width * height bytes).
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub timestamp: std::time::Instant,
    pub sequence: u32,
    pub is_dark: bool,
}

impl Frame {
    /// Average pixel brightness (0.0–255.0).
    pub fn avg_brightness(&self) -> f32 {
        mean_brightness(&self.data)
    }
}

/// Average pixel brightness (0.0–255.0) of a grayscale buffer.
fn mean_brightness(gray: &[u8]) -> f32 {
    if gray.is_empty() {
        return 0.0;
    }
    gray.iter().map(|&b| b as f32).sum::<f32>() / gray.len() as f32
}

/// Convert packed YUYV (4:2:2) to grayscale by extracting the Y channel.
///
/// YUYV packs two pixels per 4 bytes: [Y0, U, Y1, V].
/// Grayscale = every even-indexed byte.
pub fn yuyv_to_grayscale(yuyv: &[u8], width: u32, height: u32) -> Result<Vec<u8>, FrameError> {
    let expected = (width * height * 2) as usize;
    if yuyv.len() < expected {
        return Err(FrameError::InvalidLength {
            expected,
            actual: yuyv.len(),
        });
    }
    Ok(yuyv[..expected].iter().step_by(2).copied().collect())
}

/// Check if a frame is dark using an 8-bucket histogram.
///
/// Returns true if >95% of pixels fall in the darkest bucket (0–31).
pub fn is_dark_frame(gray: &[u8], threshold_pct: f32) -> bool {
    if gray.is_empty() {
        return true;
    }
    let dark_count = gray.iter().filter(|&&p| p < 32).count();
    (dark_count as f32 / gray.len() as f32) > threshold_pct
}

/// A frame dimmer than this fraction of its brighter neighbour may be the unlit
/// half of the emitter strobe.
///
/// Measured on raw frames from a `3277:0018`: the unlit half reads 0.25–0.28
/// of the lit one in a room with a window in view, and 0.62–0.76 with the
/// camera pointed straight at the window. Brighter surroundings than that push
/// the ratio past this value, and the unlit half is then kept, as it was
/// before this test existed.
const UNLIT_RATIO: f32 = 0.85;

/// Whether a frame is the unlit half of an IR emitter strobe, judged by the
/// mean brightness of the frames on either side of it.
///
/// [`is_dark_frame`] is an absolute test, so it only catches the unlit half
/// when the room is dark too. With ambient light in view — a window behind the
/// user is enough — the unlit half keeps more than 5% of its pixels above 32
/// and passes as a good frame, although the face in it is not illuminated.
///
/// The frame has to be dimmer than *both* neighbours, which is what separates
/// the strobe from auto-exposure settling: a strobe makes every other frame a
/// local minimum, while exposure moves brightness one way, so a settling frame
/// is dimmer than one neighbour and brighter than the other.
///
/// The margin is taken against the brighter neighbour only. Exposure stepping
/// down underneath the strobe leaves the lit frame after a step barely brighter
/// than the unlit frame before it, so a margin against both would let that
/// unlit frame through. `prev` is `None` for the first frame of a stream.
pub(crate) fn is_unlit_strobe_half(prev: Option<f32>, mean: f32, next: f32) -> bool {
    let prev = prev.unwrap_or(next);
    mean < prev.min(next) && mean < prev.max(next) * UNLIT_RATIO
}

/// Apply Contrast-Limited Adaptive Histogram Equalization (CLAHE) in-place.
///
/// Divides the image into a grid of tiles, computes a clipped histogram
/// per tile, builds CDFs, and uses bilinear interpolation between tile
/// CDFs for smooth output.
pub fn clahe_enhance(gray: &mut [u8], width: u32, height: u32, tiles_x: u32, clip_limit: f32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || gray.len() < w * h {
        return;
    }

    let tiles_y = tiles_x; // square grid
    let tx = tiles_x as usize;
    let ty = tiles_y as usize;
    let tile_w = w / tx;
    let tile_h = h / ty;
    if tile_w == 0 || tile_h == 0 {
        return;
    }
    let tile_pixels = tile_w * tile_h;

    // Build per-tile CDFs
    let mut cdfs: Vec<[f32; 256]> = Vec::with_capacity(tx * ty);

    for row in 0..ty {
        for col in 0..tx {
            let mut hist = [0u32; 256];
            let y0 = row * tile_h;
            let x0 = col * tile_w;

            for y in y0..y0 + tile_h {
                for x in x0..x0 + tile_w {
                    hist[gray[y * w + x] as usize] += 1;
                }
            }

            // Clip histogram
            let clip = (clip_limit * tile_pixels as f32) as u32;
            let mut excess = 0u32;
            for bin in hist.iter_mut() {
                if *bin > clip {
                    excess += *bin - clip;
                    *bin = clip;
                }
            }
            let redist = excess / 256;
            let leftover = (excess % 256) as usize;
            for (i, bin) in hist.iter_mut().enumerate() {
                *bin += redist;
                if i < leftover {
                    *bin += 1;
                }
            }

            // Build CDF
            let mut cdf = [0f32; 256];
            cdf[0] = hist[0] as f32;
            for i in 1..256 {
                cdf[i] = cdf[i - 1] + hist[i] as f32;
            }
            // Normalize to 0–255
            let cdf_min = cdf.iter().find(|&&v| v > 0.0).copied().unwrap_or(0.0);
            let denom = (tile_pixels as f32) - cdf_min;
            if denom > 0.0 {
                for v in cdf.iter_mut() {
                    *v = ((*v - cdf_min) / denom * 255.0).clamp(0.0, 255.0);
                }
            }
            cdfs.push(cdf);
        }
    }

    // Map each pixel using bilinear interpolation between tile CDFs
    for y in 0..h {
        for x in 0..w {
            let pixel = gray[y * w + x] as usize;

            // Which tile center is this pixel near?
            let fy = (y as f32 / tile_h as f32) - 0.5;
            let fx = (x as f32 / tile_w as f32) - 0.5;

            let fy = fy.clamp(0.0, (ty - 1) as f32);
            let fx = fx.clamp(0.0, (tx - 1) as f32);

            let r0 = fy as usize;
            let c0 = fx as usize;
            let r1 = (r0 + 1).min(ty - 1);
            let c1 = (c0 + 1).min(tx - 1);

            let dy = fy - r0 as f32;
            let dx = fx - c0 as f32;

            let tl = cdfs[r0 * tx + c0][pixel];
            let tr = cdfs[r0 * tx + c1][pixel];
            let bl = cdfs[r1 * tx + c0][pixel];
            let br = cdfs[r1 * tx + c1][pixel];

            let top = tl * (1.0 - dx) + tr * dx;
            let bot = bl * (1.0 - dx) + br * dx;
            let val = top * (1.0 - dy) + bot * dy;

            gray[y * w + x] = val.round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("invalid YUYV length: expected {expected}, got {actual}")]
    InvalidLength { expected: usize, actual: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_yuyv_to_grayscale() {
        // 2x1 image: [Y0=100, U=128, Y1=200, V=128]
        let yuyv = vec![100, 128, 200, 128];
        let gray = yuyv_to_grayscale(&yuyv, 2, 1).unwrap();
        assert_eq!(gray, vec![100, 200]);
    }

    #[test]
    fn test_yuyv_to_grayscale_4x2() {
        // 4x2 image = 8 pixels, 16 YUYV bytes
        let yuyv: Vec<u8> = (0..16).collect();
        let gray = yuyv_to_grayscale(&yuyv, 4, 2).unwrap();
        assert_eq!(gray.len(), 8);
        // Even indices: 0, 2, 4, 6, 8, 10, 12, 14
        assert_eq!(gray, vec![0, 2, 4, 6, 8, 10, 12, 14]);
    }

    #[test]
    fn test_yuyv_invalid_length() {
        let yuyv = vec![100, 128]; // too short for 2x1
        let result = yuyv_to_grayscale(&yuyv, 2, 1);
        assert!(result.is_err());
    }

    #[test]
    fn test_dark_frame_all_black() {
        let gray = vec![0u8; 1000];
        assert!(is_dark_frame(&gray, 0.95));
    }

    #[test]
    fn test_dark_frame_normal() {
        let gray = vec![128u8; 1000];
        assert!(!is_dark_frame(&gray, 0.95));
    }

    #[test]
    fn test_dark_frame_empty() {
        assert!(is_dark_frame(&[], 0.95));
    }

    #[test]
    fn test_dark_frame_mostly_dark() {
        // 96% dark, 4% bright → should be dark
        let mut gray = vec![10u8; 960];
        gray.extend(vec![128u8; 40]);
        assert!(is_dark_frame(&gray, 0.95));
    }

    #[test]
    fn test_dark_frame_borderline_bright() {
        // 94% dark, 6% bright → should NOT be dark
        let mut gray = vec![10u8; 940];
        gray.extend(vec![128u8; 60]);
        assert!(!is_dark_frame(&gray, 0.95));
    }

    /// Raw per-frame means from `visage test --strobe` on a Sonix `3277:0018`
    /// (ASUS ROG Flow X13 GV302XV) in a room with a daylit window in view.
    /// Every frame here passes `is_dark_frame`; the even-indexed ones are unlit.
    const STROBE_3277_0018: [f32; 35] = [
        14.61, 60.91, 14.64, 58.81, 14.61, 60.95, 15.28, 59.83, 15.28, 62.34, 15.96, 61.66, 15.99,
        67.20, 17.15, 66.71, 17.17, 66.42, 17.18, 66.27, 17.17, 70.27, 17.88, 70.19, 17.85, 70.09,
        17.81, 70.02, 17.80, 69.86, 17.82, 69.57, 17.84, 69.37, 17.86,
    ];

    /// The same camera pointed straight at the window: the unlit half is still
    /// two thirds as bright as the lit one, and auto-exposure is settling
    /// underneath the strobe for the first dozen frames.
    const STROBE_3277_0018_WINDOW: [f32; 36] = [
        93.00, 145.95, 88.50, 142.29, 87.56, 115.15, 73.46, 114.90, 73.35, 98.91, 64.92, 97.99,
        64.64, 91.81, 61.88, 93.20, 62.86, 95.37, 65.32, 95.01, 64.14, 90.85, 62.71, 91.51, 63.17,
        91.29, 63.18, 91.93, 63.86, 89.34, 63.54, 90.43, 63.68, 90.05, 63.45, 89.69,
    ];

    /// Pointed at the window again, this time with exposure stepping down every
    /// four frames by about as much as the strobe itself swings: frame 20 is
    /// unlit at 123.78 and the lit frame after it reads 128.61.
    const STROBE_3277_0018_WINDOW_STEPPING: [f32; 34] = [
        151.90, 219.51, 157.99, 217.14, 155.40, 213.66, 152.06, 211.65, 151.50, 211.21, 154.33,
        213.03, 155.31, 211.25, 153.58, 212.53, 157.50, 175.98, 124.01, 176.10, 123.78, 128.61,
        86.60, 129.76, 88.25, 95.99, 63.69, 93.98, 62.06, 72.34, 48.70, 72.89, 49.20, 70.64,
    ];

    /// `(mean, is_dark)` per frame of a `visage test --strobe` manifest.
    fn manifest(tsv: &str) -> Vec<(f32, bool)> {
        tsv.lines()
            .skip(1)
            .map(|line| {
                let cols: Vec<&str> = line.split('\t').collect();
                (cols[3].parse().unwrap(), cols[2] == "true")
            })
            .collect()
    }

    /// Verdict for every frame that has a successor, as the capture loop sees it.
    fn unlit_verdicts(means: &[f32]) -> Vec<bool> {
        (0..means.len() - 1)
            .map(|i| {
                let prev = i.checked_sub(1).map(|p| means[p]);
                is_unlit_strobe_half(prev, means[i], means[i + 1])
            })
            .collect()
    }

    fn assert_matches_manifest(tsv: &str) {
        let frames = manifest(tsv);
        let means: Vec<f32> = frames.iter().map(|&(mean, _)| mean).collect();
        for (i, unlit) in unlit_verdicts(&means).into_iter().enumerate() {
            assert_eq!(unlit, frames[i].1, "frame {i} (mean {})", means[i]);
        }
    }

    #[test]
    fn test_strobe_rejects_unlit_halves() {
        for (i, unlit) in unlit_verdicts(&STROBE_3277_0018).into_iter().enumerate() {
            assert_eq!(unlit, i % 2 == 0, "frame {i}");
        }
    }

    #[test]
    fn test_strobe_rejects_unlit_halves_starting_lit() {
        let verdicts = unlit_verdicts(&STROBE_3277_0018[1..]);
        for (i, unlit) in verdicts.into_iter().enumerate() {
            assert_eq!(unlit, i % 2 == 1, "frame {i}");
        }
    }

    #[test]
    fn test_strobe_rejects_unlit_halves_against_a_window() {
        let verdicts = unlit_verdicts(&STROBE_3277_0018_WINDOW);
        for (i, unlit) in verdicts.into_iter().enumerate() {
            assert_eq!(unlit, i % 2 == 0, "frame {i}");
        }
    }

    #[test]
    fn test_strobe_rejects_unlit_halves_while_exposure_steps() {
        let verdicts = unlit_verdicts(&STROBE_3277_0018_WINDOW_STEPPING);
        for (i, unlit) in verdicts.into_iter().enumerate() {
            assert_eq!(unlit, i % 2 == 0, "frame {i}");
        }
    }

    /// The dark-room recordings, where `is_dark_frame` was already right: the
    /// relative test has to agree with it, including while auto-exposure pulls
    /// the lit half down by a factor of fourteen in the phone-spoof run.
    #[test]
    fn test_strobe_agrees_with_dark_room_recordings() {
        assert_matches_manifest(include_str!(
            "../../../docs/hardware-reports/data/strobe-3277-0055-live.tsv"
        ));
        assert_matches_manifest(include_str!(
            "../../../docs/hardware-reports/data/strobe-3277-0055-phone-spoof.tsv"
        ));
    }

    #[test]
    fn test_strobe_keeps_frames_while_exposure_settles() {
        let falling = [201.55, 172.57, 153.97, 138.10, 126.06, 116.35, 98.62];
        assert!(unlit_verdicts(&falling).iter().all(|&unlit| !unlit));
    }

    /// The first frame has no predecessor to show that a rise is one-way, so a
    /// rise steeper than `UNLIT_RATIO` costs that one frame and no other.
    #[test]
    fn test_strobe_drops_only_the_first_frame_of_a_steep_rise() {
        let rising = [98.62, 116.35, 126.06, 138.10, 153.97, 172.57, 201.55];
        let verdicts = unlit_verdicts(&rising);
        assert!(verdicts[0]);
        assert!(verdicts[1..].iter().all(|&unlit| !unlit));
    }

    /// `Camera::capture_inner` skips the look-ahead on the strength of this.
    #[test]
    fn test_strobe_keeps_a_frame_no_dimmer_than_its_predecessor() {
        for next in [0.0, 50.0, 80.0, 255.0] {
            assert!(!is_unlit_strobe_half(Some(80.0), 80.0, next));
            assert!(!is_unlit_strobe_half(Some(80.0), 120.0, next));
        }
    }

    #[test]
    fn test_strobe_keeps_steady_frames() {
        assert!(unlit_verdicts(&[80.0; 10]).iter().all(|&unlit| !unlit));
    }

    #[test]
    fn test_strobe_keeps_frames_after_a_lasting_drop() {
        // Light goes out after the second frame and stays out.
        let verdicts = unlit_verdicts(&[80.0, 80.0, 20.0, 20.0, 20.0, 20.0]);
        assert!(verdicts.iter().all(|&unlit| !unlit));
    }

    #[test]
    fn test_mean_brightness_empty() {
        assert_eq!(mean_brightness(&[]), 0.0);
    }

    #[test]
    fn test_clahe_increases_contrast() {
        // Low-contrast 16x16 image: all pixels between 100–110
        let w = 16u32;
        let h = 16u32;
        let mut gray: Vec<u8> = (0..(w * h) as usize)
            .map(|i| 100 + (i % 11) as u8)
            .collect();

        let orig_stddev = stddev(&gray);
        clahe_enhance(&mut gray, w, h, 2, 0.02);
        let new_stddev = stddev(&gray);

        // CLAHE should increase contrast (stddev should grow)
        assert!(
            new_stddev > orig_stddev,
            "CLAHE should increase contrast: orig={orig_stddev:.2}, new={new_stddev:.2}"
        );
    }

    fn stddev(data: &[u8]) -> f32 {
        let n = data.len() as f32;
        let mean = data.iter().map(|&b| b as f32).sum::<f32>() / n;
        let variance = data.iter().map(|&b| (b as f32 - mean).powi(2)).sum::<f32>() / n;
        variance.sqrt()
    }
}
