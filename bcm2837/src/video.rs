//! Pictures for the VideoCore's media components (`mmal.rs`): the raw formats MMAL ports
//! carry, conversion and scaling between them (the ISP), and the interface the video decoder
//! behind `ril.video_decode` implements.
//!
//! The H.264 decoder is in `h264.rs`, behind the `h264` cargo feature. Without it
//! `TestPatternDecoder` stands in: it reads the stream's sequence parameter sets for the picture
//! size and emits one test picture (colour bars with a moving marker) per coded picture, so the
//! whole V4L2 path (`bcm2835-codec`, format negotiation, the source-change event, buffer
//! exchange, end of stream) runs as with the real decoder.

use std::collections::VecDeque;

/// MMAL four-character codes (`MMAL_FOURCC`: first character in the low byte).
pub const fn mmal_fourcc(s: &[u8; 4]) -> u32 { s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24 }

pub const H264: u32 = mmal_fourcc(b"H264");
pub const JPEG: u32 = mmal_fourcc(b"JPEG");
pub const I420: u32 = mmal_fourcc(b"I420");
pub const YV12: u32 = mmal_fourcc(b"YV12");
pub const NV12: u32 = mmal_fourcc(b"NV12");
pub const NV21: u32 = mmal_fourcc(b"NV21");
pub const YUYV: u32 = mmal_fourcc(b"YUYV");
pub const YVYU: u32 = mmal_fourcc(b"YVYU");
pub const UYVY: u32 = mmal_fourcc(b"UYVY");
pub const VYUY: u32 = mmal_fourcc(b"VYUY");
pub const RGB24: u32 = mmal_fourcc(b"RGB3");
pub const BGR24: u32 = mmal_fourcc(b"BGR3");
pub const RGBA: u32 = mmal_fourcc(b"RGBA");
pub const BGRA: u32 = mmal_fourcc(b"BGRA");
pub const RGB16: u32 = mmal_fourcc(b"RGB2");
/// MMAL colour spaces (`es.video.color_space`)
pub const BT601: u32 = mmal_fourcc(b"Y601");

/// The planar and packed YUV formats the ports take, then the RGB ones.
pub const YUV_FORMATS: &[u32] = &[I420, YV12, NV12, NV21, YUYV, YVYU, UYVY, VYUY];
pub const RGB_FORMATS: &[u32] = &[RGB24, BGR24, RGBA, BGRA, RGB16];

/// Bytes of one picture of `enc` with a luma stride of `stride` pixels and `height` rows (the
/// MMAL port's `es.video.width` and `height`); None for a format this model does not handle.
/// 4:2:0 chroma rows are `stride / 2` bytes (planar) or `stride` (NV12/NV21, interleaved) also
/// for an odd stride, which the guest may set: the writers below stay within that.
pub fn frame_size(enc: u32, stride: u32, height: u32) -> Option<u32> {
    let (s, h) = (stride as u64, height as u64);
    let n = match enc {
        I420 | YV12 => s * h + 2 * (s / 2) * h.div_ceil(2),
        NV12 | NV21 => s * h + s * h.div_ceil(2),
        YUYV | YVYU | UYVY | VYUY | RGB16 => s * h * 2,
        RGB24 | BGR24 => s * h * 3,
        RGBA | BGRA => s * h * 4,
        _ => return None,
    };
    u32::try_from(n).ok()
}

/// A picture in the ISP's working form: full-resolution Y, U and V planes (4:4:4, BT.601
/// limited range), `w` x `h`.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

fn rgb_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
    let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
    (y.clamp(0, 255) as u8, u.clamp(0, 255) as u8, v.clamp(0, 255) as u8)
}

fn yuv_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = 298 * (y as i32 - 16);
    let (d, e) = (u as i32 - 128, v as i32 - 128);
    let r = (c + 409 * e + 128) >> 8;
    let g = (c - 100 * d - 208 * e + 128) >> 8;
    let b = (c + 516 * d + 128) >> 8;
    (r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8)
}

impl Image {
    pub fn new(w: u32, h: u32) -> Image {
        let n = w as usize * h as usize;
        Image { w, h, y: vec![16; n], u: vec![128; n], v: vec![128; n] }
    }

    /// From 4:2:0 planes (luma rows of `stride` bytes, chroma of `stride / 2`).
    pub fn from_420(w: u32, h: u32, stride: u32, y: &[u8], u: &[u8], v: &[u8]) -> Image {
        let mut im = Image::new(w, h);
        let cs = (stride / 2) as usize;
        for row in 0..h as usize {
            for col in 0..w as usize {
                let k = row * w as usize + col;
                im.y[k] = y.get(row * stride as usize + col).copied().unwrap_or(16);
                let c = (row / 2) * cs + col / 2;
                im.u[k] = u.get(c).copied().unwrap_or(128);
                im.v[k] = v.get(c).copied().unwrap_or(128);
            }
        }
        im
    }

    /// Read a picture of `enc` laid out as an MMAL port describes it (`stride` pixels per row,
    /// `height` rows per plane), `w` x `h` of it visible.
    pub fn read(enc: u32, stride: u32, height: u32, w: u32, h: u32, src: &[u8]) -> Option<Image> {
        Image::read_rows(enc, stride, height, w, 0, h, src)
    }

    /// Rows `row0..row0 + n` of such a picture (`w` wide), as an image `n` rows tall.
    pub fn read_rows(enc: u32, stride: u32, height: u32, w: u32, row0: u32, n: u32, src: &[u8]) -> Option<Image> {
        frame_size(enc, stride, height)?;
        let (s, ph) = (stride as usize, height as usize);
        let at = |k: usize| src.get(k).copied().unwrap_or(0);
        let mut im = Image::new(w, n);
        for r in 0..n as usize {
            let row = row0 as usize + r;
            for col in 0..w as usize {
                let k = r * w as usize + col;
                let (y, u, v) = match enc {
                    I420 | YV12 | NV12 | NV21 => {
                        let y = at(row * s + col);
                        let cbase = s * ph;
                        let (cr, cc) = (row / 2, col / 2);
                        let (u, v) = match enc {
                            I420 => (at(cbase + cr * (s / 2) + cc), at(cbase + (s / 2) * ph.div_ceil(2) + cr * (s / 2) + cc)),
                            YV12 => (at(cbase + (s / 2) * ph.div_ceil(2) + cr * (s / 2) + cc), at(cbase + cr * (s / 2) + cc)),
                            NV12 => (at(cbase + cr * s + 2 * cc), at(cbase + cr * s + 2 * cc + 1)),
                            _ => (at(cbase + cr * s + 2 * cc + 1), at(cbase + cr * s + 2 * cc)),
                        };
                        (y, u, v)
                    }
                    YUYV | YVYU | UYVY | VYUY => {
                        let p = row * s * 2 + (col & !1) * 2;
                        let q = [at(p), at(p + 1), at(p + 2), at(p + 3)];
                        let (y0, y1, u, v) = match enc {
                            YUYV => (q[0], q[2], q[1], q[3]),
                            YVYU => (q[0], q[2], q[3], q[1]),
                            UYVY => (q[1], q[3], q[0], q[2]),
                            _ => (q[1], q[3], q[2], q[0]),
                        };
                        (if col & 1 == 0 { y0 } else { y1 }, u, v)
                    }
                    RGB16 => {
                        let p = (row * s + col) * 2;
                        let px = u16::from_le_bytes([at(p), at(p + 1)]);
                        let (r, g, b) = ((px >> 11) as u8, (px >> 5 & 63) as u8, (px & 31) as u8);
                        rgb_to_yuv(r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2)
                    }
                    _ => {
                        let bpp = if matches!(enc, RGB24 | BGR24) { 3 } else { 4 };
                        let p = (row * s + col) * bpp;
                        let (a, b, c) = (at(p), at(p + 1), at(p + 2));
                        if matches!(enc, RGB24 | RGBA) { rgb_to_yuv(a, b, c) } else { rgb_to_yuv(c, b, a) }
                    }
                };
                im.y[k] = y;
                im.u[k] = u;
                im.v[k] = v;
            }
        }
        Some(im)
    }

    /// Scale to `w` x `h` (bilinear on luma and chroma).
    pub fn scale(&self, w: u32, h: u32) -> Image {
        if (w, h) == (self.w, self.h) { return self.clone(); }
        let mut out = Image::new(w, h);
        if self.w == 0 || self.h == 0 { return out; }
        let sample = |plane: &[u8], fx: u32, fy: u32| -> u8 {
            // 16.16 fixed point source position of the destination pixel's centre
            let (x0, y0) = ((fx >> 16) as usize, (fy >> 16) as usize);
            let (x1, y1) = ((x0 + 1).min(self.w as usize - 1), (y0 + 1).min(self.h as usize - 1));
            let (ax, ay) = (fx & 0xffff, fy & 0xffff);
            let p = |x: usize, y: usize| plane[y * self.w as usize + x] as u32;
            let top = p(x0, y0) * (0x10000 - ax) + p(x1, y0) * ax;
            let bot = p(x0, y1) * (0x10000 - ax) + p(x1, y1) * ax;
            (((top >> 16) * (0x10000 - ay) + (bot >> 16) * ay + 0x8000) >> 16) as u8
        };
        let step = |src: u32, dst: u32| ((src as u64) << 16) / dst as u64;
        let (sx, sy) = (step(self.w, w), step(self.h, h));
        for row in 0..h {
            let fy = ((row as u64 * sy + sy / 2).saturating_sub(0x8000) as u32).min((self.h - 1) << 16);
            for col in 0..w {
                let fx = ((col as u64 * sx + sx / 2).saturating_sub(0x8000) as u32).min((self.w - 1) << 16);
                let k = (row * w + col) as usize;
                out.y[k] = sample(&self.y, fx, fy);
                out.u[k] = sample(&self.u, fx, fy);
                out.v[k] = sample(&self.v, fx, fy);
            }
        }
        out
    }

    /// Write as `enc` with `stride` pixels per row and `height` rows per plane; returns the
    /// bytes used (the format's frame size), None if the format is not handled or `dst` is
    /// too small. Rows and columns beyond the picture are left as they were.
    pub fn write(&self, enc: u32, stride: u32, height: u32, dst: &mut [u8]) -> Option<u32> {
        self.write_rows(enc, stride, height, self.h, 0, dst)
    }

    /// Write as rows `row0..row0 + self.h` (`row0` even) of a picture `total` rows tall, laid
    /// out as [`Image::write`] does: written band by band, the same bytes as the whole picture.
    pub fn write_rows(&self, enc: u32, stride: u32, height: u32, total: u32, row0: u32, dst: &mut [u8]) -> Option<u32> {
        let size = frame_size(enc, stride, height)?;
        if (dst.len() as u64) < size as u64 || stride < self.w || height < total || row0 % 2 != 0 || row0 as u64 + self.h as u64 > total as u64 { return None; }
        let (s, ph, w, h) = (stride as usize, height as usize, self.w as usize, self.h as usize);
        let r0 = row0 as usize;
        let px = |row: usize, col: usize| { let k = row * w + col; (self.y[k], self.u[k], self.v[k]) };
        // chroma of a 2x2 block (or 2x1 pair), averaged
        let avg = |row: usize, col: usize, rows: usize| -> (u8, u8) {
            let (mut u, mut v, mut n) = (0u32, 0u32, 0u32);
            for r in row..(row + rows).min(h) {
                for c in col..(col + 2).min(w) { let (_, a, b) = px(r, c); u += a as u32; v += b as u32; n += 1; }
            }
            (((u + n / 2) / n) as u8, ((v + n / 2) / n) as u8)
        };
        match enc {
            I420 | YV12 | NV12 | NV21 => {
                for row in 0..h { for col in 0..w { dst[(r0 + row) * s + col] = px(row, col).0; } }
                let cbase = s * ph;
                let cplane = (s / 2) * ph.div_ceil(2);
                // with an odd stride a chroma row has room for `s / 2` samples, one fewer than
                // a picture as wide as the stride has: that last column is dropped
                for cr in r0 / 2..(r0 + h).div_ceil(2) {
                    for cc in 0..w.div_ceil(2).min(s / 2) {
                        let (u, v) = avg(cr * 2 - r0, cc * 2, 2);
                        match enc {
                            I420 => { dst[cbase + cr * (s / 2) + cc] = u; dst[cbase + cplane + cr * (s / 2) + cc] = v; }
                            YV12 => { dst[cbase + cr * (s / 2) + cc] = v; dst[cbase + cplane + cr * (s / 2) + cc] = u; }
                            NV12 => { dst[cbase + cr * s + 2 * cc] = u; dst[cbase + cr * s + 2 * cc + 1] = v; }
                            _ => { dst[cbase + cr * s + 2 * cc] = v; dst[cbase + cr * s + 2 * cc + 1] = u; }
                        }
                    }
                }
            }
            YUYV | YVYU | UYVY | VYUY => {
                for row in 0..h {
                    for col in (0..w).step_by(2) {
                        let (u, v) = avg(row, col, 1);
                        let y0 = px(row, col).0;
                        let y1 = if col + 1 < w { px(row, col + 1).0 } else { y0 };
                        let q = match enc { YUYV => [y0, u, y1, v], YVYU => [y0, v, y1, u], UYVY => [u, y0, v, y1], _ => [v, y0, u, y1] };
                        let p = (r0 + row) * s * 2 + col * 2;
                        let n = if col + 1 < w { 4 } else { 4.min(dst.len() - p) };
                        dst[p..p + n].copy_from_slice(&q[..n]);
                    }
                }
            }
            _ => {
                let bpp = match enc { RGB16 => 2, RGB24 | BGR24 => 3, _ => 4 };
                for row in 0..h {
                    for col in 0..w {
                        let (y, u, v) = px(row, col);
                        let (r, g, b) = yuv_to_rgb(y, u, v);
                        let p = ((r0 + row) * s + col) * bpp;
                        match enc {
                            RGB16 => dst[p..p + 2].copy_from_slice(&((r as u16 >> 3) << 11 | (g as u16 >> 2) << 5 | b as u16 >> 3).to_le_bytes()),
                            RGB24 => dst[p..p + 3].copy_from_slice(&[r, g, b]),
                            BGR24 => dst[p..p + 3].copy_from_slice(&[b, g, r]),
                            RGBA => dst[p..p + 4].copy_from_slice(&[r, g, b, 255]),
                            _ => dst[p..p + 4].copy_from_slice(&[b, g, r, 255]),
                        }
                    }
                }
            }
        }
        Some(size)
    }
}

/// Where a picture is in a buffer, as an MMAL port describes it: its format, `stride` pixels
/// per row, `height` rows per plane, `w` x `h` of it visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub enc: u32,
    pub stride: u32,
    pub height: u32,
    pub w: u32,
    pub h: u32,
}

/// Convert and scale the picture `si` in `src` to `so` in `dst`: the bytes reading the whole
/// picture, [`Image::scale`] and [`Image::write`] give, made a band of output rows at a time as
/// the ISP works through its tiles. Besides the two buffers it holds two source rows and one
/// band, whatever the sizes (a whole 16384x16384 picture in the working form is 805 MB).
/// Returns the bytes used (the output's frame size), None if a format is not handled or `dst`
/// is too small.
pub fn convert(si: Layout, src: &[u8], so: Layout, dst: &mut [u8]) -> Option<u32> {
    const BAND: u32 = 16;
    frame_size(si.enc, si.stride, si.height)?;
    let size = frame_size(so.enc, so.stride, so.height)?;
    if (dst.len() as u64) < size as u64 || so.stride < so.w || so.height < so.h { return None; }
    let (iw, ih, ow, oh) = (si.w, si.h, so.w, so.h);
    // 16.16 fixed point, as `Image::scale`
    let step = |src: u32, dst: u32| ((src as u64) << 16) / dst.max(1) as u64;
    let (sx, sy) = (step(iw, ow), step(ih, oh));
    let mut rows: Vec<(u32, Image)> = Vec::new();
    let mut row0 = 0;
    while row0 < oh {
        let n = BAND.min(oh - row0);
        let mut band = Image::new(ow, n);
        if iw > 0 && ih > 0 {
            for r in 0..n {
                let fy = (((row0 + r) as u64 * sy + sy / 2).saturating_sub(0x8000) as u32).min((ih - 1) << 16);
                let (y0, y1) = (fy >> 16, ((fy >> 16) + 1).min(ih - 1));
                rows.retain(|e| e.0 == y0 || e.0 == y1);
                for y in [y0, y1] {
                    if !rows.iter().any(|e| e.0 == y) { rows.push((y, Image::read_rows(si.enc, si.stride, si.height, iw, y, 1, src)?)); }
                }
                let row = |y: u32| &rows.iter().find(|e| e.0 == y).unwrap().1;
                let (a, b) = (row(y0), row(y1));
                let ay = fy & 0xffff;
                for col in 0..ow {
                    let fx = ((col as u64 * sx + sx / 2).saturating_sub(0x8000) as u32).min((iw - 1) << 16);
                    let (x0, ax) = ((fx >> 16) as usize, fx & 0xffff);
                    let x1 = (x0 + 1).min(iw as usize - 1);
                    let sample = |pa: &[u8], pb: &[u8]| -> u8 {
                        let top = pa[x0] as u32 * (0x10000 - ax) + pa[x1] as u32 * ax;
                        let bot = pb[x0] as u32 * (0x10000 - ax) + pb[x1] as u32 * ax;
                        (((top >> 16) * (0x10000 - ay) + (bot >> 16) * ay + 0x8000) >> 16) as u8
                    };
                    let k = (r * ow + col) as usize;
                    band.y[k] = sample(&a.y, &b.y);
                    band.u[k] = sample(&a.u, &b.u);
                    band.v[k] = sample(&a.v, &b.v);
                }
            }
        }
        band.write_rows(so.enc, so.stride, so.height, oh, row0, dst)?;
        row0 += n;
    }
    Some(size)
}

/// One decoded picture, as a decoder hands it out: 8-bit 4:2:0, luma `width` x `height` (the
/// coded size, multiples of 16 for H.264) with rows of `width` bytes, chroma planes half that
/// in each direction; `visible` is the part to show (the stream's cropping).
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub visible: (u32, u32),
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// the presentation time of the input buffer the picture came from (µs, as MMAL carries
    /// it), None if that buffer had none
    pub pts: Option<i64>,
    /// an IDR or other random-access point
    pub keyframe: bool,
}

impl Picture {
    /// Write the visible part as `enc` (`stride` pixels per row, `height` rows per plane):
    /// the 4:2:0 formats copied plane by plane, the others through `Image`. Returns the bytes
    /// used, None if the format is not handled or the buffer is too small.
    pub fn write(&self, enc: u32, stride: u32, height: u32, dst: &mut [u8]) -> Option<u32> {
        let (vw, vh) = (self.visible.0.min(self.width) as usize, self.visible.1.min(self.height) as usize);
        let (w, s, ph) = (self.width as usize, stride as usize, height as usize);
        let size = frame_size(enc, stride, height)?;
        if (dst.len() as u64) < size as u64 || s < vw || ph < vh { return None; }
        // chroma columns: what fits a chroma row at an odd stride (the guest's choice) and what
        // the picture's own rows hold
        let (cw, ch) = (vw.div_ceil(2).min(s / 2).min(w / 2), vh.div_ceil(2));
        let cplane = (s / 2) * ph.div_ceil(2);
        match enc {
            I420 | YV12 => {
                for r in 0..vh { dst[r * s..r * s + vw].copy_from_slice(&self.y[r * w..r * w + vw]); }
                let (first, second) = if enc == I420 { (&self.u, &self.v) } else { (&self.v, &self.u) };
                for r in 0..ch {
                    let o = s * ph + r * (s / 2);
                    dst[o..o + cw].copy_from_slice(&first[r * (w / 2)..r * (w / 2) + cw]);
                    dst[o + cplane..o + cplane + cw].copy_from_slice(&second[r * (w / 2)..r * (w / 2) + cw]);
                }
            }
            NV12 | NV21 => {
                for r in 0..vh { dst[r * s..r * s + vw].copy_from_slice(&self.y[r * w..r * w + vw]); }
                let (a, b) = if enc == NV12 { (&self.u, &self.v) } else { (&self.v, &self.u) };
                for r in 0..ch {
                    for c in 0..cw {
                        let o = s * ph + r * s + 2 * c;
                        dst[o] = a[r * (w / 2) + c];
                        dst[o + 1] = b[r * (w / 2) + c];
                    }
                }
            }
            _ => {
                let im = Image::from_420(vw as u32, vh as u32, self.width, &self.y, &self.u, &self.v);
                return im.write(enc, stride, height, dst);
            }
        }
        Some(size)
    }
}

/// A video decoder behind `ril.video_decode`. The VideoCore model feeds it the elementary
/// stream exactly as the guest queues it on the decoder's input port (Annex B byte stream for
/// H.264; a buffer may hold part of an access unit, one, or several) and collects pictures in
/// display order. It runs on the emulator's thread when the guest queues a buffer, natively and
/// in the browser build, so it must be plain Rust without host dependencies.
pub trait VideoDecoder: Send {
    /// The MMAL encoding the decoder takes (`H264`).
    fn encoding(&self) -> u32;
    /// More of the stream; `pts` belongs to the first picture that starts in `data`.
    fn push(&mut self, data: &[u8], pts: Option<i64>);
    /// End of stream: decode whatever is still buffered and release every picture held for
    /// reordering.
    fn flush(&mut self);
    /// The next picture in display order, if one is ready.
    fn pop(&mut self) -> Option<Picture>;
    /// Forget the stream (the port was flushed or disabled): the next data starts afresh and
    /// must begin with parameter sets.
    fn reset(&mut self);
    /// The format of the pictures to come, once the stream's parameter sets say it: coded width
    /// and height, and the visible size. The firmware announces a new format when it starts on
    /// a picture, before that picture is out (a decoder that holds pictures for reordering
    /// would otherwise announce it late); None if not known (the first picture announces it).
    fn format(&self) -> Option<(u32, u32, (u32, u32))> { None }
    /// Stream is queued that the decoder has not decoded yet, because [`READY_MAX`] pictures
    /// wait to be popped: the caller holds back further input until `pop` has taken some.
    fn busy(&self) -> bool { false }
}

/// The most decoded pictures a decoder keeps ready to `pop`; it decodes more of the queued
/// stream as they are taken (`push` and `flush` decode only that far). The firmware decodes
/// into the guest's output buffers and stops, input buffers and all, while it has none, so the
/// pictures waiting for a buffer stay few however many a guest packs into one input buffer
/// (a few bytes of skipped pictures each). Pictures the reorder buffer releases beyond it (one
/// NAL unit or the end of stream can release several) wait in the decoder, which decodes nothing
/// more until `pop` takes them; with the reorder buffer (at most 16 pictures) this bounds a
/// decoder's host memory.
pub const READY_MAX: usize = 4;

/// The decoders this build has, by input encoding: H.264 with the `h264` feature (`h264.rs`),
/// otherwise the stand-in.
pub fn decoder_for(encoding: u32) -> Option<Box<dyn VideoDecoder>> {
    match encoding {
        #[cfg(feature = "h264")]
        H264 => Some(Box::new(crate::h264::H264Decoder::default())),
        #[cfg(not(feature = "h264"))]
        H264 => Some(Box::new(TestPatternDecoder::default())),
        _ => None,
    }
}

/// Reads an H.264 RBSP bit by bit (emulation-prevention bytes already removed), Exp-Golomb.
pub struct Bits<'a> { d: &'a [u8], p: usize }

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Self { Bits { d, p: 0 } }
    pub fn bit(&mut self) -> Option<u32> {
        let b = *self.d.get(self.p / 8)? >> (7 - self.p % 8) & 1;
        self.p += 1;
        Some(b as u32)
    }
    pub fn bits(&mut self, n: u32) -> Option<u32> { let mut v = 0; for _ in 0..n { v = v << 1 | self.bit()?; } Some(v) }
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 { zeros += 1; if zeros > 31 { return None; } }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }
    pub fn se(&mut self) -> Option<i32> { let k = self.ue()?; Some(if k & 1 == 1 { (k / 2 + 1) as i32 } else { -((k / 2) as i32) }) }
}

/// The NAL unit's payload without emulation-prevention bytes (00 00 03 -> 00 00).
pub fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 { zeros = 0; continue; }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// What a sequence parameter set says about the picture size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpsSize {
    /// coded size in macroblocks x 16 (frame height: both fields with `frame_mbs_only_flag` 0)
    pub width: u32,
    pub height: u32,
    /// after the frame cropping rectangle
    pub visible: (u32, u32),
}

/// The picture size from an SPS NAL unit's RBSP (after the one-byte NAL header).
pub fn parse_sps(rbsp: &[u8]) -> Option<SpsSize> {
    let mut b = Bits::new(rbsp);
    let profile = b.bits(8)?;
    b.bits(16)?; // constraint flags, level
    b.ue()?; // seq_parameter_set_id
    let mut chroma_format = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        chroma_format = b.ue()?;
        if chroma_format == 3 { b.bit()?; }
        b.ue()?; b.ue()?; // bit depths
        b.bit()?; // qpprime_y_zero_transform_bypass_flag
        if b.bit()? == 1 {
            for k in 0..if chroma_format == 3 { 12 } else { 8 } {
                if b.bit()? == 1 {
                    let n = if k < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..n {
                        if next != 0 { next = (last + b.se()? + 256) % 256; }
                        if next != 0 { last = next; }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => { b.ue()?; }
        1 => { b.bit()?; b.se()?; b.se()?; for _ in 0..b.ue()? { b.se()?; } }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.bit()?;
    let w_mbs = b.ue()? + 1;
    let h_map = b.ue()? + 1;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 { b.bit()?; }
    b.bit()?; // direct_8x8_inference_flag
    let (width, height) = (w_mbs * 16, h_map * 16 * (2 - frame_mbs_only));
    let mut visible = (width, height);
    if b.bit()? == 1 {
        let (l, r, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        let (cx, cy) = match chroma_format { 0 => (1, 2 - frame_mbs_only), 1 => (2, 2 * (2 - frame_mbs_only)), 2 => (2, 2 - frame_mbs_only), _ => (1, 2 - frame_mbs_only) };
        visible = (width.saturating_sub(cx * (l + r)), height.saturating_sub(cy * (t + bo)));
    }
    if width > 8192 || height > 8192 || visible.0 == 0 || visible.1 == 0 { return None; }
    Some(SpsSize { width, height, visible })
}

/// The byte stream a decoder has been given and not yet handed on, split at its start codes
/// (Annex B). Units are handed on from the front; the bytes before them are dropped only now
/// and then (once they are half the buffer), and the search for start codes goes on where it
/// stopped, so a large buffer of many small units costs time in proportion to its size, not
/// to its size times the units in it.
#[derive(Default)]
pub struct NalQueue {
    buf: Vec<u8>,
    /// the stream offset of `buf[0]`
    base: u64,
    /// the bytes before `head` are handed on
    head: usize,
    /// where the search for the next start code continues, and the start codes found (indices
    /// into `buf`, all at or after `head`)
    scanned: usize,
    starts: VecDeque<usize>,
    /// bytes searched and moved, and start codes moved (for the tests: linear in the stream)
    pub(crate) work: u64,
}

impl NalQueue {
    pub fn push(&mut self, data: &[u8]) { self.buf.extend_from_slice(data); }

    /// The stream offset just past the last byte pushed.
    pub fn end(&self) -> u64 { self.base + self.buf.len() as u64 }

    /// Bytes not yet handed on.
    pub fn pending(&self) -> usize { self.buf.len() - self.head }

    /// Whether a start code is waiting (the first unit not handed on starts there).
    pub fn has_start(&self) -> bool { !self.starts.is_empty() }

    /// Find the start codes in the bytes pushed since the last call; drop what comes before
    /// the first; the number of complete units (the last one is complete only with `all`, at
    /// the end of the stream).
    pub fn scan(&mut self, all: bool) -> usize {
        let mut k = self.scanned;
        self.work += (self.buf.len().saturating_sub(k)) as u64;
        while k + 3 <= self.buf.len() {
            if self.buf[k + 2] > 1 { k += 3; continue; }
            if self.buf[k] == 0 && self.buf[k + 1] == 0 && self.buf[k + 2] == 1 { self.starts.push_back(k); k += 3; } else { k += 1; }
        }
        self.scanned = k;
        if let Some(&s) = self.starts.front() { self.head = s; }
        let n = self.starts.len();
        if all { n } else { n.saturating_sub(1) }
    }

    /// The first unit not handed on, with its start code (without the zeros a 4-byte start
    /// code or trailing_zero_8bits leave after it), and the stream offset of its header byte.
    /// Only for a complete unit ([`NalQueue::scan`] counts them).
    pub fn unit(&self) -> (&[u8], u64) {
        let begin = self.starts[0];
        let mut end = self.starts.get(1).copied().unwrap_or(self.buf.len());
        while end > begin + 3 && self.buf[end - 1] == 0 { end -= 1; }
        (&self.buf[begin..end], self.base + begin as u64 + 3)
    }

    /// The first unit is handed on.
    pub fn advance(&mut self) {
        self.starts.pop_front();
        self.head = self.starts.front().copied().unwrap_or(self.buf.len());
        self.scanned = self.scanned.max(self.head);
    }

    /// Drop all but the last `keep` bytes not handed on, and the start codes found.
    pub fn skip(&mut self, keep: usize) {
        self.head = self.buf.len() - keep.min(self.pending());
        self.starts.clear();
        self.scanned = self.scanned.max(self.head);
    }

    /// Drop everything; the stream offset goes on.
    pub fn clear(&mut self) { self.skip(0); self.compact(); }

    /// Free the bytes handed on once they are half the buffer (each byte moves at most once
    /// for every byte handed on before it).
    pub fn compact(&mut self) {
        if self.head == 0 || self.head * 2 < self.buf.len() { return; }
        let h = self.head;
        self.work += (self.buf.len() - h + self.starts.len()) as u64;
        self.buf.drain(..h);
        self.base += h as u64;
        self.head = 0;
        self.scanned -= h;
        for s in self.starts.iter_mut() { *s -= h; }
    }
}

/// The stand-in for the H.264 decoder: finds the NAL units in the stream, takes the picture
/// size from the sequence parameter set and turns every coded picture (a slice with
/// `first_mb_in_slice` 0) into a test picture: colour bars, and a white square that moves one
/// step per picture. It decodes nothing.
#[derive(Default)]
pub struct TestPatternDecoder {
    q: NalQueue,
    pending_pts: Option<i64>,
    sps: Option<SpsSize>,
    out: VecDeque<Picture>,
    count: u32,
    /// complete NAL units wait in `buf` ([`READY_MAX`] pictures were ready); the end of stream
    /// seen, to finish once they are decoded
    backlog: bool,
    eos: bool,
}

impl TestPatternDecoder {
    /// Handle complete NAL units while fewer than [`READY_MAX`] pictures are ready; with
    /// `all`, the last one too (end of stream).
    fn scan(&mut self, all: bool) {
        let complete = self.q.scan(all);
        let mut done = 0;
        while done < complete && self.out.len() < READY_MAX {
            let nal = self.q.unit().0[3..].to_vec();
            self.nal(&nal);
            self.q.advance();
            done += 1;
        }
        self.backlog = done < complete;
        self.q.compact();
    }

    /// Decode what the ready pictures leave room for; finish the end of stream once all is.
    fn pump(&mut self) {
        self.scan(self.eos);
        if self.eos && !self.backlog { self.q.clear(); self.eos = false; }
    }

    fn nal(&mut self, nal: &[u8]) {
        let Some(&hdr) = nal.first() else { return };
        let rbsp = unescape(&nal[1..]);
        match hdr & 0x1f {
            7 => if let Some(s) = parse_sps(&rbsp) { self.sps = Some(s); },
            t @ (1 | 5) => {
                if Bits::new(&rbsp).ue() != Some(0) { return; }
                let Some(s) = self.sps else { return };
                let pts = self.pending_pts.take();
                self.out.push_back(self.picture(s, pts, t == 5));
                self.count += 1;
            }
            _ => {}
        }
    }

    fn picture(&self, s: SpsSize, pts: Option<i64>, keyframe: bool) -> Picture {
        // 75% colour bars: white, yellow, cyan, green, magenta, red, blue, black (Y, U, V)
        const BARS: [(u8, u8, u8); 8] = [(180, 128, 128), (162, 44, 142), (131, 156, 44), (112, 72, 58), (84, 184, 198), (65, 100, 212), (35, 212, 114), (16, 128, 128)];
        let (w, h) = (s.width as usize, s.height as usize);
        let (vw, vh) = (s.visible.0 as usize, s.visible.1 as usize);
        let mut y = vec![16u8; w * h];
        let mut u = vec![128u8; (w / 2) * h.div_ceil(2)];
        let mut v = u.clone();
        let side = (vh / 4).max(2) & !1;
        let travel = vw.saturating_sub(side).max(1);
        let mx = (self.count as usize * 8) % travel & !1;
        let my = vh.saturating_sub(side) / 2 & !1;
        for row in 0..vh {
            for col in 0..vw {
                let (by, bu, bv) = if (mx..mx + side).contains(&col) && (my..my + side).contains(&row) { (235, 128, 128) } else { BARS[col * 8 / vw] };
                y[row * w + col] = by;
                if row % 2 == 0 && col % 2 == 0 { u[(row / 2) * (w / 2) + col / 2] = bu; v[(row / 2) * (w / 2) + col / 2] = bv; }
            }
        }
        Picture { width: s.width, height: s.height, visible: s.visible, y, u, v, pts, keyframe }
    }
}

impl VideoDecoder for TestPatternDecoder {
    fn encoding(&self) -> u32 { H264 }
    fn push(&mut self, data: &[u8], pts: Option<i64>) {
        if self.pending_pts.is_none() { self.pending_pts = pts; }
        self.q.push(data);
        self.scan(false);
    }
    fn flush(&mut self) { self.eos = true; self.pump(); }
    fn pop(&mut self) -> Option<Picture> {
        if self.out.len() < READY_MAX { self.pump(); }
        self.out.pop_front()
    }
    fn reset(&mut self) { *self = TestPatternDecoder::default(); }
    fn busy(&self) -> bool { self.backlog || self.eos }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Write `v` as `n` bits.
    pub(crate) struct BitWriter { pub out: Vec<u8>, acc: u32, n: u32 }
    impl BitWriter {
        pub fn new() -> Self { BitWriter { out: Vec::new(), acc: 0, n: 0 } }
        pub fn put(&mut self, v: u32, n: u32) { for k in (0..n).rev() { self.acc = self.acc << 1 | (v >> k & 1); self.n += 1; if self.n == 8 { self.out.push(self.acc as u8); self.acc = 0; self.n = 0; } } }
        pub fn ue(&mut self, v: u32) { let x = v + 1; let len = 32 - x.leading_zeros(); self.put(0, len - 1); self.put(x, len); }
        pub fn finish(mut self) -> Vec<u8> { self.put(1, 1); while self.n != 0 { self.put(0, 1); } self.out }
    }

    /// A Baseline SPS for `w` x `h` (cropped from the macroblock grid), and the start of an
    /// IDR slice: what the decoder needs to emit pictures of that size.
    pub(crate) fn stream(w: u32, h: u32, pictures: usize) -> Vec<u8> {
        let mut s = BitWriter::new();
        s.put(66, 8); s.put(0, 8); s.put(30, 8); // profile, constraints, level
        s.ue(0); s.ue(0); s.ue(0); s.ue(0); s.ue(1); s.put(0, 1);
        let (mw, mh) = (w.div_ceil(16), h.div_ceil(16));
        s.ue(mw - 1); s.ue(mh - 1); s.put(1, 1); s.put(1, 1);
        let crop = (mw * 16 - w, mh * 16 - h);
        if crop != (0, 0) { s.put(1, 1); s.ue(0); s.ue(crop.0 / 2); s.ue(0); s.ue(crop.1 / 2); } else { s.put(0, 1); }
        s.put(0, 1); // no VUI
        let mut out = vec![0, 0, 0, 1, 0x67];
        out.extend(s.finish());
        for k in 0..pictures {
            let mut sl = BitWriter::new();
            sl.ue(0); sl.ue(if k == 0 { 7 } else { 5 }); sl.ue(0);
            out.extend_from_slice(&[0, 0, 0, 1, if k == 0 { 0x65 } else { 0x41 }]);
            out.extend(sl.finish());
        }
        out
    }

    #[test]
    fn sps_size_and_cropping() {
        let st = stream(320, 240, 0);
        let s = parse_sps(&unescape(&st[5..])).unwrap();
        assert_eq!((s.width, s.height, s.visible), (320, 240, (320, 240)));
        let st = stream(1920, 1080, 0);
        let s = parse_sps(&unescape(&st[5..])).unwrap();
        assert_eq!((s.width, s.height, s.visible), (1920, 1088, (1920, 1080)));
    }

    /// `convert`, band by band, gives the bytes of reading the whole picture, scaling it and
    /// writing it, for every pair of formats, up- and downscaling, odd sizes and strides.
    #[test]
    fn convert_matches_the_whole_picture_path() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u32| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed % n as u64) as u32 };
        let fmts: Vec<u32> = YUV_FORMATS.iter().chain(RGB_FORMATS).copied().collect();
        for case in 0..400 {
            let (ie, oe) = (fmts[rnd(fmts.len() as u32) as usize], fmts[rnd(fmts.len() as u32) as usize]);
            let (iw, ih) = (1 + rnd(70), 1 + rnd(70));
            let (ow, oh) = (1 + rnd(70), 1 + rnd(70));
            let si = Layout { enc: ie, stride: iw + rnd(3), height: ih + rnd(3), w: iw, h: ih };
            let so = Layout { enc: oe, stride: ow + rnd(3), height: oh + rnd(3), w: ow, h: oh };
            let src: Vec<u8> = (0..frame_size(ie, si.stride, si.height).unwrap()).map(|_| rnd(256) as u8).collect();
            let size = frame_size(oe, so.stride, so.height).unwrap() as usize;
            let (mut want, mut got) = (vec![0x5a; size], vec![0x5a; size]);
            let whole = Image::read(ie, si.stride, si.height, iw, ih, &src).unwrap().scale(ow, oh).write(oe, so.stride, so.height, &mut want);
            assert_eq!(convert(si, &src, so, &mut got), whole, "case {case}");
            assert!(want == got, "case {case}: {si:?} -> {so:?}");
        }
    }

    #[test]
    fn test_decoder_one_picture_per_coded_picture() {
        let mut d = TestPatternDecoder::default();
        let st = stream(176, 144, 3);
        // in odd pieces, as a guest may queue them
        for (k, c) in st.chunks(7).enumerate() { d.push(c, Some(k as i64 * 1000)); }
        let mut n = 0;
        while let Some(p) = d.pop() { assert_eq!((p.width, p.height), (176, 144)); n += 1; }
        assert_eq!(n, 2, "the last slice waits for the next start code");
        d.flush();
        let p = d.pop().unwrap();
        assert!(!p.keyframe);
        assert!(d.pop().is_none());
        // colour bars: the left edge is white-ish, the right edge black
        assert_eq!(p.y[10 * 176 + 1], 180);
        assert_eq!(p.y[10 * 176 + 175], 16);
    }

    /// One input buffer of many tiny pictures (the guest sets the buffer size), taken a few
    /// pictures at a time as output buffers come: the work stays linear in the buffer. Handing
    /// on a unit used to move the rest of the buffer and search it again from the start,
    /// about 10^9 byte steps here (minutes in a debug build).
    #[test]
    fn test_decoder_large_buffer_of_tiny_pictures_is_linear() {
        let st = stream(16, 16, 40_000);
        let mut d = TestPatternDecoder::default();
        d.push(&st, Some(7));
        let mut n = 0;
        while let Some(p) = d.pop() { assert_eq!(p.pts, if n == 0 { Some(7) } else { None }); n += 1; }
        assert!(d.out.is_empty() && !d.busy());
        assert_eq!(n, 39_999, "the last slice waits for the next start code");
        d.flush();
        assert!(d.pop().is_some() && d.pop().is_none());
        assert!(d.q.work <= 3 * st.len() as u64, "{} steps for {} bytes", d.q.work, st.len());
        // and in pieces: the same pictures
        let mut e = TestPatternDecoder::default();
        let mut m = 0;
        for c in st.chunks(4093) { e.push(c, None); while e.pop().is_some() { m += 1; } }
        e.flush();
        while e.pop().is_some() { m += 1; }
        assert_eq!(m, 40_000);
        assert!(e.q.work <= 3 * st.len() as u64);
    }

    /// The start-code search and what is handed on, against a plain search of the whole
    /// stream: random bytes rich in zeros and ones, in random pieces, units taken a few at a
    /// time with the buffer compacted in between.
    #[test]
    fn nal_queue_matches_a_plain_search() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        for _ in 0..200 {
            let len = rnd(3000) as usize;
            let st: Vec<u8> = (0..len).map(|_| match rnd(6) { 0..=2 => 0, 3 => 1, _ => rnd(256) as u8 }).collect();
            let starts: Vec<usize> = (0..len.saturating_sub(2)).filter(|&k| st[k..k + 3] == [0, 0, 1]).collect();
            let want: Vec<(Vec<u8>, u64)> = starts.iter().enumerate().map(|(i, &b)| {
                let mut e = starts.get(i + 1).copied().unwrap_or(len);
                while e > b + 3 && st[e - 1] == 0 { e -= 1; }
                (st[b..e].to_vec(), b as u64 + 3)
            }).collect();
            let mut q = NalQueue::default();
            let mut got = Vec::new();
            let mut at = 0;
            while at < len {
                let n = (1 + rnd(200) as usize).min(len - at);
                q.push(&st[at..at + n]);
                at += n;
                let complete = q.scan(false);
                for _ in 0..complete.min(rnd(4) as usize) { let (u, o) = q.unit(); got.push((u.to_vec(), o)); q.advance(); }
                q.compact();
                assert_eq!(q.end(), at as u64);
            }
            for _ in 0..q.scan(true) { let (u, o) = q.unit(); got.push((u.to_vec(), o)); q.advance(); }
            assert_eq!(got, want);
            assert_eq!(q.pending(), 0);
        }
    }

    /// Odd strides (the guest sets the ISP's and the decoder's output strides) must stay
    /// inside the frame.
    #[test]
    fn odd_strides_stay_in_the_frame() {
        for (w, h) in [(5, 2), (5, 4), (7, 3), (1, 1)] {
            for &f in YUV_FORMATS.iter().chain(RGB_FORMATS) {
                let size = frame_size(f, w, h).unwrap() as usize;
                let mut buf = vec![0u8; size];
                assert_eq!(Image::new(w, h).write(f, w, h, &mut buf), Some(size as u32), "{f:08x} {w}x{h}");
            }
            let pic = Picture { width: w, height: h, visible: (w, h), y: vec![16; (w * h) as usize], u: vec![128; ((w / 2) * h.div_ceil(2)) as usize],
                                v: vec![128; ((w / 2) * h.div_ceil(2)) as usize], pts: None, keyframe: false };
            for f in [I420, YV12, NV12, NV21, RGB24] {
                let size = frame_size(f, w, h).unwrap() as usize;
                assert_eq!(pic.write(f, w, h, &mut vec![0u8; size]), Some(size as u32), "{f:08x} {w}x{h}");
            }
        }
    }

    /// A monochrome SPS cropped to one visible row: a picture, no underflow.
    #[test]
    fn test_decoder_tiny_visible_size() {
        let s = SpsSize { width: 16, height: 16, visible: (16, 1) };
        let p = TestPatternDecoder::default().picture(s, None, true);
        assert_eq!(p.visible, (16, 1));
    }

    #[test]
    fn conversions_round_trip() {
        let mut im = Image::new(8, 4);
        for (k, y) in im.y.iter_mut().enumerate() { *y = 16 + k as u8 * 5; }
        for f in YUV_FORMATS {
            let size = frame_size(*f, 16, 4).unwrap() as usize;
            let mut buf = vec![0u8; size];
            assert_eq!(im.write(*f, 16, 4, &mut buf), Some(size as u32));
            let back = Image::read(*f, 16, 4, 8, 4, &buf).unwrap();
            assert_eq!(back.y, im.y, "{f:08x}");
            assert_eq!(back.u, im.u);
        }
        // RGB: grey stays grey within rounding
        let mut buf = vec![0u8; frame_size(RGB24, 8, 4).unwrap() as usize];
        im.write(RGB24, 8, 4, &mut buf).unwrap();
        let back = Image::read(RGB24, 8, 4, 8, 4, &buf).unwrap();
        for (a, b) in back.y.iter().zip(&im.y) { assert!((*a as i32 - *b as i32).abs() <= 1); }
        assert_eq!(im.scale(4, 2).y.len(), 8);
    }
}
