//! Call video pictures in the helper: a tightly packed I420 frame, the
//! conversions from what cameras and screen captures deliver (YUYV, NV12,
//! I420, 32-bit RGB/BGR, MJPEG) and scaling. Everything is even-sized
//! (H.264 4:2:0 needs it) and bounds-checked: a capture that hands over
//! fewer bytes than its format implies gives `None`, never a panic.

/// One 4:2:0 picture, planes without padding.
#[derive(Clone, PartialEq, Eq)]
pub struct I420 {
    /// Width (even).
    pub w: usize,
    /// Height (even).
    pub h: usize,
    /// Luma, `w * h`.
    pub y: Vec<u8>,
    /// Cb, `w/2 * h/2`.
    pub u: Vec<u8>,
    /// Cr, `w/2 * h/2`.
    pub v: Vec<u8>,
}

impl std::fmt::Debug for I420 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "I420({}x{})", self.w, self.h)
    }
}

/// Largest source picture accepted (8K is plenty for a monitor).
pub const MAX_SOURCE_EDGE: usize = 8192;

fn even(n: usize) -> usize {
    n & !1
}

fn ok_size(w: usize, h: usize) -> Option<(usize, usize)> {
    let (w, h) = (even(w), even(h));
    (w >= 2 && h >= 2 && w <= MAX_SOURCE_EDGE && h <= MAX_SOURCE_EDGE).then_some((w, h))
}

impl I420 {
    /// A flat colour (limited-range YUV).
    pub fn solid(w: usize, h: usize, y: u8, u: u8, v: u8) -> Self {
        let (w, h) = (even(w.max(2)), even(h.max(2)));
        Self {
            w,
            h,
            y: vec![y; w * h],
            u: vec![u; w / 2 * h / 2],
            v: vec![v; w / 2 * h / 2],
        }
    }

    /// Black.
    pub fn black(w: usize, h: usize) -> Self {
        Self::solid(w, h, 16, 128, 128)
    }

    /// From packed 32-bit pixels; `order` gives the byte offsets of R, G
    /// and B within a pixel (RGBA/RGBx = `[0,1,2]`, BGRA/BGRx = `[2,1,0]`).
    pub fn from_rgb32(
        px: &[u8],
        w: usize,
        h: usize,
        stride: usize,
        order: [usize; 3],
    ) -> Option<Self> {
        let (ew, eh) = ok_size(w, h)?;
        if stride < w * 4 || px.len() < stride * (h - 1) + w * 4 {
            return None;
        }
        let mut out = Self::black(ew, eh);
        let rgb = |x: usize, y: usize| {
            let o = y * stride + x * 4;
            (
                i32::from(px[o + order[0]]),
                i32::from(px[o + order[1]]),
                i32::from(px[o + order[2]]),
            )
        };
        for y in 0..eh {
            for x in 0..ew {
                let (r, g, b) = rgb(x, y);
                out.y[y * ew + x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            }
        }
        for cy in 0..eh / 2 {
            for cx in 0..ew / 2 {
                let (mut r, mut g, mut b) = (0, 0, 0);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = rgb(cx * 2 + dx, cy * 2 + dy);
                    r += p.0;
                    g += p.1;
                    b += p.2;
                }
                let (r, g, b) = (r / 4, g / 4, b / 4);
                let o = cy * (ew / 2) + cx;
                out.u[o] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                out.v[o] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
        Some(out)
    }

    /// From packed RGBA (tight rows).
    pub fn from_rgba(px: &[u8], w: usize, h: usize) -> Option<Self> {
        Self::from_rgb32(px, w, h, w * 4, [0, 1, 2])
    }

    /// From packed RGB, 3 bytes a pixel (decoded MJPEG).
    pub fn from_rgb24(px: &[u8], w: usize, h: usize) -> Option<Self> {
        Self::from_rgb24_stride(px, w, h, w * 3, false)
    }

    /// From packed 24-bit RGB (or BGR) rows of `stride` bytes.
    pub fn from_rgb24_stride(
        px: &[u8],
        w: usize,
        h: usize,
        stride: usize,
        bgr: bool,
    ) -> Option<Self> {
        if w == 0 || h == 0 || stride < w * 3 || px.len() < stride * (h - 1) + w * 3 {
            return None;
        }
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for p in px[y * stride..y * stride + w * 3].as_chunks::<3>().0 {
                if bgr {
                    rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
                } else {
                    rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
                }
            }
        }
        Self::from_rgba(&rgba, w, h)
    }

    /// From YUYV 4:2:2 (YUY2), the usual raw webcam format.
    pub fn from_yuyv(px: &[u8], w: usize, h: usize, stride: usize) -> Option<Self> {
        Self::from_422(px, w, h, stride, false)
    }

    /// From UYVY 4:2:2.
    pub fn from_uyvy(px: &[u8], w: usize, h: usize, stride: usize) -> Option<Self> {
        Self::from_422(px, w, h, stride, true)
    }

    /// Packed 4:2:2, luma first (YUYV) or chroma first (UYVY).
    fn from_422(px: &[u8], w: usize, h: usize, stride: usize, uyvy: bool) -> Option<Self> {
        let (yo, uo, vo) = if uyvy { (1, 0, 2) } else { (0, 1, 3) };
        let (ew, eh) = ok_size(w, h)?;
        if stride < w * 2 || px.len() < stride * (h - 1) + w * 2 {
            return None;
        }
        let mut out = Self::black(ew, eh);
        for y in 0..eh {
            let row = &px[y * stride..];
            for x in 0..ew {
                out.y[y * ew + x] = row[x * 2 + yo];
            }
            if y % 2 == 0 {
                let next = &px[(y + 1) * stride..];
                for cx in 0..ew / 2 {
                    let o = cx * 4;
                    let c = (y / 2) * (ew / 2) + cx;
                    out.u[c] = ((u16::from(row[o + uo]) + u16::from(next[o + uo])) / 2) as u8;
                    out.v[c] = ((u16::from(row[o + vo]) + u16::from(next[o + vo])) / 2) as u8;
                }
            }
        }
        Some(out)
    }

    /// From NV12 (luma plane, then interleaved CbCr).
    pub fn from_nv12(px: &[u8], w: usize, h: usize, stride: usize) -> Option<Self> {
        let (ew, eh) = ok_size(w, h)?;
        let uv_off = stride * h;
        if stride < w || px.len() < uv_off + stride * (h / 2 - 1) + ew {
            return None;
        }
        let mut out = Self::black(ew, eh);
        for y in 0..eh {
            out.y[y * ew..(y + 1) * ew].copy_from_slice(&px[y * stride..y * stride + ew]);
        }
        for cy in 0..eh / 2 {
            let row = &px[uv_off + cy * stride..];
            for cx in 0..ew / 2 {
                out.u[cy * (ew / 2) + cx] = row[cx * 2];
                out.v[cy * (ew / 2) + cx] = row[cx * 2 + 1];
            }
        }
        Some(out)
    }

    /// From planar I420 with a luma stride (chroma stride = half).
    pub fn from_i420(px: &[u8], w: usize, h: usize, stride: usize) -> Option<Self> {
        let (ew, eh) = ok_size(w, h)?;
        let cs = stride / 2;
        let u_off = stride * h;
        let v_off = u_off + cs * (h / 2);
        if stride < w || px.len() < v_off + cs * (h / 2) {
            return None;
        }
        let mut out = Self::black(ew, eh);
        for y in 0..eh {
            out.y[y * ew..(y + 1) * ew].copy_from_slice(&px[y * stride..y * stride + ew]);
        }
        for cy in 0..eh / 2 {
            let cw = ew / 2;
            out.u[cy * cw..(cy + 1) * cw]
                .copy_from_slice(&px[u_off + cy * cs..u_off + cy * cs + cw]);
            out.v[cy * cw..(cy + 1) * cw]
                .copy_from_slice(&px[v_off + cy * cs..v_off + cy * cs + cw]);
        }
        Some(out)
    }

    /// From a JPEG (MJPEG cameras).
    pub fn from_jpeg(data: &[u8]) -> Option<Self> {
        let img = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg).ok()?;
        let rgb = img.to_rgb8();
        let (w, h) = (rgb.width() as usize, rgb.height() as usize);
        Self::from_rgb24(rgb.as_raw(), w, h)
    }

    /// Bilinear scale to exactly `w`x`h` (both made even).
    pub fn scaled(&self, w: usize, h: usize) -> Self {
        let (w, h) = (even(w.max(2)), even(h.max(2)));
        if (w, h) == (self.w, self.h) {
            return self.clone();
        }
        Self {
            w,
            h,
            y: scale_plane(&self.y, self.w, self.h, w, h),
            u: scale_plane(&self.u, self.w / 2, self.h / 2, w / 2, h / 2),
            v: scale_plane(&self.v, self.w / 2, self.h / 2, w / 2, h / 2),
        }
    }

    /// Mirrored left to right (the self view, like a mirror).
    pub fn mirrored(&self) -> Self {
        let flip = |p: &[u8], w: usize| -> Vec<u8> {
            p.chunks(w.max(1))
                .flat_map(|row| row.iter().rev().copied())
                .collect()
        };
        Self {
            w: self.w,
            h: self.h,
            y: flip(&self.y, self.w),
            u: flip(&self.u, self.w / 2),
            v: flip(&self.v, self.w / 2),
        }
    }
}

/// Bilinear resampling of one plane (16.16 fixed point); when shrinking
/// more than 2x the taps are spread so detail is averaged, not skipped.
fn scale_plane(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh {
        return out;
    }
    let fx = ((sw as u64) << 16) / dw as u64;
    let fy = ((sh as u64) << 16) / dh as u64;
    let px = |x: usize, y: usize| u32::from(src[y.min(sh - 1) * sw + x.min(sw - 1)]);
    let sample = |sx: u64, sy: u64| {
        let (x0, y0) = ((sx >> 16) as usize, (sy >> 16) as usize);
        let (ax, ay) = ((sx & 0xffff) as u32 >> 8, (sy & 0xffff) as u32 >> 8);
        let top = px(x0, y0) * (256 - ax) + px(x0 + 1, y0) * ax;
        let bot = px(x0, y0 + 1) * (256 - ax) + px(x0 + 1, y0 + 1) * ax;
        (top * (256 - ay) + bot * ay) >> 16
    };
    let spread = fx > (2 << 16) || fy > (2 << 16);
    for y in 0..dh {
        let sy = (y as u64 * fy + fy / 2).saturating_sub(1 << 15);
        for x in 0..dw {
            let sx = (x as u64 * fx + fx / 2).saturating_sub(1 << 15);
            let v = if spread {
                let (qx, qy) = (fx / 4, fy / 4);
                (sample(sx.saturating_sub(qx), sy.saturating_sub(qy))
                    + sample(sx + qx, sy.saturating_sub(qy))
                    + sample(sx.saturating_sub(qx), sy + qy)
                    + sample(sx + qx, sy + qy)
                    + 2)
                    / 4
            } else {
                sample(sx, sy)
            };
            out[y * dw + x] = v.min(255) as u8;
        }
    }
    out
}

/// The largest even size of aspect `w:h` inside `max_w`x`max_h` (never
/// upscaled).
pub fn fit_even(w: usize, h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    if w == 0 || h == 0 {
        return (even(max_w.max(2)), even(max_h.max(2)));
    }
    let s = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    (
        even(((w as f64 * s).round() as usize).max(2)),
        even(((h as f64 * s).round() as usize).max(2)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(f: &I420) -> (u8, u8, u8) {
        (f.y[f.y.len() / 2], f.u[f.u.len() / 2], f.v[f.v.len() / 2])
    }

    #[test]
    fn rgb_converts_to_limited_range_yuv() {
        let white = I420::from_rgba(&[255; 4 * 4 * 4], 4, 4).unwrap();
        assert_eq!(grey(&white), (235, 128, 128));
        let black = I420::from_rgba(&[0, 0, 0, 255].repeat(16), 4, 4).unwrap();
        assert_eq!(grey(&black), (16, 128, 128));
        // BGRx order: pure blue has high Cb.
        let blue = I420::from_rgb32(&[255, 0, 0, 0].repeat(16), 4, 4, 16, [2, 1, 0]).unwrap();
        assert!(blue.u[0] > 200 && blue.v[0] < 128);
    }

    #[test]
    fn yuyv_nv12_and_i420_keep_the_samples() {
        // 2x2 YUYV: Y0 U Y1 V per row.
        let yuyv = [10, 100, 20, 200, 30, 110, 40, 210];
        let f = I420::from_yuyv(&yuyv, 2, 2, 4).unwrap();
        assert_eq!(f.y, vec![10, 20, 30, 40]);
        assert_eq!((f.u[0], f.v[0]), (105, 205));
        let uyvy = [100, 10, 200, 20, 110, 30, 210, 40];
        let f = I420::from_uyvy(&uyvy, 2, 2, 4).unwrap();
        assert_eq!(f.y, vec![10, 20, 30, 40]);
        assert_eq!((f.u[0], f.v[0]), (105, 205));
        let bgr = I420::from_rgb24_stride(
            &[255, 0, 0, 255, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0],
            2,
            2,
            7,
            true,
        )
        .unwrap();
        assert!(bgr.u[0] > 150, "blue-ish");
        let nv12 = [1, 2, 3, 4, 50, 60];
        let f = I420::from_nv12(&nv12, 2, 2, 2).unwrap();
        assert_eq!((f.y.clone(), f.u[0], f.v[0]), (vec![1, 2, 3, 4], 50, 60));
        let i420 = [1, 2, 3, 4, 7, 8];
        let f = I420::from_i420(&i420, 2, 2, 2).unwrap();
        assert_eq!((f.u[0], f.v[0]), (7, 8));
    }

    #[test]
    fn short_or_odd_input_is_refused_or_trimmed() {
        assert!(I420::from_yuyv(&[0; 7], 2, 2, 4).is_none());
        assert!(I420::from_nv12(&[0; 5], 2, 2, 2).is_none());
        assert!(I420::from_rgba(&[0; 15], 2, 2).is_none());
        assert!(I420::from_rgba(&[0; 4], 1, 1).is_none());
        // Odd sizes lose the last column / row.
        let f = I420::from_rgba(&[9; 3 * 3 * 4], 3, 3).unwrap();
        assert_eq!((f.w, f.h), (2, 2));
        assert!(I420::from_jpeg(b"not a jpeg").is_none());
    }

    #[test]
    fn scaling_keeps_flat_colour_and_sizes_even() {
        let f = I420::solid(64, 36, 100, 90, 80);
        let s = f.scaled(31, 17);
        assert_eq!((s.w, s.h), (30, 16));
        assert!(s.y.iter().all(|&v| v == 100));
        assert!(s.u.iter().all(|&v| v == 90));
        let big = I420::solid(1920, 1080, 50, 128, 128).scaled(640, 360);
        assert!(big.y.iter().all(|&v| v == 50));
        assert_eq!(fit_even(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit_even(1080, 1920, 640, 360), (202, 360));
        assert_eq!(fit_even(320, 180, 640, 360), (320, 180));
    }

    #[test]
    fn mirror_flips_rows() {
        let mut f = I420::black(4, 2);
        f.y = vec![1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(f.mirrored().y, vec![4, 3, 2, 1, 8, 7, 6, 5]);
    }
}
