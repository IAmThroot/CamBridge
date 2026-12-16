//! Platform-independent I420 -> RGBA / YUYV conversion with crop, scale, flips and rotation.
//!
//! The source is rotated/flipped first, then centre-"cover" cropped to the destination aspect
//! ratio and scaled with nearest-neighbour sampling.

use std::cell::RefCell;

/// Clockwise rotation applied to the incoming picture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    pub const ALL: [Rotation; 4] = [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270];

    pub fn label(self) -> &'static str {
        match self {
            Rotation::R0 => "0° (none)",
            Rotation::R90 => "90° clockwise",
            Rotation::R180 => "180°",
            Rotation::R270 => "270° clockwise",
        }
    }

    fn swaps_axes(self) -> bool {
        matches!(self, Rotation::R90 | Rotation::R270)
    }

    /// Size of a `w x h` picture after this rotation.
    pub fn oriented(self, w: usize, h: usize) -> (usize, usize) {
        if self.swaps_axes() {
            (h, w)
        } else {
            (w, h)
        }
    }
}

/// Output orientation changes applied during conversion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Transform {
    /// Mirror image (flip horizontally).
    pub mirror: bool,
    /// Upside-down (flip vertically).
    pub flip_v: bool,
    pub rotation: Rotation,
}

/// Borrowed planar I420 (YUV 4:2:0) frame.
pub struct I420Frame<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
    pub width: usize,
    pub height: usize,
}

impl I420Frame<'_> {
    /// Checks that every plane is large enough for the declared geometry.
    pub fn is_valid(&self) -> bool {
        if self.width < 2 || self.height < 2 {
            return false;
        }
        let cw = self.width.div_ceil(2);
        let ch = self.height.div_ceil(2);
        self.y_stride >= self.width
            && self.u_stride >= cw
            && self.v_stride >= cw
            && self.y.len() >= self.y_stride * (self.height - 1) + self.width
            && self.u.len() >= self.u_stride * (ch - 1) + cw
            && self.v.len() >= self.v_stride * (ch - 1) + cw
    }
}

/// Centre "cover" crop of an `sw x sh` picture to the aspect ratio of `dw x dh`.
fn crop_rect(sw: usize, sh: usize, dw: usize, dh: usize) -> (usize, usize, usize, usize) {
    if sw * dh > sh * dw {
        let cw = (sh * dw / dh).clamp(1, sw);
        ((sw - cw) / 2, 0, cw, sh)
    } else {
        let ch = (sw * dh / dw).clamp(1, sh);
        (0, (sh - ch) / 2, sw, ch)
    }
}

#[derive(Default)]
struct MapperScratch {
    xmap: Vec<usize>,
    ymap: Vec<usize>,
}

thread_local! {
    static MAPPER_SCRATCH: RefCell<MapperScratch> = RefCell::new(MapperScratch::default());
}

/// Maps destination pixels to source pixels using a reusable scratch buffer.
struct Mapper<'a> {
    xmap: &'a [usize],
    ymap: &'a [usize],
    rotation: Rotation,
    sw: usize,
    sh: usize,
}

impl Mapper<'_> {
    fn with<R>(
        sw: usize,
        sh: usize,
        dw: usize,
        dh: usize,
        t: Transform,
        f: impl FnOnce(&Mapper<'_>) -> R,
    ) -> R {
        MAPPER_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let (ow, oh) = t.rotation.oriented(sw, sh);
            let (x0, y0, cw, ch) = crop_rect(ow, oh, dw, dh);
            scratch.xmap.clear();
            scratch
                .xmap
                .extend((0..dw).map(|dx| x0 + (if t.mirror { dw - 1 - dx } else { dx }) * cw / dw));
            scratch.ymap.clear();
            scratch
                .ymap
                .extend((0..dh).map(|dy| y0 + (if t.flip_v { dh - 1 - dy } else { dy }) * ch / dh));
            let map = Mapper {
                xmap: &scratch.xmap,
                ymap: &scratch.ymap,
                rotation: t.rotation,
                sw,
                sh,
            };
            f(&map)
        })
    }

    /// Source `(x, y)` for destination pixel `(dx, dy)`.
    #[inline(always)]
    fn src(&self, dx: usize, dy: usize) -> (usize, usize) {
        let (ox, oy) = (self.xmap[dx], self.ymap[dy]);
        match self.rotation {
            Rotation::R0 => (ox, oy),
            Rotation::R90 => (oy, self.sh - 1 - ox),
            Rotation::R180 => (self.sw - 1 - ox, self.sh - 1 - oy),
            Rotation::R270 => (self.sw - 1 - oy, ox),
        }
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Limited-range YUV -> RGB (BT.601 for SD, BT.709 for HD).
#[inline(always)]
fn yuv_to_rgb(y: u8, u: u8, v: u8, bt709: bool) -> [u8; 3] {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    if bt709 {
        [
            clamp_u8((298 * c + 459 * e + 128) >> 8),
            clamp_u8((298 * c - 55 * d - 136 * e + 128) >> 8),
            clamp_u8((298 * c + 541 * d + 128) >> 8),
        ]
    } else {
        [
            clamp_u8((298 * c + 409 * e + 128) >> 8),
            clamp_u8((298 * c - 100 * d - 208 * e + 128) >> 8),
            clamp_u8((298 * c + 516 * d + 128) >> 8),
        ]
    }
}

/// Precomputed chroma offsets for a `(u, v)` pair so two horizontal pixels share chroma math.
#[inline(always)]
fn chroma_offsets(u: u8, v: u8, bt709: bool) -> (i32, i32, i32) {
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    if bt709 {
        (459 * e + 128, -55 * d - 136 * e + 128, 541 * d + 128)
    } else {
        (409 * e + 128, -100 * d - 208 * e + 128, 516 * d + 128)
    }
}

/// Convert packed bottom-up BGR24 to top-down RGBA8 for the GUI preview without re-decoding YUV.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn bgr24_bottom_up_to_rgba(
    bgr: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    out: &mut Vec<u8>,
) {
    out.clear();
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || bgr.len() < sw * sh * 3 {
        return;
    }
    out.resize(dw * dh * 4, 0);
    let src_stride = sw * 3;
    MAPPER_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.xmap.clear();
        scratch.xmap.extend((0..dw).map(|dx| (dx * sw / dw) * 3));
        let xmap = &scratch.xmap;
        for (dy, dst_row) in out.chunks_exact_mut(dw * 4).enumerate() {
            let sy = sh - 1 - (dy * sh / dh);
            let src_row = &bgr[sy * src_stride..sy * src_stride + src_stride];
            for (&sx3, px) in xmap.iter().zip(dst_row.as_chunks_mut::<4>().0.iter_mut()) {
                *px = [src_row[sx3 + 2], src_row[sx3 + 1], src_row[sx3], 255];
            }
        }
    });
}

/// Run `work(dy_base, band)` across up to 4 threads for HD+ frames, keeping
/// top-down row order (the mirror of `run_bgr_bands` for bottom-up output).
#[cfg_attr(not(windows), allow(dead_code))]
fn run_row_bands<F>(out: &mut [u8], stride: usize, dw: usize, dh: usize, work: F)
where
    F: Fn(usize, &mut [u8]) + Sync,
{
    let workers = if dw * dh >= 1280 * 720 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4)
            .min(dh)
    } else {
        1
    };
    if workers <= 1 {
        work(0, out);
        return;
    }
    let rows_per_band = dh.div_ceil(workers);
    let band_bytes = rows_per_band * stride;
    let mut bands: Vec<(usize, &mut [u8])> = Vec::with_capacity(workers);
    let mut row_offset = 0usize;
    for chunk in out.chunks_mut(band_bytes) {
        let band_rows = chunk.len() / stride;
        bands.push((row_offset, chunk));
        row_offset += band_rows;
    }
    let Some((last, rest)) = bands.split_last_mut() else {
        return;
    };
    let work_ref = &work;
    std::thread::scope(|s| {
        for (dy_base, chunk) in rest.iter_mut() {
            let dy_base = *dy_base;
            s.spawn(move || work_ref(dy_base, chunk));
        }
        work_ref(last.0, last.1);
    });
}

/// Convert to RGBA8 (GUI preview, screenshots). Leaves `out` empty for invalid input.
pub fn i420_to_rgba(src: &I420Frame, dw: usize, dh: usize, t: Transform, out: &mut Vec<u8>) {
    out.clear();
    if dw == 0 || dh == 0 || !src.is_valid() {
        return;
    }
    out.resize(dw * dh * 4, 0);
    let bt709 = src.width >= 1280 || src.height >= 720;
    Mapper::with(src.width, src.height, dw, dh, t, |map| {
        run_row_bands(out, dw * 4, dw, dh, |dy_base, band| {
            for (local_dy, row) in band.chunks_exact_mut(dw * 4).enumerate() {
                let dy = dy_base + local_dy;
                for (dx, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (sx, sy) = map.src(dx, dy);
                    let [r, g, b] = yuv_to_rgb(
                        src.y[sy * src.y_stride + sx],
                        src.u[(sy >> 1) * src.u_stride + (sx >> 1)],
                        src.v[(sy >> 1) * src.v_stride + (sx >> 1)],
                        bt709,
                    );
                    *px = [r, g, b, 255];
                }
            }
        });
    });
}

/// Convert contiguous pixel pairs so both luma samples share one chroma load.
/// Row slices keep the inner loop independent of crop, orientation and plane stride.
fn bgr_row(y: &[u8], u: &[u8], v: &[u8], bt709: bool, row: &mut [u8]) {
    for (((ys, &u), &v), pair) in y
        .as_chunks::<2>()
        .0
        .iter()
        .zip(u)
        .zip(v)
        .zip(row.as_chunks_mut::<6>().0.iter_mut())
    {
        let (cr, cg, cb) = chroma_offsets(u, v, bt709);
        let c0 = 298 * (i32::from(ys[0]) - 16);
        let c1 = 298 * (i32::from(ys[1]) - 16);
        pair[0] = clamp_u8((c0 + cb) >> 8);
        pair[1] = clamp_u8((c0 + cg) >> 8);
        pair[2] = clamp_u8((c0 + cr) >> 8);
        pair[3] = clamp_u8((c1 + cb) >> 8);
        pair[4] = clamp_u8((c1 + cg) >> 8);
        pair[5] = clamp_u8((c1 + cr) >> 8);
    }
    if y.len() % 2 == 1 {
        let x = y.len() - 1;
        let [r, g, b] = yuv_to_rgb(y[x], u[x / 2], v[x / 2], bt709);
        row[3 * x..].copy_from_slice(&[b, g, r]);
    }
}

/// Run `work(dy_base, band)` across up to 4 threads for HD+ frames, keeping bottom-up row order.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_bgr_bands<F>(out: &mut [u8], stride: usize, dw: usize, dh: usize, work: F)
where
    F: Fn(usize, &mut [u8]) + Sync,
{
    let workers = if dw * dh >= 1280 * 720 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4)
            .min(dh)
    } else {
        1
    };
    if workers <= 1 {
        work(0, out);
        return;
    }
    let rows_per_band = dh.div_ceil(workers);
    let band_bytes = rows_per_band * stride;
    let mut bands: Vec<(usize, &mut [u8])> = Vec::with_capacity(workers);
    let mut row_offset = 0usize;
    for chunk in out.chunks_mut(band_bytes) {
        let band_rows = chunk.len() / stride;
        let dy_base = dh - row_offset - band_rows;
        row_offset += band_rows;
        bands.push((dy_base, chunk));
    }
    let Some((last, rest)) = bands.split_last_mut() else {
        return;
    };
    let work_ref = &work;
    std::thread::scope(|s| {
        for (dy_base, chunk) in rest.iter_mut() {
            let dy_base = *dy_base;
            s.spawn(move || work_ref(dy_base, chunk));
        }
        work_ref(last.0, last.1);
    });
}

/// Convert to packed BGR24 (bottom-up rows) for Windows DirectShow virtual webcam.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn i420_to_bgr24_bottom_up(
    src: &I420Frame,
    dw: usize,
    dh: usize,
    t: Transform,
    out: &mut Vec<u8>,
) {
    if dw == 0 || dh == 0 || !src.is_valid() {
        out.clear();
        return;
    }
    let stride = dw * 3;
    out.resize(stride * dh, 0);
    let bt709 = src.width >= 1280 || src.height >= 720;
    if t.rotation == Rotation::R0 && !t.mirror && dw == src.width && dh == src.height {
        run_bgr_bands(out, stride, dw, dh, |dy_base, band| {
            for (local_dy, row) in band.chunks_exact_mut(stride).rev().enumerate() {
                let dy = dy_base + local_dy;
                let sy = if t.flip_v { dh - 1 - dy } else { dy };
                bgr_row(
                    &src.y[sy * src.y_stride..][..dw],
                    &src.u[(sy / 2) * src.u_stride..][..dw.div_ceil(2)],
                    &src.v[(sy / 2) * src.v_stride..][..dw.div_ceil(2)],
                    bt709,
                    row,
                );
            }
        });
        return;
    }
    Mapper::with(src.width, src.height, dw, dh, t, |map| {
        if !t.rotation.swaps_axes() && src.width <= dw.saturating_mul(2) {
            run_bgr_bands(out, stride, dw, dh, |dy_base, band| {
                let mut converted = vec![0; src.width * 3];
                let mut previous = None;
                for (local_dy, row) in band.chunks_exact_mut(stride).rev().enumerate() {
                    let dy = dy_base + local_dy;
                    let (_, sy) = map.src(0, dy);
                    if previous != Some(sy) {
                        bgr_row(
                            &src.y[sy * src.y_stride..][..src.width],
                            &src.u[(sy / 2) * src.u_stride..][..src.width.div_ceil(2)],
                            &src.v[(sy / 2) * src.v_stride..][..src.width.div_ceil(2)],
                            bt709,
                            &mut converted,
                        );
                        previous = Some(sy);
                    }
                    let pixels = converted.as_chunks::<3>().0;
                    for (dx, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                        *px = pixels[map.src(dx, dy).0];
                    }
                }
            });
            return;
        }
        run_bgr_bands(out, stride, dw, dh, |dy_base, band| {
            for (local_dy, row) in band.chunks_exact_mut(stride).rev().enumerate() {
                let dy = dy_base + local_dy;
                for (dx, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    let (sx, sy) = map.src(dx, dy);
                    let [r, g, b] = yuv_to_rgb(
                        src.y[sy * src.y_stride + sx],
                        src.u[(sy >> 1) * src.u_stride + (sx >> 1)],
                        src.v[(sy >> 1) * src.v_stride + (sx >> 1)],
                        bt709,
                    );
                    *px = [b, g, r];
                }
            }
        });
    });
}

/// Convert to packed YUYV (YUV 4:2:2) for the virtual webcam. `dw` must be even.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn i420_to_yuyv(src: &I420Frame, dw: usize, dh: usize, t: Transform, out: &mut Vec<u8>) {
    out.clear();
    if dw < 2 || dh == 0 || !dw.is_multiple_of(2) || !src.is_valid() {
        return;
    }
    out.resize(dw * dh * 2, 0);
    Mapper::with(src.width, src.height, dw, dh, t, |map| {
        run_row_bands(out, dw * 2, dw, dh, |dy_base, band| {
            for (local_dy, row) in band.chunks_exact_mut(dw * 2).enumerate() {
                let dy = dy_base + local_dy;
                for (pair, quad) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (xa, ya) = map.src(pair * 2, dy);
                    let (xb, yb) = map.src(pair * 2 + 1, dy);
                    quad[0] = src.y[ya * src.y_stride + xa];
                    quad[1] = src.u[(ya >> 1) * src.u_stride + (xa >> 1)];
                    quad[2] = src.y[yb * src.y_stride + xb];
                    quad[3] = src.v[(ya >> 1) * src.v_stride + (xa >> 1)];
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame<'a>(
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        width: usize,
        height: usize,
    ) -> I420Frame<'a> {
        I420Frame {
            y,
            u,
            v,
            y_stride: width,
            u_stride: width / 2,
            v_stride: width / 2,
            width,
            height,
        }
    }

    #[test]
    fn white_frame_to_yuyv() {
        let (y, u, v) = (vec![235u8; 16], vec![128u8; 4], vec![128u8; 4]);
        let f = frame(&y, &u, &v, 4, 4);
        assert!(f.is_valid());
        let mut out = Vec::new();
        i420_to_yuyv(&f, 4, 4, Transform::default(), &mut out);
        assert_eq!(out.len(), 32);
        assert!(out.chunks(4).all(|c| c == [235, 128, 235, 128]));
    }

    #[test]
    fn white_frame_to_rgba_scaled_and_mirrored() {
        let (y, u, v) = (vec![235u8; 16], vec![128u8; 4], vec![128u8; 4]);
        let f = frame(&y, &u, &v, 4, 4);
        let t = Transform {
            mirror: true,
            ..Transform::default()
        };
        let mut out = Vec::new();
        i420_to_rgba(&f, 2, 2, t, &mut out);
        assert_eq!(out.len(), 16);
        assert!(out.chunks(4).all(|p| p == [255, 255, 255, 255]));
    }

    #[test]
    fn vertical_flip_swaps_rows() {
        let y: Vec<u8> = (0..16).map(|i| 16 + (i / 4) as u8 * 20).collect(); // row r = 16 + 20r
        let (u, v) = (vec![128u8; 4], vec![128u8; 4]);
        let f = frame(&y, &u, &v, 4, 4);
        let t = Transform {
            flip_v: true,
            ..Transform::default()
        };
        let mut out = Vec::new();
        i420_to_yuyv(&f, 4, 4, t, &mut out);
        assert_eq!(out[0], 76); // first output row = last source row
        assert_eq!(out[24], 16); // last output row = first source row
    }

    #[test]
    fn rotate_90_moves_top_left_to_top_right() {
        // 4x2 source, luma = 16 + 10 * index (row-major).
        let y: Vec<u8> = (0..8).map(|i| 16 + i as u8 * 10).collect();
        let (u, v) = (vec![128u8; 2], vec![128u8; 2]);
        let f = frame(&y, &u, &v, 4, 2);
        let t = Transform {
            rotation: Rotation::R90,
            ..Transform::default()
        };
        let mut out = Vec::new();
        i420_to_yuyv(&f, 2, 4, t, &mut out); // rotated picture is 2 wide x 4 tall
        assert_eq!(out.len(), 16);
        assert_eq!(out[0], 56); // top-left of result = bottom-left of source (row 1, col 0)
        assert_eq!(out[2], 16); // top-right of result = top-left of source
    }

    #[test]
    fn oriented_dimensions_swap_for_quarter_turns() {
        assert_eq!(Rotation::R90.oriented(1920, 1080), (1080, 1920));
        assert_eq!(Rotation::R180.oriented(1920, 1080), (1920, 1080));
    }

    #[test]
    fn undersized_planes_are_rejected() {
        let (y, u, v) = (vec![0u8; 8], vec![0u8; 4], vec![0u8; 4]);
        assert!(!frame(&y, &u, &v, 4, 4).is_valid());
    }

    #[test]
    fn bgr_matches_preview_with_padded_planes_and_transforms() {
        for (width, height) in [(7usize, 5usize), (1281, 3)] {
            let plane = |stride: usize, rows: usize, seed: usize| {
                (0..stride * rows)
                    .map(|i| (i * seed) as u8)
                    .collect::<Vec<_>>()
            };
            let ys = width + 2;
            let us = width.div_ceil(2) + 1;
            let vs = us + 2;
            let y = plane(ys, height, 13);
            let u = plane(us, height.div_ceil(2), 37);
            let v = plane(vs, height.div_ceil(2), 71);
            let f = I420Frame {
                y: &y,
                u: &u,
                v: &v,
                y_stride: ys,
                u_stride: us,
                v_stride: vs,
                width,
                height,
            };
            for (dw, dh) in [(width, height), (width + 2, height + 4), (2, 3)] {
                for rotation in Rotation::ALL {
                    for (mirror, flip_v) in
                        [(false, false), (false, true), (true, false), (true, true)]
                    {
                        let transform = Transform {
                            rotation,
                            mirror,
                            flip_v,
                        };
                        let (mut rgba, mut bgr) = (Vec::new(), Vec::new());
                        i420_to_rgba(&f, dw, dh, transform, &mut rgba);
                        i420_to_bgr24_bottom_up(&f, dw, dh, transform, &mut bgr);
                        for (rgb_row, bgr_row) in rgba
                            .chunks_exact(dw * 4)
                            .zip(bgr.chunks_exact(dw * 3).rev())
                        {
                            for (rgb, bgr) in rgb_row
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .zip(bgr_row.as_chunks::<3>().0.iter())
                            {
                                assert_eq!(*bgr, [rgb[2], rgb[1], rgb[0]]);
                            }
                        }
                        assert_eq!(bgr.len(), dw * dh * 3);
                    }
                }
            }
        }
    }

    #[test]
    fn bgr24_bottom_up_flips_rows_and_swaps_channels() {
        // 2x2 frame: top row dark (Y=16), bottom row white (Y=235)
        let y = vec![16, 16, 235, 235];
        let (u, v) = (vec![128], vec![128]);
        let f = frame(&y, &u, &v, 2, 2);
        let mut out = Vec::new();
        i420_to_bgr24_bottom_up(&f, 2, 2, Transform::default(), &mut out);
        assert_eq!(out.len(), 12);
        // Bottom-up: first 6 bytes in buffer are bottom row (white), last 6 are top row (black)
        assert_eq!(&out[0..6], &[255, 255, 255, 255, 255, 255]);
        assert_eq!(&out[6..12], &[0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn bgr24_bottom_up_to_rgba_flips_and_swaps() {
        // 2x2 bottom-up BGR24: bottom row = blue [255,0,0], top row = red [0,0,255]
        let bgr = vec![255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255];
        let mut rgba = Vec::new();
        bgr24_bottom_up_to_rgba(&bgr, 2, 2, 2, 2, &mut rgba);
        assert_eq!(
            rgba,
            vec![
                255, 0, 0, 255, 255, 0, 0, 255, // top row: red
                0, 0, 255, 255, 0, 0, 255, 255, // bottom row: blue
            ]
        );
    }

    #[test]
    fn parallel_hd_bgr24_matches_rgba() {
        let (w, h) = (1280, 720);
        let y: Vec<u8> = (0..w * h).map(|i| 16 + ((i / w) * 200 / h) as u8).collect();
        let u = vec![100u8; (w / 2) * (h / 2)];
        let v = vec![160u8; (w / 2) * (h / 2)];
        let f = frame(&y, &u, &v, w, h);
        let (mut rgba, mut bgr) = (Vec::new(), Vec::new());
        i420_to_rgba(&f, w, h, Transform::default(), &mut rgba);
        i420_to_bgr24_bottom_up(&f, w, h, Transform::default(), &mut bgr);
        assert_eq!(bgr.len(), w * h * 3);
        for (rgb_row, bgr_row) in rgba.chunks_exact(w * 4).zip(bgr.chunks_exact(w * 3).rev()) {
            for (rgb, bgr) in rgb_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(bgr_row.as_chunks::<3>().0.iter())
            {
                assert_eq!(*bgr, [rgb[2], rgb[1], rgb[0]]);
            }
        }
    }
}
