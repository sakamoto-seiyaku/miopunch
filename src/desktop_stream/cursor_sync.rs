//! Hardware cursor synchronisation for the desktop stream.
//!
//! The host forwards DXGI pointer shapes over the control stream only when the
//! visibility or the shape bytes change. The viewer rescales shapes
//! proportionally to the video viewport (when host physical resolution differs
//! from the viewport) and turns them into a local `HCURSOR`, never warping the
//! local pointer.
//!
//! Everything except [`WinCursorHandle`] is pure Rust. All peer supplied data
//! is validated with checked 64-bit arithmetic before any allocation sized from
//! it, so a hostile peer cannot cause a panic or an oversized allocation.
use std::fmt;

use serde::{Deserialize, Serialize};

/// Largest accepted cursor width and (logical) height in pixels.
pub const MAX_CURSOR_DIM: u32 = 256;
/// Largest accepted `data` length of one [`CursorShape`] (`256 * 256 * 4`).
pub const MAX_CURSOR_BYTES: usize = 262_144;
/// Largest `data` length the host puts on the control stream: every valid
/// shape. Base64 (342 KiB for 256 KiB) plus the JSON envelope stays below the
/// 384 KiB bounded control record budget, so a 128x128 High-DPI RGBA cursor
/// (64 KiB) and even a 256x256 one travel intact. Only invalid shapes are
/// announced with `clear_shape` so the viewer falls back to its local arrow
/// instead of showing a stale shape.
pub const MAX_CURSOR_WIRE_BYTES: usize = MAX_CURSOR_BYTES;

/// Serde adapter that carries `Vec<u8>` as a base64 string.
mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD
            .decode(text.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// Pixel layout of a [`CursorShape`], matching `DXGI_OUTDUPL_POINTER_SHAPE_TYPE`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShapeKind {
    /// 1 bpp. `height` is `2 * cursor_height`: the top half is the AND mask,
    /// the bottom half the XOR mask. Rows are `pitch` bytes, MSB first.
    Monochrome,
    /// 32 bpp BGRA with straight alpha.
    Color,
    /// 32 bpp BGRA where alpha `0x00` means "replace with this RGB" and any
    /// other value (`0xFF` from drivers) means "XOR this RGB with the screen".
    MaskedColor,
}

/// One pointer shape as captured by the host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorShape {
    #[serde(rename = "format")]
    pub kind: CursorShapeKind,
    pub width: u32,
    /// Stored height. For [`CursorShapeKind::Monochrome`] this is twice the
    /// visible cursor height.
    pub height: u32,
    /// Bytes per stored row.
    pub pitch: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    #[serde(rename = "bytes", with = "base64_bytes")]
    pub data: Vec<u8>,
}

/// Control stream message: visibility and, when it changed, the new shape.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorUpdate {
    pub visible: bool,
    pub shape: Option<CursorShape>,
    /// The host cursor has a shape that cannot be sent; the viewer forgets any
    /// custom shape and uses its local default cursor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_shape: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CursorError {
    /// Zero or above [`MAX_CURSOR_DIM`] in either dimension.
    BadDimensions { width: u32, height: u32 },
    /// A monochrome shape must store an even number of rows.
    OddMonochromeHeight(u32),
    /// `pitch` is smaller than one packed row.
    BadPitch { pitch: u32, minimum: u64 },
    /// `pitch * height` exceeds [`MAX_CURSOR_BYTES`].
    TooLarge { bytes: u64 },
    /// `data.len()` is not exactly `pitch * height`.
    DataLength { expected: u64, actual: usize },
    /// Hotspot lies outside the visible cursor.
    BadHotspot { x: u32, y: u32 },
    /// A Win32 call failed; carries the OS error code.
    Os(i32),
}

impl fmt::Display for CursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadDimensions { width, height } => {
                write!(f, "cursor dimensions {width}x{height} are out of range")
            }
            Self::OddMonochromeHeight(height) => {
                write!(f, "monochrome cursor height {height} is not even")
            }
            Self::BadPitch { pitch, minimum } => {
                write!(f, "cursor pitch {pitch} is below the row size {minimum}")
            }
            Self::TooLarge { bytes } => write!(f, "cursor data of {bytes} bytes is too large"),
            Self::DataLength { expected, actual } => {
                write!(f, "cursor data is {actual} bytes, expected {expected}")
            }
            Self::BadHotspot { x, y } => write!(f, "cursor hotspot ({x}, {y}) is outside"),
            Self::Os(code) => write!(f, "cursor creation failed with OS error {code}"),
        }
    }
}

impl std::error::Error for CursorError {}

impl CursorShape {
    /// Visible cursor height in pixels (half the stored height for monochrome).
    /// Only meaningful after [`CursorShape::validate`] succeeded.
    pub fn logical_height(&self) -> u32 {
        match self.kind {
            CursorShapeKind::Monochrome => self.height / 2,
            _ => self.height,
        }
    }

    /// Validate untrusted peer data: dimensions, pitch, exact data length and
    /// hotspot. Uses 64-bit arithmetic so it cannot overflow or panic.
    pub fn validate(&self) -> Result<(), CursorError> {
        let mono = self.kind == CursorShapeKind::Monochrome;
        let max_height = if mono {
            MAX_CURSOR_DIM * 2
        } else {
            MAX_CURSOR_DIM
        };
        if self.width == 0
            || self.width > MAX_CURSOR_DIM
            || self.height == 0
            || self.height > max_height
        {
            return Err(CursorError::BadDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if mono && self.height % 2 != 0 {
            return Err(CursorError::OddMonochromeHeight(self.height));
        }
        let minimum = if mono {
            u64::from(self.width).div_ceil(8)
        } else {
            u64::from(self.width) * 4
        };
        if u64::from(self.pitch) < minimum {
            return Err(CursorError::BadPitch {
                pitch: self.pitch,
                minimum,
            });
        }
        let bytes = u64::from(self.pitch) * u64::from(self.height);
        if bytes > MAX_CURSOR_BYTES as u64 {
            return Err(CursorError::TooLarge { bytes });
        }
        if self.data.len() as u64 != bytes {
            return Err(CursorError::DataLength {
                expected: bytes,
                actual: self.data.len(),
            });
        }
        if self.hotspot_x >= self.width || self.hotspot_y >= self.logical_height() {
            return Err(CursorError::BadHotspot {
                x: self.hotspot_x,
                y: self.hotspot_y,
            });
        }
        Ok(())
    }

    /// FNV-1a content hash over every field that affects rendering.
    pub fn content_hash(&self) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut hash = OFFSET;
        let mut feed = |bytes: &[u8]| {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(PRIME);
            }
        };
        feed(&[match self.kind {
            CursorShapeKind::Monochrome => 0,
            CursorShapeKind::Color => 1,
            CursorShapeKind::MaskedColor => 2,
        }]);
        for value in [
            self.width,
            self.height,
            self.pitch,
            self.hotspot_x,
            self.hotspot_y,
        ] {
            feed(&value.to_le_bytes());
        }
        feed(&(self.data.len() as u64).to_le_bytes());
        feed(&self.data);
        hash
    }
}

impl CursorUpdate {
    pub fn new(visible: bool, shape: Option<CursorShape>) -> Self {
        Self {
            visible,
            shape,
            clear_shape: false,
        }
    }

    /// Fold a newer update into this pending one: the latest visibility wins
    /// and a newer shape (or shape clear) replaces an older one, so a backed up
    /// queue never has to drop cursor state.
    pub fn merge(&mut self, newer: CursorUpdate) {
        self.visible = newer.visible;
        if newer.shape.is_some() {
            self.shape = newer.shape;
            self.clear_shape = false;
        } else if newer.clear_shape {
            self.shape = None;
            self.clear_shape = true;
        }
    }

    /// Whether the shape can travel inside one bounded control record.
    pub fn fits_wire(shape: &CursorShape) -> bool {
        shape.data.len() <= MAX_CURSOR_WIRE_BYTES && shape.validate().is_ok()
    }

    pub fn validate(&self) -> Result<(), CursorError> {
        match &self.shape {
            Some(shape) => shape.validate(),
            None => Ok(()),
        }
    }
}

/// Host side filter: only emits an update when visibility or shape bytes
/// really changed. Shape equality is decided by hash first and then by exact
/// bytes, so a hash collision can never suppress a real change.
#[derive(Debug, Default)]
pub struct CursorShapeDeduplicator {
    last_visible: Option<bool>,
    last_shape: Option<(u64, CursorShape)>,
    shape_cleared: bool,
}

impl CursorShapeDeduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything so the next observation is always emitted (new
    /// session, reconnect, or a viewer asking for a resync).
    pub fn reset(&mut self) {
        self.last_visible = None;
        self.last_shape = None;
        self.shape_cleared = false;
    }

    /// Like [`Self::observe`] for a shape that cannot be sent (too large or
    /// invalid). Emits one `clear_shape` update per such shape run.
    pub fn observe_unsendable(&mut self, visible: bool) -> Option<CursorUpdate> {
        let visibility_changed = self.last_visible != Some(visible);
        if !visibility_changed && self.shape_cleared {
            return None;
        }
        self.last_visible = Some(visible);
        self.last_shape = None;
        self.shape_cleared = true;
        Some(CursorUpdate {
            visible,
            shape: None,
            clear_shape: true,
        })
    }

    /// Feed the current capture state. `shape` is `Some` when the capture API
    /// reported a (possibly unchanged) shape for this frame. Returns the
    /// update to send, or `None` when nothing changed.
    pub fn observe(&mut self, visible: bool, shape: Option<&CursorShape>) -> Option<CursorUpdate> {
        let visibility_changed = self.last_visible != Some(visible);
        let changed_shape = match shape {
            Some(shape) => {
                let hash = shape.content_hash();
                let same = matches!(
                    &self.last_shape,
                    Some((last_hash, last)) if *last_hash == hash && last == shape
                );
                if same { None } else { Some((hash, shape)) }
            }
            None => None,
        };
        if !visibility_changed && changed_shape.is_none() {
            return None;
        }
        self.last_visible = Some(visible);
        let shape = changed_shape.map(|(hash, shape)| {
            self.last_shape = Some((hash, shape.clone()));
            self.shape_cleared = false;
            shape.clone()
        });
        Some(CursorUpdate::new(visible, shape))
    }
}

/// Win32 `ICONINFO`-ready cursor. Exactly one of `xor_mask` (monochrome) and
/// `color_bgra` (color, masked color) is `Some`.
///
/// Masks are 1 bpp, MSB first, rows padded to 16-bit words as `CreateBitmap`
/// requires; see [`mask_stride`]. `and_mask` has `height` rows, as does
/// `xor_mask`; for monochrome cursors Win32 wants them stacked (AND on top)
/// in one double-height bitmap, see [`NormalizedCursor::stacked_monochrome`].
/// `color_bgra` is tightly packed top-down, `width * 4` bytes per row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizedCursor {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub and_mask: Vec<u8>,
    pub xor_mask: Option<Vec<u8>>,
    pub color_bgra: Option<Vec<u8>>,
}

/// Bytes per row of a 1 bpp Win32 bitmap `width` pixels wide (16-bit aligned).
pub fn mask_stride(width: u32) -> usize {
    (width as usize).div_ceil(16) * 2
}

impl NormalizedCursor {
    /// AND mask followed by XOR mask: the double-height 1 bpp bitmap Win32
    /// expects as `hbmMask` of a monochrome cursor. `None` for color cursors.
    pub fn stacked_monochrome(&self) -> Option<Vec<u8>> {
        let xor = self.xor_mask.as_ref()?;
        let mut stacked = Vec::with_capacity(self.and_mask.len() + xor.len());
        stacked.extend_from_slice(&self.and_mask);
        stacked.extend_from_slice(xor);
        Some(stacked)
    }
}

/// Pack one source mask row into a word-aligned destination row, filling the
/// padding bits with `pad_ones` so the output is deterministic.
fn pack_mask_row(dst: &mut [u8], src: &[u8], width: usize, pad_ones: bool) {
    let used = width.div_ceil(8);
    dst[..used].copy_from_slice(&src[..used]);
    let pad = if pad_ones { 0xFF } else { 0x00 };
    let rem = width % 8;
    if rem != 0 {
        let keep = 0xFFu8 << (8 - rem);
        dst[used - 1] = (dst[used - 1] & keep) | (pad & !keep);
    }
    for byte in &mut dst[used..] {
        *byte = pad;
    }
}

/// Relative scale deviation from `1.0` below which a cursor is passed through
/// untouched to avoid resampling blur on 1:1 or near-1:1 viewports.
const CURSOR_SCALE_DEADBAND: f64 = 0.03;

/// Computes the target `(width, logical_height)` for scaling `shape` from host
/// physical resolution `(host_w, host_h)` to video viewport `(dst_w, dst_h)`.
///
/// Returns `(shape.width, shape.logical_height())` unchanged when any input
/// dimension is zero or both axis ratios are within [`CURSOR_SCALE_DEADBAND`]
/// of `1.0`.
pub fn scaled_cursor_dimensions(
    shape: &CursorShape,
    host_w: u32,
    host_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> (u32, u32) {
    let src_w = shape.width;
    let src_h = shape.logical_height();
    if src_w == 0 || src_h == 0 || host_w == 0 || host_h == 0 || dst_w == 0 || dst_h == 0 {
        return (src_w, src_h);
    }
    let scale_x = f64::from(dst_w) / f64::from(host_w);
    let scale_y = f64::from(dst_h) / f64::from(host_h);
    let scale = scale_x.min(scale_y);
    if (scale - 1.0).abs() < CURSOR_SCALE_DEADBAND {
        return (src_w, src_h);
    }
    let min_w = 16u32.min(src_w).max(1);
    let min_h = 16u32.min(src_h).max(1);
    let new_w = ((f64::from(src_w) * scale).round() as u32).clamp(min_w, MAX_CURSOR_DIM);
    let new_h = ((f64::from(src_h) * scale).round() as u32).clamp(min_h, MAX_CURSOR_DIM);
    (new_w, new_h)
}

/// Rescales `shape` proportionally from host physical resolution
/// `(host_w, host_h)` to viewer video viewport `(dst_w, dst_h)`.
///
/// - Zero dimensions, invalid shapes, or ratios within 3% of `1.0` return a
///   lossless clone of `shape`.
/// - [`CursorShapeKind::Monochrome`]: coverage box reduction so 1 px I-beam
///   and outline strokes never disappear when downscaling.
/// - [`CursorShapeKind::MaskedColor`]: mask-preserving nearest-neighbor so
///   opaque (`0x00`) and XOR (`0xFF`) pixels never blend into dirty edges.
/// - [`CursorShapeKind::Color`]: premultiplied-alpha area-weighted box filter
///   so transparent neighbors never cause dark fringes on bright cursors.
pub fn scale_cursor_shape(
    shape: &CursorShape,
    host_w: u32,
    host_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> CursorShape {
    if shape.validate().is_err() {
        return shape.clone();
    }
    let src_w = shape.width;
    let src_h = shape.logical_height();
    let (new_w, new_h) = scaled_cursor_dimensions(shape, host_w, host_h, dst_w, dst_h);
    if new_w == src_w && new_h == src_h {
        return shape.clone();
    }
    let new_hot_x = ((f64::from(shape.hotspot_x) * (f64::from(new_w) / f64::from(src_w))).round()
        as u32)
        .min(new_w - 1);
    let new_hot_y = ((f64::from(shape.hotspot_y) * (f64::from(new_h) / f64::from(src_h))).round()
        as u32)
        .min(new_h - 1);

    match shape.kind {
        CursorShapeKind::Monochrome => {
            scale_monochrome(shape, src_w, src_h, new_w, new_h, new_hot_x, new_hot_y)
        }
        CursorShapeKind::MaskedColor => {
            scale_masked_color(shape, src_w, src_h, new_w, new_h, new_hot_x, new_hot_y)
        }
        CursorShapeKind::Color => {
            scale_color_premul(shape, src_w, src_h, new_w, new_h, new_hot_x, new_hot_y)
        }
    }
}

/// Partitioned source index interval `[start, end)` mapped to destination pixel
/// `dst`. Downscaling partitions `[0, src_len)` into disjoint non-empty bins so
/// every 1 px stroke maps to exactly one destination pixel without disappearing
/// or unevenly doubling; upscaling picks the exact nearest source pixel.
#[inline]
fn mono_src_range(dst: u32, src_len: u32, dst_len: u32) -> (u32, u32) {
    if dst_len >= src_len {
        let s = (((f64::from(dst) + 0.5) * f64::from(src_len) / f64::from(dst_len)).floor() as u32)
            .min(src_len - 1);
        (s, s + 1)
    } else {
        let start = ((u64::from(dst) * u64::from(src_len)) / u64::from(dst_len)) as u32;
        let end = (((u64::from(dst) + 1) * u64::from(src_len)) / u64::from(dst_len)) as u32;
        let start = start.min(src_len - 1);
        let end = end.max(start + 1).min(src_len);
        (start, end)
    }
}

fn scale_monochrome(
    shape: &CursorShape,
    src_w: u32,
    src_h: u32,
    new_w: u32,
    new_h: u32,
    new_hot_x: u32,
    new_hot_y: u32,
) -> CursorShape {
    let src_pitch = shape.pitch as usize;
    let new_pitch = new_w.div_ceil(8);
    let new_pitch_usize = new_pitch as usize;
    let plane_bytes = new_pitch_usize * new_h as usize;
    let mut data = vec![0u8; plane_bytes * 2];
    // Initialize AND mask to all 1s (transparent) and XOR mask to all 0s.
    data[..plane_bytes].fill(0xFF);

    for dy in 0..new_h {
        let (sy0, sy1) = mono_src_range(dy, src_h, new_h);
        let dst_and_row = dy as usize * new_pitch_usize;
        let dst_xor_row = plane_bytes + dst_and_row;
        for dx in 0..new_w {
            let (sx0, sx1) = mono_src_range(dx, src_w, new_w);
            let mut any_and_zero = false;
            let mut any_xor_one = false;
            'cell: for sy in sy0..sy1 {
                let src_and_row = sy as usize * src_pitch;
                let src_xor_row = (src_h + sy) as usize * src_pitch;
                for sx in sx0..sx1 {
                    let byte_idx = (sx / 8) as usize;
                    let bit_mask = 0x80u8 >> (sx % 8);
                    if shape.data[src_and_row + byte_idx] & bit_mask == 0 {
                        any_and_zero = true;
                    }
                    if shape.data[src_xor_row + byte_idx] & bit_mask != 0 {
                        any_xor_one = true;
                    }
                    if any_and_zero && any_xor_one {
                        break 'cell;
                    }
                }
            }
            let dst_byte = (dx / 8) as usize;
            let dst_bit = 0x80u8 >> (dx % 8);
            if any_and_zero {
                data[dst_and_row + dst_byte] &= !dst_bit;
            }
            if any_xor_one {
                data[dst_xor_row + dst_byte] |= dst_bit;
            }
        }
    }

    CursorShape {
        kind: CursorShapeKind::Monochrome,
        width: new_w,
        height: new_h * 2,
        pitch: new_pitch,
        hotspot_x: new_hot_x,
        hotspot_y: new_hot_y,
        data,
    }
}

fn scale_masked_color(
    shape: &CursorShape,
    src_w: u32,
    src_h: u32,
    new_w: u32,
    new_h: u32,
    new_hot_x: u32,
    new_hot_y: u32,
) -> CursorShape {
    let src_pitch = shape.pitch as usize;
    let new_pitch = new_w * 4;
    let mut data = vec![0u8; new_pitch as usize * new_h as usize];

    for dy in 0..new_h {
        let sy = (((f64::from(dy) + 0.5) * f64::from(src_h) / f64::from(new_h)).floor() as u32)
            .min(src_h - 1);
        let src_row = sy as usize * src_pitch;
        let dst_row = dy as usize * new_pitch as usize;
        for dx in 0..new_w {
            let sx = (((f64::from(dx) + 0.5) * f64::from(src_w) / f64::from(new_w)).floor() as u32)
                .min(src_w - 1);
            let s = src_row + sx as usize * 4;
            let d = dst_row + dx as usize * 4;
            let mask_alpha = if shape.data[s + 3] == 0x00 { 0x00 } else { 0xFF };
            data[d] = shape.data[s];
            data[d + 1] = shape.data[s + 1];
            data[d + 2] = shape.data[s + 2];
            data[d + 3] = mask_alpha;
        }
    }

    CursorShape {
        kind: CursorShapeKind::MaskedColor,
        width: new_w,
        height: new_h,
        pitch: new_pitch,
        hotspot_x: new_hot_x,
        hotspot_y: new_hot_y,
        data,
    }
}

fn scale_color_premul(
    shape: &CursorShape,
    src_w: u32,
    src_h: u32,
    new_w: u32,
    new_h: u32,
    new_hot_x: u32,
    new_hot_y: u32,
) -> CursorShape {
    let src_pitch = shape.pitch as usize;
    let new_pitch = new_w * 4;
    let mut data = vec![0u8; new_pitch as usize * new_h as usize];
    let inv_x = f64::from(src_w) / f64::from(new_w);
    let inv_y = f64::from(src_h) / f64::from(new_h);

    for dy in 0..new_h {
        let fy0 = f64::from(dy) * inv_y;
        let fy1 = f64::from(dy + 1) * inv_y;
        let sy0 = (fy0.floor() as u32).min(src_h - 1);
        let sy1 = (fy1.ceil() as u32).max(sy0 + 1).min(src_h);
        let dst_row = dy as usize * new_pitch as usize;

        for dx in 0..new_w {
            let fx0 = f64::from(dx) * inv_x;
            let fx1 = f64::from(dx + 1) * inv_x;
            let sx0 = (fx0.floor() as u32).min(src_w - 1);
            let sx1 = (fx1.ceil() as u32).max(sx0 + 1).min(src_w);

            let mut sum_w = 0.0f64;
            let mut sum_a = 0.0f64;
            let mut sum_b = 0.0f64;
            let mut sum_g = 0.0f64;
            let mut sum_r = 0.0f64;

            for sy in sy0..sy1 {
                let wy = (f64::from(sy + 1).min(fy1) - f64::from(sy).max(fy0)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                let src_row = sy as usize * src_pitch;
                for sx in sx0..sx1 {
                    let wx = (f64::from(sx + 1).min(fx1) - f64::from(sx).max(fx0)).max(0.0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    let s = src_row + sx as usize * 4;
                    let a = f64::from(shape.data[s + 3]) / 255.0;
                    let wa = w * a;
                    sum_w += w;
                    sum_a += wa;
                    sum_b += wa * f64::from(shape.data[s]);
                    sum_g += wa * f64::from(shape.data[s + 1]);
                    sum_r += wa * f64::from(shape.data[s + 2]);
                }
            }

            let d = dst_row + dx as usize * 4;
            if sum_w > 0.0 && sum_a > 1e-9 {
                let out_a = ((sum_a / sum_w).clamp(0.0, 1.0) * 255.0).round() as u8;
                if out_a > 0 {
                    data[d] = (sum_b / sum_a).round().clamp(0.0, 255.0) as u8;
                    data[d + 1] = (sum_g / sum_a).round().clamp(0.0, 255.0) as u8;
                    data[d + 2] = (sum_r / sum_a).round().clamp(0.0, 255.0) as u8;
                    data[d + 3] = out_a;
                }
            }
        }
    }

    CursorShape {
        kind: CursorShapeKind::Color,
        width: new_w,
        height: new_h,
        pitch: new_pitch,
        hotspot_x: new_hot_x,
        hotspot_y: new_hot_y,
        data,
    }
}

/// Convert a validated-on-entry shape into Win32 cursor bitmaps. Calls
/// [`CursorShape::validate`] itself, so untrusted shapes can be passed directly.
pub fn normalize_cursor_shape(shape: &CursorShape) -> Result<NormalizedCursor, CursorError> {
    shape.validate()?;
    let width = shape.width as usize;
    let height = shape.logical_height() as usize;
    let pitch = shape.pitch as usize;
    let stride = mask_stride(shape.width);
    let mut cursor = NormalizedCursor {
        width: shape.width,
        height: shape.logical_height(),
        hotspot_x: shape.hotspot_x,
        hotspot_y: shape.hotspot_y,
        and_mask: vec![0u8; stride * height],
        xor_mask: None,
        color_bgra: None,
    };
    match shape.kind {
        CursorShapeKind::Monochrome => {
            let mut xor_mask = vec![0u8; stride * height];
            for row in 0..height {
                let and_src = &shape.data[row * pitch..(row + 1) * pitch];
                let xor_src = &shape.data[(height + row) * pitch..(height + row + 1) * pitch];
                let range = row * stride..(row + 1) * stride;
                pack_mask_row(&mut cursor.and_mask[range.clone()], and_src, width, true);
                pack_mask_row(&mut xor_mask[range], xor_src, width, false);
            }
            cursor.xor_mask = Some(xor_mask);
        }
        CursorShapeKind::Color | CursorShapeKind::MaskedColor => {
            let masked = shape.kind == CursorShapeKind::MaskedColor;
            let mut bgra = vec![0u8; width * 4 * height];
            // Padding bits outside the visible width stay "transparent" (1).
            for byte in &mut cursor.and_mask {
                *byte = 0xFF;
            }
            for y in 0..height {
                let src_row = &shape.data[y * pitch..y * pitch + width * 4];
                for x in 0..width {
                    let px = &src_row[x * 4..x * 4 + 4];
                    let out = &mut bgra[(y * width + x) * 4..(y * width + x) * 4 + 4];
                    // `clear_and`: pixel is drawn (AND bit 0) instead of left
                    // untouched / XORed (AND bit 1).
                    let clear_and = if masked {
                        // alpha 0x00: replace screen pixel with RGB.
                        px[3] == 0
                    } else {
                        px[3] != 0
                    };
                    if masked {
                        // Alpha is carried by the AND mask only; an all-zero
                        // alpha channel makes Win32 use the mask.
                        out.copy_from_slice(&[px[0], px[1], px[2], 0]);
                    } else if px[3] != 0 {
                        out.copy_from_slice(px);
                    }
                    // Fully transparent color pixels stay [0, 0, 0, 0] so the
                    // AND=1 / XOR=0 mask path leaves the screen untouched.
                    if clear_and {
                        cursor.and_mask[y * stride + x / 8] &= !(0x80u8 >> (x % 8));
                    }
                }
            }
            cursor.color_bgra = Some(bgra);
        }
    }
    Ok(cursor)
}

/// What the viewer window should show over the video area.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectiveCursor {
    /// The system default arrow; the viewer sets no custom cursor.
    LocalDefault,
    /// No cursor at all (remote cursor hidden or drawn in software).
    Hidden,
    /// The synchronised remote `HCURSOR`, unscaled.
    RemoteShape,
}

/// Viewer cursor display decision. Holds no pointer position: the local
/// pointer is never warped and remote coordinates are never fed back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewerCursorState {
    pub remote_visible: bool,
    pub has_custom_shape: bool,
    pub in_viewport: bool,
    pub window_focused: bool,
    pub escape_bar_open: bool,
    pub overlay_hovered: bool,
}

impl Default for ViewerCursorState {
    fn default() -> Self {
        Self {
            remote_visible: true,
            has_custom_shape: false,
            in_viewport: false,
            window_focused: false,
            escape_bar_open: false,
            overlay_hovered: false,
        }
    }
}

impl ViewerCursorState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn effective(&self) -> EffectiveCursor {
        if !self.window_focused || !self.in_viewport || self.escape_bar_open || self.overlay_hovered
        {
            return EffectiveCursor::LocalDefault;
        }
        if !self.remote_visible {
            return EffectiveCursor::Hidden;
        }
        if self.has_custom_shape {
            EffectiveCursor::RemoteShape
        } else {
            EffectiveCursor::LocalDefault
        }
    }

    /// Apply a validated update from the host.
    pub fn apply_remote_update(&mut self, update: &CursorUpdate) -> EffectiveCursor {
        self.remote_visible = update.visible;
        if update.shape.is_some() {
            self.has_custom_shape = true;
        } else if update.clear_shape {
            self.has_custom_shape = false;
        }
        self.effective()
    }

    /// Forget the remote shape (new session or reconnect).
    pub fn reset_remote(&mut self) -> EffectiveCursor {
        self.remote_visible = true;
        self.has_custom_shape = false;
        self.effective()
    }

    pub fn set_in_viewport(&mut self, value: bool) -> EffectiveCursor {
        self.in_viewport = value;
        self.effective()
    }

    pub fn set_window_focused(&mut self, value: bool) -> EffectiveCursor {
        self.window_focused = value;
        self.effective()
    }

    pub fn set_escape_bar_open(&mut self, value: bool) -> EffectiveCursor {
        self.escape_bar_open = value;
        self.effective()
    }

    pub fn set_overlay_hovered(&mut self, value: bool) -> EffectiveCursor {
        self.overlay_hovered = value;
        self.effective()
    }
}

#[cfg(windows)]
pub use win::WinCursorHandle;

#[cfg(windows)]
mod win {
    use std::{
        io,
        mem::{size_of, zeroed},
        ptr::null_mut,
    };

    use windows_sys::Win32::{
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, HBITMAP,
        },
        UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HCURSOR, ICONINFO},
    };

    use super::{
        CursorError, CursorShape, MAX_CURSOR_DIM, NormalizedCursor, mask_stride,
        normalize_cursor_shape, scale_cursor_shape,
    };

    fn last_os_error() -> CursorError {
        CursorError::Os(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    }

    /// Exact byte length of `row_bytes * height`, after bounding the bitmap
    /// size (`1..=MAX_CURSOR_DIM` wide, and up to twice that tall for the
    /// stacked monochrome mask) so no raw pointer reaches GDI with a bad length.
    fn expected_len(
        row_bytes: u64,
        width: u32,
        height: u32,
        stacked: bool,
    ) -> Result<usize, CursorError> {
        let max_height = if stacked {
            MAX_CURSOR_DIM * 2
        } else {
            MAX_CURSOR_DIM
        };
        if width == 0 || width > MAX_CURSOR_DIM || height == 0 || height > max_height {
            return Err(CursorError::BadDimensions { width, height });
        }
        let bytes = row_bytes
            .checked_mul(u64::from(height))
            .ok_or(CursorError::TooLarge { bytes: u64::MAX })?;
        usize::try_from(bytes).map_err(|_| CursorError::TooLarge { bytes })
    }

    /// Temporary GDI bitmap deleted on every path, including early returns.
    struct OwnedBitmap(HBITMAP);

    impl OwnedBitmap {
        fn mask(width: u32, height: u32, bits: &[u8]) -> Result<Self, CursorError> {
            // Rows are padded to 16-bit words, as `CreateBitmap` reads them.
            let expected = expected_len(mask_stride(width) as u64, width, height, true)?;
            if bits.len() != expected {
                return Err(CursorError::DataLength {
                    expected: expected as u64,
                    actual: bits.len(),
                });
            }
            let handle =
                unsafe { CreateBitmap(width as i32, height as i32, 1, 1, bits.as_ptr().cast()) };
            if handle.is_null() {
                Err(last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        fn color(width: u32, height: u32, bgra: &[u8]) -> Result<Self, CursorError> {
            let expected = expected_len(u64::from(width) * 4, width, height, false)?;
            if bgra.len() != expected {
                return Err(CursorError::DataLength {
                    expected: expected as u64,
                    actual: bgra.len(),
                });
            }
            let mut info: BITMAPINFO = unsafe { zeroed() };
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative height: top-down rows, like the normalized buffer.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut core::ffi::c_void = null_mut();
            let handle = unsafe {
                CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
            };
            if handle.is_null() {
                return Err(last_os_error());
            }
            let bitmap = Self(handle);
            if bits.is_null() || bgra.len() != width as usize * height as usize * 4 {
                return Err(CursorError::Os(0));
            }
            // SAFETY: the DIB section owns `width * height * 4` writable bytes
            // and `bgra` was just checked to have exactly that length.
            unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len()) };
            Ok(bitmap)
        }
    }

    impl Drop for OwnedBitmap {
        fn drop(&mut self) {
            unsafe { DeleteObject(self.0.cast()) };
        }
    }

    /// Owned `HCURSOR` created with `CreateIconIndirect`, destroyed on drop.
    /// The temporary bitmaps are released as soon as the cursor exists, since
    /// `CreateIconIndirect` copies them.
    pub struct WinCursorHandle(HCURSOR);

    impl WinCursorHandle {
        pub fn from_shape(shape: &CursorShape) -> Result<Self, CursorError> {
            Self::from_normalized(&normalize_cursor_shape(shape)?)
        }

        pub fn from_normalized(cursor: &NormalizedCursor) -> Result<Self, CursorError> {
            let (width, height) = (cursor.width, cursor.height);
            if width == 0 || width > MAX_CURSOR_DIM || height == 0 || height > MAX_CURSOR_DIM {
                return Err(CursorError::BadDimensions { width, height });
            }
            let plane = expected_len(mask_stride(width) as u64, width, height, false)?;
            if cursor.and_mask.len() != plane
                || cursor
                    .xor_mask
                    .as_ref()
                    .is_some_and(|xor| xor.len() != plane)
            {
                return Err(CursorError::DataLength {
                    expected: plane as u64,
                    actual: cursor.and_mask.len(),
                });
            }
            if let Some(bgra) = cursor.color_bgra.as_deref() {
                let color = expected_len(u64::from(width) * 4, width, height, false)?;
                if bgra.len() != color {
                    return Err(CursorError::DataLength {
                        expected: color as u64,
                        actual: bgra.len(),
                    });
                }
            }
            let (mask, color) = if let Some(stacked) = cursor.stacked_monochrome() {
                (
                    OwnedBitmap::mask(cursor.width, cursor.height * 2, &stacked)?,
                    None,
                )
            } else if let Some(bgra) = cursor.color_bgra.as_deref() {
                let mask = OwnedBitmap::mask(cursor.width, cursor.height, &cursor.and_mask)?;
                (
                    mask,
                    Some(OwnedBitmap::color(cursor.width, cursor.height, bgra)?),
                )
            } else {
                return Err(CursorError::Os(0));
            };
            let info = ICONINFO {
                fIcon: 0,
                xHotspot: cursor.hotspot_x,
                yHotspot: cursor.hotspot_y,
                hbmMask: mask.0,
                hbmColor: color.as_ref().map_or(null_mut(), |bitmap| bitmap.0),
            };
            let handle = unsafe { CreateIconIndirect(&info) };
            // `mask` and `color` drop here on success and failure alike.
            if handle.is_null() {
                Err(last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        /// Raw handle for `SetCursor`; valid while `self` lives.
        pub fn as_raw(&self) -> HCURSOR {
            self.0
        }
    }

    impl Drop for WinCursorHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { DestroyIcon(self.0) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(
        kind: CursorShapeKind,
        width: u32,
        height: u32,
        pitch: u32,
        data: Vec<u8>,
    ) -> CursorShape {
        CursorShape {
            kind,
            width,
            height,
            pitch,
            hotspot_x: 0,
            hotspot_y: 0,
            data,
        }
    }

    #[test]
    fn monochrome_splits_double_height_into_and_and_xor() {
        // 4x2 visible cursor: stored height 4, 1 byte per row.
        let mut s = shape(
            CursorShapeKind::Monochrome,
            4,
            4,
            1,
            vec![0b1010_0000, 0b0101_0000, 0b1100_0000, 0b0011_0000],
        );
        s.hotspot_x = 3;
        s.hotspot_y = 1;
        let n = normalize_cursor_shape(&s).unwrap();
        assert_eq!((n.width, n.height), (4, 2));
        assert_eq!((n.hotspot_x, n.hotspot_y), (3, 1));
        assert!(n.color_bgra.is_none());
        // Stride is 2 bytes (16-bit aligned); padding: AND = 1, XOR = 0.
        assert_eq!(n.and_mask, vec![0b1010_1111, 0xFF, 0b0101_1111, 0xFF]);
        assert_eq!(
            n.xor_mask.as_deref(),
            Some(&[0b1100_0000, 0x00, 0b0011_0000, 0x00][..])
        );
        let stacked = n.stacked_monochrome().unwrap();
        assert_eq!(stacked.len(), 8);
        assert_eq!(&stacked[..4], &n.and_mask[..]);
        assert_eq!(&stacked[4..], n.xor_mask.as_deref().unwrap());
    }

    #[test]
    fn monochrome_wide_row_with_pitch_padding() {
        // 20 px wide: 3 data bytes, pitch 4, stride 4. Height 2 (1 visible row).
        let s = shape(
            CursorShapeKind::Monochrome,
            20,
            2,
            4,
            vec![0xAA, 0xBB, 0xCC, 0x77, 0x11, 0x22, 0x33, 0x77],
        );
        let n = normalize_cursor_shape(&s).unwrap();
        assert_eq!(n.and_mask, vec![0xAA, 0xBB, 0xCF, 0xFF]);
        assert_eq!(n.xor_mask.unwrap(), vec![0x11, 0x22, 0x30, 0x00]);
    }

    #[test]
    fn color_keeps_bgra_and_derives_and_mask_from_alpha() {
        let data = vec![
            1, 2, 3, 0xFF, // opaque
            9, 9, 9, 0x00, // transparent with garbage color
            4, 5, 6, 0x80, // translucent
            0, 0, 0, 0x00,
        ];
        let n = normalize_cursor_shape(&shape(CursorShapeKind::Color, 2, 2, 8, data)).unwrap();
        assert_eq!(
            n.color_bgra.unwrap(),
            vec![1, 2, 3, 0xFF, 0, 0, 0, 0, 4, 5, 6, 0x80, 0, 0, 0, 0]
        );
        assert_eq!(n.and_mask, vec![0b0111_1111, 0xFF, 0b0111_1111, 0xFF]);
        assert!(n.xor_mask.is_none());
    }

    #[test]
    fn color_drops_pitch_padding() {
        let mut data = vec![0u8; 12 * 2];
        data[0..4].copy_from_slice(&[10, 20, 30, 255]);
        data[4..8].copy_from_slice(&[40, 50, 60, 255]);
        data[8..12].fill(0xEE); // pitch padding must not leak
        data[12..16].copy_from_slice(&[70, 80, 90, 255]);
        data[16..20].copy_from_slice(&[1, 1, 1, 255]);
        let n = normalize_cursor_shape(&shape(CursorShapeKind::Color, 2, 2, 12, data)).unwrap();
        let bgra = n.color_bgra.unwrap();
        assert_eq!(bgra.len(), 16);
        assert_eq!(&bgra[8..12], &[70, 80, 90, 255]);
    }

    #[test]
    fn masked_color_alpha_zero_replaces_and_alpha_ff_xors() {
        let data = vec![
            10, 20, 30, 0x00, // replace screen with this RGB
            40, 50, 60, 0xFF, // XOR this RGB with screen
        ];
        let n =
            normalize_cursor_shape(&shape(CursorShapeKind::MaskedColor, 2, 1, 8, data)).unwrap();
        // AND = 0 for replace, 1 for XOR.
        assert_eq!(n.and_mask, vec![0b0111_1111, 0xFF]);
        // Alpha is zeroed so Win32 falls back to the AND/XOR mask path.
        assert_eq!(n.color_bgra.unwrap(), vec![10, 20, 30, 0, 40, 50, 60, 0]);
    }

    #[test]
    fn masked_color_transparent_is_and_one_xor_zero() {
        let n = normalize_cursor_shape(&shape(
            CursorShapeKind::MaskedColor,
            1,
            1,
            4,
            vec![0, 0, 0, 0xFF],
        ))
        .unwrap();
        assert_eq!(n.and_mask[0] & 0x80, 0x80);
        assert_eq!(n.color_bgra.unwrap(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn rejects_bad_dimensions() {
        for (w, h) in [(0, 1), (1, 0), (257, 1), (1, 257)] {
            let s = shape(CursorShapeKind::Color, w, h, 4 * w.max(1), vec![]);
            assert!(matches!(
                s.validate(),
                Err(CursorError::BadDimensions { .. })
            ));
        }
        // Monochrome may store up to twice the dimension.
        let s = shape(CursorShapeKind::Monochrome, 1, 513, 1, vec![]);
        assert!(matches!(
            s.validate(),
            Err(CursorError::BadDimensions { .. })
        ));
        let s = shape(CursorShapeKind::Monochrome, 1, 3, 1, vec![0; 3]);
        assert_eq!(s.validate(), Err(CursorError::OddMonochromeHeight(3)));
    }

    #[test]
    fn rejects_corrupt_pitch_and_length_without_panicking() {
        let s = shape(CursorShapeKind::Color, 4, 1, 15, vec![0; 15]);
        assert!(matches!(s.validate(), Err(CursorError::BadPitch { .. })));
        let s = shape(CursorShapeKind::Monochrome, 9, 2, 1, vec![0; 2]);
        assert!(matches!(s.validate(), Err(CursorError::BadPitch { .. })));
        let s = shape(CursorShapeKind::Color, 4, 2, 16, vec![0; 31]);
        assert_eq!(
            s.validate(),
            Err(CursorError::DataLength {
                expected: 32,
                actual: 31
            })
        );
        let s = shape(CursorShapeKind::Color, 4, 2, 16, vec![0; 33]);
        assert!(matches!(s.validate(), Err(CursorError::DataLength { .. })));
        // Huge pitch must not overflow or allocate.
        let s = shape(CursorShapeKind::Color, 256, 256, u32::MAX, vec![]);
        assert!(matches!(s.validate(), Err(CursorError::TooLarge { .. })));
        assert!(normalize_cursor_shape(&s).is_err());
        let s = shape(CursorShapeKind::Color, 256, 256, 1025, vec![]);
        assert!(matches!(s.validate(), Err(CursorError::TooLarge { .. })));
    }

    #[test]
    fn accepts_maximum_size_cursor_and_rejects_bad_hotspot() {
        let mut s = shape(
            CursorShapeKind::Color,
            256,
            256,
            1024,
            vec![0; MAX_CURSOR_BYTES],
        );
        assert_eq!(s.validate(), Ok(()));
        s.hotspot_x = 256;
        assert!(matches!(s.validate(), Err(CursorError::BadHotspot { .. })));
        s.hotspot_x = 255;
        s.hotspot_y = 256;
        assert!(matches!(s.validate(), Err(CursorError::BadHotspot { .. })));
        // Monochrome hotspot is checked against the visible (half) height.
        let mut m = shape(CursorShapeKind::Monochrome, 8, 4, 1, vec![0; 4]);
        m.hotspot_y = 2;
        assert!(matches!(m.validate(), Err(CursorError::BadHotspot { .. })));
        m.hotspot_y = 1;
        assert_eq!(m.validate(), Ok(()));
    }

    #[test]
    fn update_validation_covers_the_shape() {
        let ok = CursorUpdate::new(false, None);
        assert_eq!(ok.validate(), Ok(()));
        let bad = CursorUpdate::new(true, Some(shape(CursorShapeKind::Color, 0, 0, 0, vec![])));
        assert!(bad.validate().is_err());
    }

    #[test]
    fn dedup_emits_only_on_change() {
        let a = shape(CursorShapeKind::Color, 1, 1, 4, vec![1, 2, 3, 4]);
        let b = shape(CursorShapeKind::Color, 1, 1, 4, vec![1, 2, 3, 5]);
        let mut dedup = CursorShapeDeduplicator::new();

        let first = dedup.observe(true, Some(&a)).unwrap();
        assert!(first.visible);
        assert_eq!(first.shape.as_ref(), Some(&a));

        assert_eq!(dedup.observe(true, Some(&a)), None);
        assert_eq!(dedup.observe(true, None), None);

        let hidden = dedup.observe(false, None).unwrap();
        assert!(!hidden.visible);
        assert!(hidden.shape.is_none());
        assert_eq!(dedup.observe(false, Some(&a)), None);

        let changed = dedup.observe(false, Some(&b)).unwrap();
        assert_eq!(changed.shape.as_ref(), Some(&b));
        // Returning to the previous shape counts as a change.
        let back = dedup.observe(true, Some(&a)).unwrap();
        assert!(back.visible);
        assert_eq!(back.shape.as_ref(), Some(&a));

        dedup.reset();
        assert!(dedup.observe(true, Some(&a)).is_some());
        dedup.reset();
        let first_hidden = dedup.observe(false, None).unwrap();
        assert!(!first_hidden.visible);
    }

    #[test]
    fn content_hash_covers_every_field() {
        let base = shape(CursorShapeKind::Color, 1, 1, 4, vec![1, 2, 3, 4]);
        let mut other = base.clone();
        assert_eq!(base.content_hash(), other.content_hash());
        other.hotspot_x = 1;
        assert_ne!(base.content_hash(), other.content_hash());
        other = base.clone();
        other.kind = CursorShapeKind::MaskedColor;
        assert_ne!(base.content_hash(), other.content_hash());
        other = base.clone();
        other.data[3] = 9;
        assert_ne!(base.content_hash(), other.content_hash());
    }

    fn focused_inside() -> ViewerCursorState {
        let mut state = ViewerCursorState::new();
        state.set_window_focused(true);
        state.set_in_viewport(true);
        state
    }

    fn with_shape() -> CursorUpdate {
        CursorUpdate::new(
            true,
            Some(shape(CursorShapeKind::Color, 1, 1, 4, vec![0; 4])),
        )
    }

    #[test]
    fn viewer_defaults_to_local_cursor() {
        let state = ViewerCursorState::new();
        assert_eq!(state.effective(), EffectiveCursor::LocalDefault);
        // Inside a focused viewport but no shape yet: still local default.
        assert_eq!(focused_inside().effective(), EffectiveCursor::LocalDefault);
    }

    #[test]
    fn viewer_shows_remote_shape_only_when_focused_and_inside() {
        let mut state = focused_inside();
        assert_eq!(
            state.apply_remote_update(&with_shape()),
            EffectiveCursor::RemoteShape
        );
        assert_eq!(state.set_in_viewport(false), EffectiveCursor::LocalDefault);
        assert_eq!(state.set_in_viewport(true), EffectiveCursor::RemoteShape);
        assert_eq!(
            state.set_window_focused(false),
            EffectiveCursor::LocalDefault
        );
        assert_eq!(state.set_window_focused(true), EffectiveCursor::RemoteShape);
    }

    #[test]
    fn viewer_reverts_for_escape_bar_and_overlay_hover() {
        let mut state = focused_inside();
        state.apply_remote_update(&with_shape());
        assert_eq!(
            state.set_escape_bar_open(true),
            EffectiveCursor::LocalDefault
        );
        assert_eq!(
            state.set_escape_bar_open(false),
            EffectiveCursor::RemoteShape
        );
        assert_eq!(
            state.set_overlay_hovered(true),
            EffectiveCursor::LocalDefault
        );
        assert_eq!(
            state.set_overlay_hovered(false),
            EffectiveCursor::RemoteShape
        );
    }

    #[test]
    fn viewer_hides_cursor_when_remote_hidden_inside_focused_viewport() {
        let mut state = focused_inside();
        state.apply_remote_update(&with_shape());
        let hidden = CursorUpdate::new(false, None);
        assert_eq!(state.apply_remote_update(&hidden), EffectiveCursor::Hidden);
        // Local rules still win over a hidden remote cursor.
        assert_eq!(state.set_in_viewport(false), EffectiveCursor::LocalDefault);
        assert_eq!(state.set_in_viewport(true), EffectiveCursor::Hidden);
        assert_eq!(
            state.set_window_focused(false),
            EffectiveCursor::LocalDefault
        );
        state.set_window_focused(true);
        assert_eq!(
            state.set_escape_bar_open(true),
            EffectiveCursor::LocalDefault
        );
        state.set_escape_bar_open(false);
        assert_eq!(
            state.set_overlay_hovered(true),
            EffectiveCursor::LocalDefault
        );
        state.set_overlay_hovered(false);
        // Showing again keeps the previously received shape.
        let shown = CursorUpdate::new(true, None);
        assert_eq!(
            state.apply_remote_update(&shown),
            EffectiveCursor::RemoteShape
        );
    }

    #[test]
    fn viewer_reset_forgets_remote_shape() {
        let mut state = focused_inside();
        state.apply_remote_update(&with_shape());
        assert_eq!(state.reset_remote(), EffectiveCursor::LocalDefault);
        assert!(state.remote_visible);
        assert!(!state.has_custom_shape);
    }

    #[test]
    fn update_round_trips_through_bounded_json() {
        let update = CursorUpdate::new(
            true,
            Some(shape(
                CursorShapeKind::Color,
                64,
                180,
                256,
                vec![0xAB; 64 * 180 * 4],
            )),
        );
        assert!(update.shape.as_ref().is_some_and(CursorUpdate::fits_wire));
        let json = serde_json::to_vec(&update).unwrap();
        assert!(json.len() < 64 * 1024, "json is {} bytes", json.len());
        let back: CursorUpdate = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, update);
        assert!(serde_json::from_str::<CursorUpdate>(
            r#"{"visible":true,"shape":{"format":"color","width":1,"height":1,"pitch":4,"hotspot_x":0,"hotspot_y":0,"bytes":"***"}}"#
        )
        .is_err());
        let legacy: CursorUpdate =
            serde_json::from_str(r#"{"visible":false,"shape":null}"#).unwrap();
        assert!(!legacy.clear_shape);
    }

    #[test]
    fn high_dpi_and_maximum_shapes_fit_the_wire_but_oversized_are_cleared() {
        let high_dpi = shape(
            CursorShapeKind::Color,
            128,
            128,
            512,
            vec![0x7F; 128 * 128 * 4],
        );
        assert_eq!(high_dpi.validate(), Ok(()));
        assert!(CursorUpdate::fits_wire(&high_dpi));
        // The largest valid shape still fits the 384 KiB bounded control record.
        let max = shape(
            CursorShapeKind::Color,
            256,
            256,
            1024,
            vec![0xFF; MAX_CURSOR_BYTES],
        );
        assert!(CursorUpdate::fits_wire(&max));
        let json = serde_json::to_vec(&CursorUpdate::new(true, Some(max))).unwrap();
        assert!(json.len() <= 384 * 1024, "json is {} bytes", json.len());
        // Above 256 KiB the shape is invalid and degrades to `clear_shape`.
        let big = shape(
            CursorShapeKind::Color,
            256,
            257,
            1024,
            vec![0; MAX_CURSOR_BYTES + 1024],
        );
        assert!(big.validate().is_err());
        assert!(!CursorUpdate::fits_wire(&big));
        let mut dedup = CursorShapeDeduplicator::new();
        let first = dedup.observe_unsendable(true).unwrap();
        assert!(first.clear_shape && first.shape.is_none());
        assert_eq!(dedup.observe_unsendable(true), None);
        let hidden = dedup.observe_unsendable(false).unwrap();
        assert!(!hidden.visible && hidden.clear_shape);
        let small = shape(CursorShapeKind::Color, 1, 1, 4, vec![1, 2, 3, 4]);
        let next = dedup.observe(false, Some(&small)).unwrap();
        assert!(!next.clear_shape);
        assert!(dedup.observe_unsendable(false).is_some());
    }

    #[test]
    fn merge_keeps_latest_visibility_and_shape() {
        let a = shape(CursorShapeKind::Color, 1, 1, 4, vec![1, 2, 3, 4]);
        let b = shape(CursorShapeKind::Color, 1, 1, 4, vec![5, 6, 7, 8]);
        let mut pending = CursorUpdate::new(true, Some(a));
        pending.merge(CursorUpdate::new(false, None));
        assert!(!pending.visible);
        assert!(pending.shape.is_some());
        pending.merge(CursorUpdate::new(true, Some(b.clone())));
        assert_eq!(pending.shape.as_ref(), Some(&b));
        pending.merge(CursorUpdate {
            visible: true,
            shape: None,
            clear_shape: true,
        });
        assert!(pending.shape.is_none() && pending.clear_shape);
        pending.merge(CursorUpdate::new(true, Some(b)));
        assert!(!pending.clear_shape && pending.shape.is_some());
    }

    #[test]
    fn clear_shape_restores_local_default_cursor() {
        let mut state = focused_inside();
        state.apply_remote_update(&with_shape());
        let clear = CursorUpdate {
            visible: true,
            shape: None,
            clear_shape: true,
        };
        assert_eq!(
            state.apply_remote_update(&clear),
            EffectiveCursor::LocalDefault
        );
    }

    fn monochrome_ibeam(size: u32) -> CursorShape {
        let pitch = size.div_ceil(8);
        let plane = pitch as usize * size as usize;
        let mut data = vec![0u8; plane * 2];
        // AND = all 1s (transparent), XOR = all 0s.
        data[..plane].fill(0xFF);
        let mid_x = size / 2;
        let set_xor = |buf: &mut [u8], x: u32, y: u32| {
            let row = plane + y as usize * pitch as usize;
            buf[row + (x / 8) as usize] |= 0x80u8 >> (x % 8);
        };
        let clear_and = |buf: &mut [u8], x: u32, y: u32| {
            let row = y as usize * pitch as usize;
            buf[row + (x / 8) as usize] &= !(0x80u8 >> (x % 8));
        };
        // 1px vertical inverted I-beam stem (AND=1, XOR=1) across every row.
        for y in 0..size {
            set_xor(&mut data, mid_x, y);
        }
        // Top and bottom 1px black serifs (AND=0, XOR=0).
        for x in (mid_x.saturating_sub(3))..=(mid_x + 3).min(size - 1) {
            clear_and(&mut data, x, 0);
            clear_and(&mut data, x, size - 1);
        }
        CursorShape {
            kind: CursorShapeKind::Monochrome,
            width: size,
            height: size * 2,
            pitch,
            hotspot_x: mid_x,
            hotspot_y: size / 2,
            data,
        }
    }

    #[test]
    fn scale_cursor_passthrough_on_zero_or_near_unity_ratio() {
        let mut s = shape(
            CursorShapeKind::Color,
            32,
            32,
            32 * 4,
            vec![0xAA; 32 * 32 * 4],
        );
        s.hotspot_x = 10;
        s.hotspot_y = 14;
        // Zero dimensions pass through untouched.
        assert_eq!(scale_cursor_shape(&s, 0, 1080, 1920, 1080), s);
        assert_eq!(scale_cursor_shape(&s, 1920, 0, 1920, 1080), s);
        assert_eq!(scale_cursor_shape(&s, 1920, 1080, 0, 1080), s);
        assert_eq!(scale_cursor_shape(&s, 1920, 1080, 1920, 0), s);
        // Exact 1:1 passes through losslessly.
        assert_eq!(scale_cursor_shape(&s, 1920, 1080, 1920, 1080), s);
        // Within 3% deadband passes through losslessly.
        assert_eq!(scale_cursor_shape(&s, 1920, 1080, 1900, 1069), s);
    }

    #[test]
    fn scale_cursor_monochrome_preserves_1px_ibeam_and_hotspot() {
        let ibeam = monochrome_ibeam(64);
        assert_eq!(ibeam.validate(), Ok(()));

        // 3072x1920 -> 1920x1080 (uniform scale = min(0.625, 0.5625) = 0.5625 => 36x36)
        let scaled_a = scale_cursor_shape(&ibeam, 3072, 1920, 1920, 1080);
        assert_eq!(scaled_a.validate(), Ok(()));
        assert_eq!(scaled_a.kind, CursorShapeKind::Monochrome);
        assert_eq!((scaled_a.width, scaled_a.logical_height()), (36, 36));
        assert_eq!(scaled_a.height, 72);
        assert_eq!((scaled_a.hotspot_x, scaled_a.hotspot_y), (18, 18));
        assert!(normalize_cursor_shape(&scaled_a).is_ok());

        // Every destination row must still contain an inverted XOR=1 I-beam stem pixel!
        let plane = scaled_a.pitch as usize * scaled_a.logical_height() as usize;
        for y in 0..scaled_a.logical_height() {
            let xor_row = &scaled_a.data[plane + y as usize * scaled_a.pitch as usize
                ..plane + (y as usize + 1) * scaled_a.pitch as usize];
            assert!(
                xor_row.iter().any(|&b| b != 0),
                "1px I-beam stem disappeared on row {y}"
            );
        }
        // Top and bottom rows must preserve opaque AND=0 serif pixels.
        for row_idx in [0usize, (scaled_a.logical_height() - 1) as usize] {
            let and_row = &scaled_a.data
                [row_idx * scaled_a.pitch as usize..(row_idx + 1) * scaled_a.pitch as usize];
            assert!(
                and_row.iter().any(|&b| b != 0xFF),
                "serif AND=0 pixel disappeared on row {row_idx}"
            );
        }

        // 2560x1440 -> 1280x720 (exact 0.5x)
        let scaled_b = scale_cursor_shape(&ibeam, 2560, 1440, 1280, 720);
        assert_eq!(scaled_b.validate(), Ok(()));
        assert_eq!((scaled_b.width, scaled_b.logical_height()), (32, 32));
        assert_eq!((scaled_b.hotspot_x, scaled_b.hotspot_y), (16, 16));
        let plane_b = scaled_b.pitch as usize * scaled_b.logical_height() as usize;
        for y in 0..scaled_b.logical_height() {
            let xor_row = &scaled_b.data[plane_b + y as usize * scaled_b.pitch as usize
                ..plane_b + (y as usize + 1) * scaled_b.pitch as usize];
            assert!(
                xor_row.iter().any(|&b| b != 0),
                "1px I-beam disappeared at 0.5x on row {y}"
            );
        }
    }

    #[test]
    fn scale_cursor_masked_color_preserves_binary_mask_semantics() {
        let size = 64u32;
        let mut data = vec![0u8; (size * size * 4) as usize];
        // Left half: opaque replace (alpha = 0x00, bright white RGB).
        // Right half: XOR mask (alpha = 0xFF, cyan XOR or transparent black).
        for y in 0..size {
            for x in 0..size {
                let idx = ((y * size + x) * 4) as usize;
                if x < size / 2 {
                    data[idx..idx + 4].copy_from_slice(&[250, 240, 230, 0x00]);
                } else if y < size / 2 {
                    data[idx..idx + 4].copy_from_slice(&[255, 255, 0, 0xFF]);
                } else {
                    data[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0xFF]);
                }
            }
        }
        let mut src = shape(CursorShapeKind::MaskedColor, size, size, size * 4, data);
        src.hotspot_x = 16;
        src.hotspot_y = 48;

        for ((hw, hh, dw, dh), (ew, eh), (ehx, ehy)) in [
            ((3072, 1920, 1920, 1080), (36, 36), (9, 27)),
            ((2560, 1440, 1280, 720), (32, 32), (8, 24)),
        ] {
            let scaled = scale_cursor_shape(&src, hw, hh, dw, dh);
            assert_eq!(scaled.validate(), Ok(()));
            assert_eq!(scaled.kind, CursorShapeKind::MaskedColor);
            assert_eq!((scaled.width, scaled.height), (ew, eh));
            assert_eq!((scaled.hotspot_x, scaled.hotspot_y), (ehx, ehy));
            assert!(normalize_cursor_shape(&scaled).is_ok());
            // Every pixel alpha must strictly be 0x00 or 0xFF (zero dirty blended alpha).
            let mut saw_opaque = false;
            let mut saw_xor = false;
            for px in scaled.data.chunks_exact(4) {
                assert!(
                    px[3] == 0x00 || px[3] == 0xFF,
                    "masked color produced invalid alpha {}",
                    px[3]
                );
                if px[3] == 0x00 {
                    assert_eq!(&px[..3], &[250, 240, 230]);
                    saw_opaque = true;
                } else {
                    saw_xor = true;
                }
            }
            assert!(saw_opaque && saw_xor);
        }
    }

    #[test]
    fn scale_cursor_color_uses_premultiplied_alpha_without_dark_fringe() {
        let size = 64u32;
        let mut data = vec![0u8; (size * size * 4) as usize];
        // Upper-left quadrant: pure white opaque `[255, 255, 255, 255]`.
        // Elsewhere: fully transparent `[0, 0, 0, 0]` (with garbage RGB in one area to ensure alpha=0 is ignored).
        for y in 0..size {
            for x in 0..size {
                let idx = ((y * size + x) * 4) as usize;
                if x < 31 && y < 31 {
                    data[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
                } else {
                    data[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        let mut src = shape(CursorShapeKind::Color, size, size, size * 4, data);
        src.hotspot_x = 16;
        src.hotspot_y = 32;

        for ((hw, hh, dw, dh), (ew, eh), (ehx, ehy)) in [
            ((3072, 1920, 1920, 1080), (36, 36), (9, 18)),
            ((2560, 1440, 1280, 720), (32, 32), (8, 16)),
        ] {
            let scaled = scale_cursor_shape(&src, hw, hh, dw, dh);
            assert_eq!(scaled.validate(), Ok(()));
            assert_eq!(scaled.kind, CursorShapeKind::Color);
            assert_eq!((scaled.width, scaled.height), (ew, eh));
            assert_eq!((scaled.hotspot_x, scaled.hotspot_y), (ehx, ehy));
            assert!(normalize_cursor_shape(&scaled).is_ok());

            let mut saw_partial_alpha = false;
            let mut saw_transparent = false;
            for px in scaled.data.chunks_exact(4) {
                if px[3] == 0 {
                    assert_eq!(px, &[0, 0, 0, 0], "transparent pixel must stay zeroed");
                    saw_transparent = true;
                } else {
                    // Unpremultiplied white adjacent to transparent must remain pure white (no black halo!).
                    assert_eq!(
                        &px[..3],
                        &[255, 255, 255],
                        "premultiplied box filter must not darken white edges: {px:?}"
                    );
                    if px[3] < 255 {
                        saw_partial_alpha = true;
                    }
                }
            }
            assert!(saw_partial_alpha, "expected antialiased edge pixels");
            assert!(saw_transparent, "expected transparent background pixels");
        }
    }

    #[test]
    fn scale_cursor_clamps_dimensions_and_hotspot_bounds() {
        let mut tiny = shape(CursorShapeKind::Color, 4, 4, 16, vec![255; 64]);
        tiny.hotspot_x = 3;
        tiny.hotspot_y = 3;
        let down = scale_cursor_shape(&tiny, 4000, 4000, 100, 100);
        assert_eq!(down.validate(), Ok(()));
        // Cursors smaller than 16px clamp at their own source dimension (4x4).
        assert_eq!((down.width, down.height), (4, 4));
        assert_eq!((down.hotspot_x, down.hotspot_y), (3, 3));

        let mut medium = shape(CursorShapeKind::Color, 64, 64, 64 * 4, vec![255; 64 * 64 * 4]);
        medium.hotspot_x = 32;
        medium.hotspot_y = 32;
        let clamped_min = scale_cursor_shape(&medium, 4000, 4000, 100, 100);
        assert_eq!(clamped_min.validate(), Ok(()));
        assert_eq!((clamped_min.width, clamped_min.height), (16, 16));
        assert_eq!((clamped_min.hotspot_x, clamped_min.hotspot_y), (8, 8));

        let mut large = shape(
            CursorShapeKind::Color,
            128,
            128,
            128 * 4,
            vec![255; 128 * 128 * 4],
        );
        large.hotspot_x = 127;
        large.hotspot_y = 127;
        let up = scale_cursor_shape(&large, 640, 480, 3840, 2160);
        assert_eq!(up.validate(), Ok(()));
        assert_eq!((up.width, up.height), (MAX_CURSOR_DIM, MAX_CURSOR_DIM));
        assert_eq!((up.hotspot_x, up.hotspot_y), (254, 254));
        assert!(up.hotspot_x < MAX_CURSOR_DIM && up.hotspot_y < MAX_CURSOR_DIM);
    }
}
