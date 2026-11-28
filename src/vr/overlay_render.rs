//! CPU rendering for native overlay notifications and the SteamVR Dashboard settings page.

#[cfg(test)]
#[path = "overlay_render_preview.rs"]
mod preview;

use super::{
    settings_page::{
        HitPart, HitRect, HitRegion, SettingId, SettingKind, SettingValue, SettingsPage,
        SettingsTab, SettingsValues,
    },
    supervisor::{RecoveryState, RecoveryStatus},
};
use crate::config::{schema, OverlayAnchor, OverlayMode};
use cosmic_text::{fontdb, Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache, Wrap};
use std::{
    cell::RefCell,
    ffi::OsString,
    fs, io,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::OnceLock,
};
use windows_sys::Win32::{
    Foundation::MAX_PATH,
    UI::Shell::{SHGetFolderPathW, CSIDL_FONTS, SHGFP_TYPE_CURRENT},
};

const WIDTH: u32 = 768;
pub const DASHBOARD_WIDTH: u32 = 1280;
pub const DASHBOARD_HEIGHT: u32 = 800;
pub const DASHBOARD_THUMBNAIL_SIZE: u32 = 256;
pub const DASHBOARD_CURSOR_SIZE: u32 = 32;

const PADDING: i32 = 22;
const MARGIN: f32 = 4.0;
// Matches the desktop theme's 7 px component radius.
const RADIUS: f32 = 7.0;
const LOGO_SIZE: i32 = 44;
const TEXT_LEFT: i32 = PADDING + LOGO_SIZE + 16;
const TITLE: Metrics = Metrics::new(34.0, 42.0);
const BODY: Metrics = Metrics::new(28.0, 34.0);
const TITLE_CHARS: usize = 256;
const BODY_CHARS: usize = 512;
/// Discord names (at most 32 characters) wrap to two lines; the third is headroom.
const TITLE_LINES: usize = 3;
const BODY_LINES: usize = 5;
// Notification surface and text match the dark palette in desktop/src/theme.rs.
const BACKGROUND: [u8; 3] = [0x19, 0x19, 0x19];
const GLYPH_CACHE_LIMIT: usize = 1024;

// Dark theme tokens aligned with desktop/src/theme.rs.
const DASH_CANVAS: [u8; 4] = [0x10, 0x10, 0x10, 255];
const DASH_SURFACE: [u8; 4] = [0x19, 0x19, 0x19, 255];
const DASH_HOVER: [u8; 4] = [0x25, 0x25, 0x25, 255];
const DASH_LINE: [u8; 4] = [0x30, 0x30, 0x30, 255];
const DASH_CONTROL: [u8; 4] = [0x2d, 0x2d, 0x2d, 255];
const DASH_BLUE: [u8; 4] = [0x8a, 0xaa, 0xff, 255];
const DASH_BRAND: [u8; 4] = [0x35, 0x64, 0xdf, 255];
const DASH_BRAND_EDGE: [u8; 4] = [0x50, 0x78, 0xe4, 255];
const DASH_GOOD: [u8; 4] = [0x8b, 0xcb, 0xa9, 255];
const DASH_ERROR_BG: [u8; 4] = [0x3d, 0x1c, 0x1e, 255];
const DASH_ERROR_EDGE: [u8; 4] = [0xe5, 0x73, 0x73, 255];
const DASH_WARN_BG: [u8; 4] = [0x3a, 0x2e, 0x14, 255];
const DASH_WARN_EDGE: [u8; 4] = [0xf0, 0xc3, 0x6d, 255];

const DASH_TEXT: Color = Color::rgb(0xed, 0xed, 0xed);
const DASH_MUTED: Color = Color::rgb(0xaa, 0xaa, 0xaa);
const DASH_ON_ACCENT: Color = Color::rgb(0x11, 0x11, 0x11);
const DASH_ERROR_TEXT: Color = Color::rgb(0xff, 0xb4, 0xb4);
const DASH_WARN_TEXT: Color = Color::rgb(0xff, 0xe0, 0x99);

const DASH_PAD_X: f32 = 24.0;
const DASH_HEADER_Y: f32 = 16.0;
const DASH_HEADER_H: f32 = 56.0;
const DASH_TAB_Y: f32 = 80.0;
const DASH_TAB_H: f32 = 46.0;
const DASH_TAB_GAP: f32 = 16.0;
const DASH_TAB_W: f32 = 400.0;
const DASH_CONTENT_Y: f32 = 138.0;
const DASH_SECTION_H: f32 = 24.0;
const DASH_SECTION_BOTTOM_GAP: f32 = 6.0;
const DASH_SECTION_TOP_GAP: f32 = 12.0;
const DASH_COL_GAP: f32 = 16.0;
const DASH_COL_W: f32 = 608.0;
const DASH_ROW_H: f32 = 82.0;
const DASH_ROW_GAP: f32 = 10.0;
const DASH_CTRL_H: f32 = 52.0;
const DASH_CTRL_RIGHT_PAD: f32 = 20.0;
const DASH_STEPPER_BTN_W: f32 = 64.0;
const DASH_STEPPER_DEC_OFFSET: f32 = 324.0;
const DASH_STEPPER_INC_OFFSET: f32 = 524.0;
const DASH_CHOICE_BTN_W: f32 = 50.0;
const DASH_CHOICE_DEC_OFFSET: f32 = 218.0;
const DASH_CHOICE_PILL_OFFSET: f32 = 274.0;
const DASH_CHOICE_PILL_W: f32 = 258.0;
const DASH_CHOICE_INC_OFFSET: f32 = 538.0;
const DASH_TOGGLE_PILL_W: f32 = 148.0;
const DASH_ACTION_PILL_W: f32 = 188.0;
const DASH_PC_Y: f32 = 676.0;
const DASH_PC_H: f32 = 108.0;
const DASH_CARD_RADIUS: f32 = 12.0;
const DASH_BTN_RADIUS: f32 = 10.0;

const DASH_HEADER_METRICS: Metrics = Metrics::new(26.0, 32.0);
const DASH_SECTION_METRICS: Metrics = Metrics::new(18.0, 22.0);
const DASH_LABEL_METRICS: Metrics = Metrics::new(22.0, 28.0);
const DASH_VALUE_METRICS: Metrics = Metrics::new(20.0, 26.0);
const DASH_STATUS_METRICS: Metrics = Metrics::new(17.0, 22.0);
const DASH_NOTE_METRICS: Metrics = Metrics::new(14.0, 18.0);
const DASH_CHOICE_METRICS: Metrics = Metrics::new(17.0, 22.0);

const APP_ICON_PNG: &[u8] = include_bytes!("../../desktop/assets/icons/icon.png");

static APP_ICON_SOURCE: OnceLock<RgbaFrame> = OnceLock::new();
static APP_ICON_THUMBNAIL: OnceLock<RgbaFrame> = OnceLock::new();
static APP_ICON_NOTIFICATION_LOGO: OnceLock<RgbaFrame> = OnceLock::new();

thread_local! {
    static DASHBOARD_FONTS: RefCell<Option<Option<OverlayFonts>>> = const { RefCell::new(None) };
}

/// Font data read once from the Windows Fonts folder.
pub struct OverlayFonts {
    system: FontSystem,
    cache: SwashCache,
    dashboard_cache: DashboardPanelCache,
}

impl OverlayFonts {
    /// Load a system typeface and, when available, Segoe UI Emoji.
    ///
    /// # Errors
    ///
    /// Returns an error if the system font directory or every fallback typeface is unusable.
    pub fn load_windows() -> io::Result<Self> {
        let mut path = [0u16; MAX_PATH as usize];
        // SAFETY: the output buffer has MAX_PATH elements. Null selects the current user.
        let result = unsafe {
            SHGetFolderPathW(
                null_mut(),
                CSIDL_FONTS as i32,
                null_mut(),
                SHGFP_TYPE_CURRENT as u32,
                path.as_mut_ptr(),
            )
        };
        if result < 0 {
            return Err(io::Error::other(format!(
                "Windows Fonts folder lookup failed (HRESULT {result:#010x})"
            )));
        }
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Self::load_from(&PathBuf::from(OsString::from_wide(&path[..end])))
    }

    fn load_from(directory: &Path) -> io::Result<Self> {
        if !directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows Fonts folder must be an absolute path",
            ));
        }
        let mut db = fontdb::Database::new();
        let mut fallback_error = None;
        for (filename, family) in [
            ("YuGothR.ttc", "Yu Gothic"),
            ("meiryo.ttc", "Meiryo"),
            ("segoeui.ttf", "Segoe UI"),
        ] {
            match read_font(directory, filename)
                .and_then(|bytes| add_typeface(&mut db, filename, family, bytes))
            {
                Ok(()) => {
                    if filename == "YuGothR.ttc" {
                        if let Ok(bytes) = read_font(directory, "YuGothB.ttc") {
                            db.load_font_data(bytes);
                        }
                    }
                    db.set_sans_serif_family(family);
                    fallback_error = None;
                    break;
                }
                Err(error) => fallback_error = Some(error),
            }
        }
        if let Some(error) = fallback_error {
            return Err(error);
        }
        let emoji_file = "seguiemj.ttf";
        if let Ok(bytes) = read_font(directory, emoji_file) {
            let _ = add_typeface(&mut db, emoji_file, "Segoe UI Emoji", bytes);
        }
        Ok(Self::new(db))
    }

    fn new(db: fontdb::Database) -> Self {
        Self {
            system: FontSystem::new_with_locale_and_db("ja-JP".into(), db),
            cache: SwashCache::new(),
            dashboard_cache: DashboardPanelCache::default(),
        }
    }

    /// Render the 1280×800 Dashboard settings page, reusing the cached unfocused base
    /// frame and composed pixel buffer when only focus changed.
    pub fn render_settings_page_cached(
        &mut self,
        page: &SettingsPage,
        regions: &[HitRegion],
    ) -> &RgbaFrame {
        let started = super::overlay_trace::start();
        let Self {
            system,
            cache,
            dashboard_cache,
        } = self;
        let (frame, cache_hit) = dashboard_cache.render(Some((system, cache)), page, regions);
        super::overlay_trace::log(|| {
            format!(
                "render_settings_page {}x{} cache_hit={cache_hit} elapsed_us={}",
                frame.width(),
                frame.height(),
                super::overlay_trace::elapsed(started)
            )
        });
        frame
    }

    #[cfg(test)]
    pub fn dashboard_render_stats(&self) -> DashboardRenderStats {
        self.dashboard_cache.stats()
    }
}

fn read_font(directory: &Path, filename: &str) -> io::Result<Vec<u8>> {
    font_read_result(fs::read(directory.join(filename)), filename)
}

fn font_read_result(result: io::Result<Vec<u8>>, filename: &str) -> io::Result<Vec<u8>> {
    result
        .map_err(|error| io::Error::new(error.kind(), format!("Windows font {filename}: {error}")))
}

fn add_typeface(
    db: &mut fontdb::Database,
    filename: &str,
    family: &str,
    data: Vec<u8>,
) -> io::Result<()> {
    db.load_font_data(data);
    let query = fontdb::Query {
        families: &[fontdb::Family::Name(family)],
        ..Default::default()
    };
    if db.query(&query).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Windows font {filename} does not contain a usable {family} face"),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct RoundedRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
}

/// Tightly packed, row-major RGBA8 pixels with straight alpha.
#[derive(Clone)]
pub struct RgbaFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    damage: Vec<HitRect>,
}

impl RgbaFrame {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn damage(&self) -> &[HitRect] {
        &self.damage
    }

    /// Fast 64-bit content hash over dimensions and RGBA pixels used to skip redundant uploads.
    pub fn content_hash(&self) -> u64 {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut hash = (u64::from(self.width) << 32) | u64::from(self.height);
        let (chunks, tail) = self.pixels.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_le_bytes(*chunk);
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        }
        if !tail.is_empty() {
            let mut last = [0u8; 8];
            last[..tail.len()].copy_from_slice(tail);
            let word = u64::from_le_bytes(last);
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        }
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
        hash ^= hash >> 33;
        hash
    }

    fn reset_solid(&mut self, color: [u8; 4]) {
        let (rgba, _) = self.pixels.as_chunks_mut::<4>();
        rgba.fill(color);
    }

    fn fill_solid_rect(&mut self, rect: HitRect, color: [u8; 4]) {
        let x0 = (rect.x.floor() as i32).max(0) as usize;
        let y0 = (rect.y.floor() as i32).max(0) as usize;
        let x1 = ((rect.x + rect.width).ceil() as i32).clamp(0, self.width as i32) as usize;
        let y1 = ((rect.y + rect.height).ceil() as i32).clamp(0, self.height as i32) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let width = self.width as usize;
        let (rgba, _) = self.pixels.as_chunks_mut::<4>();
        for y in y0..y1 {
            let row = y * width;
            rgba[row + x0..row + x1].fill(color);
        }
    }

    fn copy_rect_from(&mut self, src: &RgbaFrame, rect: HitRect) {
        debug_assert_eq!((self.width, self.height), (src.width, src.height));
        let x0 = (rect.x.floor() as i32).max(0) as usize;
        let y0 = (rect.y.floor() as i32).max(0) as usize;
        let x1 = ((rect.x + rect.width).ceil() as i32).clamp(0, self.width as i32) as usize;
        let y1 = ((rect.y + rect.height).ceil() as i32).clamp(0, self.height as i32) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = (self.width as usize) * 4;
        let b0 = x0 * 4;
        let b1 = x1 * 4;
        for y in y0..y1 {
            let row = y * stride;
            self.pixels[row + b0..row + b1].copy_from_slice(&src.pixels[row + b0..row + b1]);
        }
    }

    #[cfg(test)]
    pub(super) fn test_frame(red: u8) -> Self {
        let mut frame = Self::rounded_background(80);
        frame.pixels[(40 * WIDTH as usize + 40) * 4] = red;
        frame
    }

    fn blank(width: u32, height: u32, color: [u8; 4]) -> Self {
        let mut pixels = vec![0; (width as usize) * (height as usize) * 4];
        if color != [0, 0, 0, 0] {
            let (rgba, _) = pixels.as_chunks_mut::<4>();
            for pixel in rgba {
                *pixel = color;
            }
        }
        Self {
            width,
            height,
            pixels,
            damage: Vec::new(),
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height || src[3] == 0 {
            return;
        }
        let offset = ((y as u32 * self.width + x as u32) * 4) as usize;
        let sa = u32::from(src[3]);
        if sa == 255 {
            self.pixels[offset..offset + 4].copy_from_slice(&src);
            return;
        }
        let da = u32::from(self.pixels[offset + 3]);
        let inv_sa = 255 - sa;
        let out_a = sa + (da * inv_sa + 127) / 255;
        if out_a == 0 {
            return;
        }
        let denom = out_a * 255;
        for i in 0..3 {
            let s = u32::from(src[i]);
            let d = u32::from(self.pixels[offset + i]);
            let num = s * sa * 255 + d * da * inv_sa;
            self.pixels[offset + i] = ((num + denom / 2) / denom).min(255) as u8;
        }
        self.pixels[offset + 3] = out_a.min(255) as u8;
    }

    fn blit_alpha(&mut self, dst_x: i32, dst_y: i32, src: &RgbaFrame) {
        let (src_pixels, _) = src.pixels.as_chunks::<4>();
        for sy in 0..src.height {
            let row = (sy * src.width) as usize;
            for sx in 0..src.width {
                self.blend_pixel(
                    dst_x + sx as i32,
                    dst_y + sy as i32,
                    src_pixels[row + sx as usize],
                );
            }
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn blend_rounded_fill_pixel(
        &mut self,
        px_i: i32,
        py_i: i32,
        cx: f32,
        hx: f32,
        r: f32,
        qy: f32,
        color: [u8; 4],
    ) {
        let px = px_i as f32 + 0.5;
        let qx = (px - cx).abs() - (hx - r);
        let dist = if qx > 0.0 && qy > 0.0 {
            qx.hypot(qy)
        } else {
            qx.max(qy)
        } - r;
        let coverage = (0.5 - dist).clamp(0.0, 1.0);
        let alpha = (f32::from(color[3]) * coverage).round() as u8;
        if alpha != 0 {
            self.blend_pixel(px_i, py_i, [color[0], color[1], color[2], alpha]);
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn blend_rounded_stroke_pixel(
        &mut self,
        px_i: i32,
        py_i: i32,
        cx: f32,
        hx: f32,
        r: f32,
        qy: f32,
        thickness: f32,
        color: [u8; 4],
    ) {
        let px = px_i as f32 + 0.5;
        let qx = (px - cx).abs() - (hx - r);
        let dist = if qx > 0.0 && qy > 0.0 {
            qx.hypot(qy)
        } else {
            qx.max(qy)
        } - r;
        let outer = (0.5 - dist).clamp(0.0, 1.0);
        let inner = (0.5 - (dist + thickness)).clamp(0.0, 1.0);
        let coverage = (outer - inner).clamp(0.0, 1.0);
        let alpha = (f32::from(color[3]) * coverage).round() as u8;
        if alpha != 0 {
            self.blend_pixel(px_i, py_i, [color[0], color[1], color[2], alpha]);
        }
    }

    fn fill_rounded_rect(&mut self, rect: RoundedRect, color: [u8; 4]) {
        let RoundedRect { x, y, w, h, radius } = rect;
        if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 || color[3] == 0 {
            return;
        }
        let max_radius = (w * 0.5).min(h * 0.5);
        let r = if radius.is_finite() {
            radius.clamp(0.0, max_radius)
        } else {
            0.0
        };
        let hx = w * 0.5;
        let hy = h * 0.5;
        let cx = x + hx;
        let cy = y + hy;
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(self.width as i32);
        let y1 = ((y + h).ceil() as i32).min(self.height as i32);
        // Interior span where qx <= 0, qy <= 0, and dist <= -0.5 => coverage == 1.0 exactly.
        let fill_limit = (r - 0.5).min(0.0);
        let half_solid_x = hx - r + fill_limit;
        let half_solid_y = hy - r + fill_limit;
        let (solid_x0, solid_x1) = if half_solid_x > 0.0 {
            let s0 = ((cx - half_solid_x).ceil() as i32).clamp(x0, x1);
            let s1 = ((cx + half_solid_x).floor() as i32).clamp(s0, x1);
            (s0, s1)
        } else {
            (x0, x0)
        };
        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let qy = (py - cy).abs() - (hy - r);
            if half_solid_y > 0.0 && (py - cy).abs() <= half_solid_y && solid_x0 < solid_x1 {
                for px_i in x0..solid_x0 {
                    self.blend_rounded_fill_pixel(px_i, py_i, cx, hx, r, qy, color);
                }
                if color[3] == 255 {
                    let row = (py_i as u32 * self.width) as usize;
                    let (rgba, _) = self.pixels.as_chunks_mut::<4>();
                    rgba[row + solid_x0 as usize..row + solid_x1 as usize].fill(color);
                } else {
                    for px_i in solid_x0..solid_x1 {
                        self.blend_pixel(px_i, py_i, color);
                    }
                }
                for px_i in solid_x1..x1 {
                    self.blend_rounded_fill_pixel(px_i, py_i, cx, hx, r, qy, color);
                }
            } else {
                for px_i in x0..x1 {
                    self.blend_rounded_fill_pixel(px_i, py_i, cx, hx, r, qy, color);
                }
            }
        }
    }

    fn stroke_rounded_rect(&mut self, rect: RoundedRect, thickness: f32, color: [u8; 4]) {
        let RoundedRect { x, y, w, h, radius } = rect;
        if !w.is_finite()
            || !h.is_finite()
            || !thickness.is_finite()
            || w <= 0.0
            || h <= 0.0
            || thickness <= 0.0
            || color[3] == 0
        {
            return;
        }
        let max_radius = (w * 0.5).min(h * 0.5);
        let r = if radius.is_finite() {
            radius.clamp(0.0, max_radius)
        } else {
            0.0
        };
        let hx = w * 0.5;
        let hy = h * 0.5;
        let cx = x + hx;
        let cy = y + hy;
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(self.width as i32);
        let y1 = ((y + h).ceil() as i32).min(self.height as i32);
        // Hollow interior span where qx <= 0, qy <= 0, and dist + thickness <= -0.5 => coverage == 0.
        let inner_limit = (r - thickness - 0.5).min(0.0);
        let half_hollow_x = hx - r + inner_limit;
        let half_hollow_y = hy - r + inner_limit;
        let (hollow_x0, hollow_x1) = if half_hollow_x > 0.0 {
            let h0 = ((cx - half_hollow_x).ceil() as i32).clamp(x0, x1);
            let h1 = ((cx + half_hollow_x).floor() as i32).clamp(h0, x1);
            (h0, h1)
        } else {
            (x0, x0)
        };
        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let qy = (py - cy).abs() - (hy - r);
            if half_hollow_y > 0.0 && (py - cy).abs() <= half_hollow_y && hollow_x0 < hollow_x1 {
                for px_i in x0..hollow_x0 {
                    self.blend_rounded_stroke_pixel(px_i, py_i, cx, hx, r, qy, thickness, color);
                }
                for px_i in hollow_x1..x1 {
                    self.blend_rounded_stroke_pixel(px_i, py_i, cx, hx, r, qy, thickness, color);
                }
            } else {
                for px_i in x0..x1 {
                    self.blend_rounded_stroke_pixel(px_i, py_i, cx, hx, r, qy, thickness, color);
                }
            }
        }
    }

    fn rounded_background(height: u32) -> Self {
        let mut pixels = vec![0; (WIDTH * height * 4) as usize];
        let corner = MARGIN + RADIUS;
        let (rgba, _) = pixels.as_chunks_mut::<4>();
        for (y, row) in rgba.chunks_mut(WIDTH as usize).enumerate() {
            let y = y as f32 + 0.5;
            let dy = y - y.clamp(corner, height as f32 - corner);
            for (x, pixel) in row.iter_mut().enumerate() {
                let x = x as f32 + 0.5;
                let dx = x - x.clamp(corner, WIDTH as f32 - corner);
                let alpha = ((RADIUS + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0) * 255.0) as u8;
                if alpha != 0 {
                    *pixel = [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], alpha];
                }
            }
        }
        Self {
            width: WIDTH,
            height,
            pixels,
            damage: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        fonts: &mut FontSystem,
        cache: &mut SwashCache,
        layout: &Buffer,
        lines: usize,
        top: i32,
        left: i32,
        color: Color,
    ) {
        let bottom = top + (lines as f32 * layout.metrics().line_height) as i32;
        let frame_width = self.width;
        for run in layout.layout_runs().take(lines) {
            for glyph in run.glyphs {
                let glyph = glyph.physical((left as f32, 0.0), 1.0);
                let baseline = top + run.line_y as i32 + glyph.y;
                cache.with_pixels(fonts, glyph.cache_key, color, |x, y, glyph_color| {
                    let (x, y) = (x + glyph.x, y + baseline);
                    if (left..frame_width as i32 - PADDING).contains(&x)
                        && (top..bottom).contains(&y)
                    {
                        let offset = ((y as u32 * frame_width + x as u32) * 4) as usize;
                        let (r, g, b, a) = glyph_color.as_rgba_tuple();
                        let alpha = u16::from(a);
                        // Text is clipped to the fully opaque interior of the panel.
                        for (dst, src) in self.pixels[offset..offset + 3].iter_mut().zip([r, g, b])
                        {
                            *dst =
                                ((u16::from(src) * alpha + u16::from(*dst) * (255 - alpha) + 127)
                                    / 255) as u8;
                        }
                    }
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_in_rect(
        &mut self,
        fonts: &mut FontSystem,
        cache: &mut SwashCache,
        text: &str,
        metrics: Metrics,
        color: Color,
        rect: (i32, i32, i32, i32),
        center_x: bool,
        max_lines: usize,
        char_limit: usize,
    ) {
        let (left, top, width, height) = rect;
        if width <= 0 || height <= 0 || text.is_empty() {
            return;
        }
        let text = bounded_text(text, char_limit);
        let mut buffer = Buffer::new_empty(metrics);
        buffer.set_wrap(fonts, Wrap::WordOrGlyph);
        buffer.set_size(fonts, Some(width as f32), None);
        buffer.set_text(fonts, &text, &Attrs::new(), Shaping::Advanced, None);

        let line_count = buffer.layout_runs().take(max_lines).count();
        if line_count == 0 {
            return;
        }
        let total_text_h = (line_count as f32 * metrics.line_height) as i32;
        let start_y = top + (height - total_text_h).max(0) / 2;
        let right = left + width;
        let bottom = top + height;

        if center_x && line_count == 1 {
            let mut pixels = Vec::new();
            let mut min_x = i32::MAX;
            let mut max_x = i32::MIN;
            for run in buffer.layout_runs().take(1) {
                for glyph in run.glyphs {
                    let glyph = glyph.physical((0.0, 0.0), 1.0);
                    let baseline = start_y + run.line_y as i32 + glyph.y;
                    cache.with_pixels(fonts, glyph.cache_key, color, |x, y, glyph_color| {
                        let (r, g, b, a) = glyph_color.as_rgba_tuple();
                        if a == 0 {
                            return;
                        }
                        let px = x + glyph.x;
                        let py = y + baseline;
                        min_x = min_x.min(px);
                        max_x = max_x.max(px);
                        pixels.push((px, py, [r, g, b, a]));
                    });
                }
            }
            if min_x <= max_x {
                let content_w = max_x - min_x + 1;
                let shift_x = left + (width - content_w) / 2 - min_x;
                for (px, py, rgba) in pixels {
                    let x = px + shift_x;
                    if (left..right).contains(&x) && (top..bottom).contains(&py) {
                        self.blend_pixel(x, py, rgba);
                    }
                }
            }
            return;
        }

        for run in buffer.layout_runs().take(max_lines) {
            for glyph in run.glyphs {
                let glyph = glyph.physical((left as f32, 0.0), 1.0);
                let baseline = start_y + run.line_y as i32 + glyph.y;
                cache.with_pixels(fonts, glyph.cache_key, color, |x, y, glyph_color| {
                    let (x, y) = (x + glyph.x, y + baseline);
                    if (left..right).contains(&x) && (top..bottom).contains(&y) {
                        let (r, g, b, a) = glyph_color.as_rgba_tuple();
                        self.blend_pixel(x, y, [r, g, b, a]);
                    }
                });
            }
        }
    }
}

/// Render a notification using preloaded fonts. Output is at most 768 × 340 pixels.
///
/// The title wraps to at most three lines and the body to at most five.
pub fn render_notification(fonts: &mut OverlayFonts, title: &str, body: &str) -> RgbaFrame {
    render_notification_with_avatar(fonts, title, body, None)
}

pub fn render_notification_with_avatar(
    fonts: &mut OverlayFonts,
    title: &str,
    body: &str,
    avatar: Option<&[u8]>,
) -> RgbaFrame {
    let started = super::overlay_trace::start();
    let OverlayFonts { system, cache, .. } = fonts;
    let title = layout_text(system, title, TITLE, TITLE_CHARS, fontdb::Weight::BOLD);
    let body_layout = layout_text(system, body, BODY, BODY_CHARS, fontdb::Weight::NORMAL);
    let body_lines = if body.is_empty() {
        0
    } else {
        body_layout.layout_runs().take(BODY_LINES).count()
    };
    let title_lines = title.layout_runs().take(TITLE_LINES).count().max(1);
    let body_top = PADDING + (TITLE.line_height * title_lines as f32) as i32;
    let height = body_top + (body_lines as f32 * BODY.line_height) as i32 + PADDING;
    let mut frame = RgbaFrame::rounded_background(height as u32);
    frame.stroke_rounded_rect(
        RoundedRect {
            x: MARGIN,
            y: MARGIN,
            w: WIDTH as f32 - 2.0 * MARGIN,
            h: height as f32 - 2.0 * MARGIN,
            radius: RADIUS,
        },
        1.0,
        DASH_LINE,
    );
    let decoded = avatar.and_then(decode_avatar);
    if let Some(icon) = decoded {
        let icon = downscale_area_average_fit(&icon, LOGO_SIZE as u32, LOGO_SIZE as u32);
        let center = (LOGO_SIZE as f32 - 1.0) / 2.0;
        for y in 0..LOGO_SIZE {
            for x in 0..LOGO_SIZE {
                let dx = x as f32 - center;
                let dy = y as f32 - center;
                // One pixel of coverage at the rim smooths the circle's edge.
                let coverage = (LOGO_SIZE as f32 / 2.0 + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    let index = ((y * LOGO_SIZE + x) * 4) as usize;
                    let p = &icon.pixels()[index..index + 4];
                    let alpha = (f32::from(p[3]) * coverage).round() as u8;
                    frame.blend_pixel(PADDING + x, PADDING + y, [p[0], p[1], p[2], alpha]);
                }
            }
        }
    } else {
        frame.blit_alpha(PADDING, PADDING, app_icon_notification_logo());
    }
    frame.draw_text(
        system,
        cache,
        &title,
        title_lines,
        PADDING,
        TEXT_LEFT,
        DASH_TEXT,
    );
    frame.draw_text(
        system,
        cache,
        &body_layout,
        body_lines,
        body_top,
        TEXT_LEFT,
        DASH_MUTED,
    );
    if cache.image_cache.len() > GLYPH_CACHE_LIMIT {
        cache.image_cache.clear();
    }
    super::overlay_trace::log(|| {
        format!(
            "render_notification {}x{} elapsed_us={}",
            frame.width(),
            frame.height(),
            super::overlay_trace::elapsed(started)
        )
    });
    frame
}

fn decode_avatar(bytes: &[u8]) -> Option<RgbaFrame> {
    let mut decoder = png::Decoder::new(io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    if reader.info().width == 0
        || reader.info().height == 0
        || reader.info().width > 256
        || reader.info().height > 256
    {
        return None;
    }
    let mut raw = vec![
        0;
        reader
            .output_buffer_size()
            .filter(|n| *n <= 256 * 256 * 4)?
    ];
    let info = reader.next_frame(&mut raw).ok()?;
    let data = &raw[..info.buffer_size()];
    let pixels = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|v| [*v, *v, *v, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some(RgbaFrame {
        width: info.width,
        height: info.height,
        pixels,
        damage: Vec::new(),
    })
}

/// Compute interactive hit regions for every visible setting on the 1280×800 Dashboard canvas.
pub fn dashboard_hit_regions(page: &SettingsPage) -> Vec<HitRegion> {
    let mut regions = Vec::new();
    for (tab_index, tab) in SettingsTab::ALL.into_iter().enumerate() {
        if let Some(first_item) = page.tab_items(tab).into_iter().next() {
            regions.push(HitRegion {
                item: first_item,
                part: HitPart::SelectTab(tab),
                rect: dashboard_tab_rect(tab_index),
            });
        }
    }
    let layout = dashboard_tab_layout(&page.active_tab_items());
    for (item, card) in layout.cards {
        let ctrl_y = dashboard_control_y(page, item, card);
        match item.spec().kind {
            SettingKind::Stepper => {
                regions.push(HitRegion {
                    item,
                    part: HitPart::Decrement,
                    rect: HitRect {
                        x: card.x + DASH_STEPPER_DEC_OFFSET,
                        y: ctrl_y,
                        width: DASH_STEPPER_BTN_W,
                        height: DASH_CTRL_H,
                    },
                });
                regions.push(HitRegion {
                    item,
                    part: HitPart::Increment,
                    rect: HitRect {
                        x: card.x + DASH_STEPPER_INC_OFFSET,
                        y: ctrl_y,
                        width: DASH_STEPPER_BTN_W,
                        height: DASH_CTRL_H,
                    },
                });
                regions.push(HitRegion {
                    item,
                    part: HitPart::Activate,
                    rect: HitRect {
                        x: card.x,
                        y: card.y,
                        width: DASH_STEPPER_DEC_OFFSET - 6.0,
                        height: card.height,
                    },
                });
            }
            SettingKind::Choice => {
                regions.push(HitRegion {
                    item,
                    part: HitPart::Decrement,
                    rect: HitRect {
                        x: card.x + DASH_CHOICE_DEC_OFFSET,
                        y: ctrl_y,
                        width: DASH_CHOICE_BTN_W,
                        height: DASH_CTRL_H,
                    },
                });
                regions.push(HitRegion {
                    item,
                    part: HitPart::Increment,
                    rect: HitRect {
                        x: card.x + DASH_CHOICE_INC_OFFSET,
                        y: ctrl_y,
                        width: DASH_CHOICE_BTN_W,
                        height: DASH_CTRL_H,
                    },
                });
                regions.push(HitRegion {
                    item,
                    part: HitPart::Activate,
                    rect: HitRect {
                        x: card.x + DASH_CHOICE_PILL_OFFSET,
                        y: ctrl_y,
                        width: DASH_CHOICE_PILL_W,
                        height: DASH_CTRL_H,
                    },
                });
                regions.push(HitRegion {
                    item,
                    part: HitPart::Activate,
                    rect: HitRect {
                        x: card.x,
                        y: card.y,
                        width: DASH_CHOICE_DEC_OFFSET - 6.0,
                        height: card.height,
                    },
                });
            }
            SettingKind::Toggle | SettingKind::Action => {
                regions.push(HitRegion {
                    item,
                    part: HitPart::Activate,
                    rect: card,
                });
            }
        }
    }
    regions
}

/// Render the VR Dashboard settings page into a 1280×800 RGBA8 frame using lazily loaded system fonts.
pub fn render_settings_page(page: &SettingsPage, regions: &[HitRegion]) -> RgbaFrame {
    DASHBOARD_FONTS.with(|slot| {
        let mut guard = slot.borrow_mut();
        let fonts = guard.get_or_insert_with(|| OverlayFonts::load_windows().ok());
        if let Some(fonts) = fonts.as_mut() {
            fonts.render_settings_page_cached(page, regions).clone()
        } else {
            let started = super::overlay_trace::start();
            let frame = render_settings_page_full(None, page, regions);
            super::overlay_trace::log(|| {
                format!(
                    "render_settings_page {}x{} cache_hit=false elapsed_us={}",
                    frame.width(),
                    frame.height(),
                    super::overlay_trace::elapsed(started)
                )
            });
            frame
        }
    })
}

/// Render the VR Dashboard settings page using caller-owned preloaded fonts.
pub fn render_settings_page_with_fonts(
    fonts: &mut OverlayFonts,
    page: &SettingsPage,
    regions: &[HitRegion],
) -> RgbaFrame {
    fonts.render_settings_page_cached(page, regions).clone()
}

fn decode_png_rgba(bytes: &[u8]) -> RgbaFrame {
    let mut decoder = png::Decoder::new(io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .expect("embedded desktop app icon PNG header must be valid");
    let buffer_size = reader
        .output_buffer_size()
        .expect("embedded desktop app icon PNG buffer size overflow");
    let mut raw = vec![0u8; buffer_size];
    let info = reader
        .next_frame(&mut raw)
        .expect("embedded desktop app icon PNG frame must decode");
    let data = &raw[..info.buffer_size()];
    let pixels = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for rgb in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for ga in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => {
            unreachable!("png::Transformations::EXPAND decodes indexed PNGs")
        }
    };
    RgbaFrame {
        width: info.width,
        height: info.height,
        pixels,
        damage: Vec::new(),
    }
}

/// Area-average (box filter) resize preserving aspect ratio and premultiplied alpha.
fn downscale_area_average_fit(src: &RgbaFrame, dst_w: u32, dst_h: u32) -> RgbaFrame {
    let mut out = RgbaFrame::blank(dst_w, dst_h, [0, 0, 0, 0]);
    if src.width == 0 || src.height == 0 || dst_w == 0 || dst_h == 0 {
        return out;
    }
    let scale =
        (f64::from(dst_w) / f64::from(src.width)).min(f64::from(dst_h) / f64::from(src.height));
    let fit_w = ((f64::from(src.width) * scale).round() as u32).clamp(1, dst_w);
    let fit_h = ((f64::from(src.height) * scale).round() as u32).clamp(1, dst_h);
    let offset_x = (dst_w - fit_w) / 2;
    let offset_y = (dst_h - fit_h) / 2;

    let (src_pixels, _) = src.pixels.as_chunks::<4>();
    let (dst_pixels, _) = out.pixels.as_chunks_mut::<4>();
    let x_ratio = f64::from(src.width) / f64::from(fit_w);
    let y_ratio = f64::from(src.height) / f64::from(fit_h);

    for dy in 0..fit_h {
        let sy0 = f64::from(dy) * y_ratio;
        let sy1 = f64::from(dy + 1) * y_ratio;
        let y_start = (sy0.floor() as u32).min(src.height);
        let y_end = (sy1.ceil() as u32).min(src.height);
        let dst_row = ((dy + offset_y) * dst_w + offset_x) as usize;
        for dx in 0..fit_w {
            let sx0 = f64::from(dx) * x_ratio;
            let sx1 = f64::from(dx + 1) * x_ratio;
            let x_start = (sx0.floor() as u32).min(src.width);
            let x_end = (sx1.ceil() as u32).min(src.width);

            let mut sum_w = 0.0f64;
            let mut sum_a = 0.0f64;
            let mut sum_r = 0.0f64;
            let mut sum_g = 0.0f64;
            let mut sum_b = 0.0f64;

            for sy in y_start..y_end {
                let wy = (sy1.min(f64::from(sy + 1)) - sy0.max(f64::from(sy))).max(0.0);
                if wy == 0.0 {
                    continue;
                }
                let src_row = (sy * src.width) as usize;
                for sx in x_start..x_end {
                    let wx = (sx1.min(f64::from(sx + 1)) - sx0.max(f64::from(sx))).max(0.0);
                    let w = wx * wy;
                    if w == 0.0 {
                        continue;
                    }
                    let px = src_pixels[src_row + sx as usize];
                    let a = f64::from(px[3]) / 255.0;
                    let aw = a * w;
                    sum_w += w;
                    sum_a += aw;
                    sum_r += f64::from(px[0]) * aw;
                    sum_g += f64::from(px[1]) * aw;
                    sum_b += f64::from(px[2]) * aw;
                }
            }

            if sum_w > 0.0 && sum_a > 0.0 {
                let out_a = ((sum_a / sum_w) * 255.0).round().clamp(0.0, 255.0) as u8;
                if out_a != 0 {
                    let r = (sum_r / sum_a).round().clamp(0.0, 255.0) as u8;
                    let g = (sum_g / sum_a).round().clamp(0.0, 255.0) as u8;
                    let b = (sum_b / sum_a).round().clamp(0.0, 255.0) as u8;
                    dst_pixels[dst_row + dx as usize] = [r, g, b, out_a];
                }
            }
        }
    }
    out
}

fn app_icon_source() -> &'static RgbaFrame {
    APP_ICON_SOURCE.get_or_init(|| decode_png_rgba(APP_ICON_PNG))
}

fn app_icon_thumbnail() -> &'static RgbaFrame {
    APP_ICON_THUMBNAIL.get_or_init(|| {
        downscale_area_average_fit(
            app_icon_source(),
            DASHBOARD_THUMBNAIL_SIZE,
            DASHBOARD_THUMBNAIL_SIZE,
        )
    })
}

fn app_icon_notification_logo() -> &'static RgbaFrame {
    APP_ICON_NOTIFICATION_LOGO.get_or_init(|| {
        downscale_area_average_fit(app_icon_source(), LOGO_SIZE as u32, LOGO_SIZE as u32)
    })
}

/// Render a 256×256 SteamVR Dashboard tab thumbnail for DiToVR from the desktop app icon.
pub fn render_dashboard_thumbnail(_fonts: Option<&mut OverlayFonts>) -> RgbaFrame {
    app_icon_thumbnail().clone()
}

/// Render a 32x32 anti-aliased pointer dot (dark core, accent ring, white rim)
/// uploaded once to the Dashboard cursor overlay.
pub fn render_dashboard_cursor_dot() -> RgbaFrame {
    let size = DASHBOARD_CURSOR_SIZE;
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let center = (size as f32 - 1.0) * 0.5;
    let core_radius = 9.0_f32;
    let accent_radius = 11.6_f32;
    let rim_radius = 14.5_f32;
    let aa = 1.1_f32;

    let white = [255.0_f32, 255.0, 255.0];
    let accent = [
        DASH_BLUE[0] as f32,
        DASH_BLUE[1] as f32,
        DASH_BLUE[2] as f32,
    ];
    let rim = [
        DASH_CANVAS[0] as f32,
        DASH_CANVAS[1] as f32,
        DASH_CANVAS[2] as f32,
    ];

    let smoothstep = |edge0: f32, edge1: f32, x: f32| -> f32 {
        let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let mix_rgb = |a: [f32; 3], b: [f32; 3], t: f32| -> [f32; 3] {
        [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]
    };

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let alpha = 1.0 - smoothstep(rim_radius - aa * 0.5, rim_radius + aa * 0.5, dist);
            if alpha <= 0.0 {
                continue;
            }
            let t_accent = smoothstep(core_radius - aa * 0.5, core_radius + aa * 0.5, dist);
            let t_rim = smoothstep(accent_radius - aa * 0.5, accent_radius + aa * 0.5, dist);
            let rgb = mix_rgb(mix_rgb(rim, accent, t_accent), white, t_rim);
            let idx = ((y * size + x) * 4) as usize;
            pixels[idx] = rgb[0].round().clamp(0.0, 255.0) as u8;
            pixels[idx + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
            pixels[idx + 2] = rgb[2].round().clamp(0.0, 255.0) as u8;
            pixels[idx + 3] = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    RgbaFrame {
        width: size,
        height: size,
        pixels,
        damage: Vec::new(),
    }
}

fn dashboard_tab_rect(tab_index: usize) -> HitRect {
    HitRect {
        x: DASH_PAD_X + tab_index as f32 * (DASH_TAB_W + DASH_TAB_GAP),
        y: DASH_TAB_Y,
        width: DASH_TAB_W,
        height: DASH_TAB_H,
    }
}

struct DashboardTabLayout {
    sections: Vec<(f32, &'static str)>,
    cards: Vec<(SettingId, HitRect)>,
}

fn dashboard_tab_layout(items: &[SettingId]) -> DashboardTabLayout {
    let mut sections = Vec::new();
    let mut cards = Vec::with_capacity(items.len());
    let mut y = DASH_CONTENT_Y;
    let mut index = 0;
    // The overlay tab has six rows after adding the preview action.
    let row_height = if items.contains(&SettingId::PreviewOverlay) {
        76.0
    } else {
        DASH_ROW_H
    };

    while index < items.len() {
        let label = items[index].section_label();
        if !sections.is_empty() {
            y += DASH_SECTION_TOP_GAP;
        }
        sections.push((y, label));
        y += DASH_SECTION_H + DASH_SECTION_BOTTOM_GAP;

        let mut in_section = 0usize;
        while index < items.len() && items[index].section_label() == label {
            let col = (in_section % 2) as f32;
            let row = (in_section / 2) as f32;
            cards.push((
                items[index],
                HitRect {
                    x: DASH_PAD_X + col * (DASH_COL_W + DASH_COL_GAP),
                    y: y + row * (row_height + DASH_ROW_GAP),
                    width: DASH_COL_W,
                    height: row_height,
                },
            ));
            in_section += 1;
            index += 1;
        }
        let rows = in_section.div_ceil(2) as f32;
        y += rows * row_height + (rows - 1.0).max(0.0) * DASH_ROW_GAP;
    }

    DashboardTabLayout { sections, cards }
}

fn dashboard_control_y(page: &SettingsPage, item: SettingId, card: HitRect) -> f32 {
    if item == SettingId::NotificationSoundOnly && page.sound_only_disabled_reason().is_some() {
        card.y + 6.0
    } else {
        card.y + (card.height - DASH_CTRL_H) * 0.5
    }
}

fn dashboard_label_width(kind: SettingKind) -> i32 {
    match kind {
        SettingKind::Choice => 192,
        SettingKind::Stepper => 296,
        SettingKind::Toggle => 408,
        SettingKind::Action => 368,
    }
}

fn find_region(regions: &[HitRegion], item: SettingId, part: HitPart) -> Option<HitRect> {
    regions
        .iter()
        .find(|region| region.item == item && region.part == part)
        .map(|region| region.rect)
}

#[derive(Clone, Debug, PartialEq)]
struct StaticPageKey {
    values: SettingsValues,
    dirty: bool,
    recovery_status: RecoveryStatus,
    active_tab: SettingsTab,
    last_error: Option<String>,
    last_warning: Option<String>,
    regions: Vec<HitRegion>,
    has_fonts: bool,
}

impl StaticPageKey {
    fn from_page(page: &SettingsPage, active_regions: &[HitRegion], has_fonts: bool) -> Self {
        Self {
            values: page.values.clone(),
            dirty: page.is_dirty(),
            recovery_status: page.recovery_status,
            active_tab: page.active_tab(),
            last_error: page.last_error.clone(),
            last_warning: page.last_warning.clone(),
            regions: active_regions.to_vec(),
            has_fonts,
        }
    }

    fn matches(&self, page: &SettingsPage, active_regions: &[HitRegion], has_fonts: bool) -> bool {
        self.values == page.values
            && self.dirty == page.is_dirty()
            && self.recovery_status == page.recovery_status
            && self.active_tab == page.active_tab()
            && self.last_error == page.last_error
            && self.last_warning == page.last_warning
            && self.has_fonts == has_fonts
            && self.regions.as_slice() == active_regions
    }
}

/// Counters tracking Dashboard base-layer rebuilds vs. incremental focus cache hits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DashboardRenderStats {
    pub base_renders: usize,
    pub focus_cache_hits: usize,
    pub unchanged_cache_hits: usize,
}

/// Caches the static unfocused Dashboard canvas and a reusable composed frame so focus-only
/// updates only restore the previous card, update the status pill, and redraw one card.
#[derive(Default)]
pub struct DashboardPanelCache {
    key: Option<StaticPageKey>,
    tab_layout: Option<DashboardTabLayout>,
    base: Option<RgbaFrame>,
    composed: Option<RgbaFrame>,
    composed_focus: Option<SettingId>,
    damage: Vec<HitRect>,
    stats: DashboardRenderStats,
}

impl DashboardPanelCache {
    /// Regions changed by the most recent render. An empty slice means no pixels changed.
    /// A transport that misses an upload must refresh the entire frame before using these again.
    pub fn damage(&self) -> &[HitRect] {
        &self.damage
    }

    #[cfg(test)]
    pub fn stats(&self) -> DashboardRenderStats {
        self.stats
    }

    fn render(
        &mut self,
        mut fonts: Option<(&mut FontSystem, &mut SwashCache)>,
        page: &SettingsPage,
        regions: &[HitRegion],
    ) -> (&RgbaFrame, bool) {
        self.damage.clear();
        let fallback_regions = if regions.is_empty() {
            Some(dashboard_hit_regions(page))
        } else {
            None
        };
        let active_regions = fallback_regions.as_deref().unwrap_or(regions);
        let has_fonts = fonts.is_some();

        let static_hit = self
            .key
            .as_ref()
            .is_some_and(|cached| cached.matches(page, active_regions, has_fonts));

        let cache_hit = if static_hit {
            if let (Some(base), Some(composed), Some(tab_layout)) = (
                self.base.as_ref(),
                self.composed.as_mut(),
                self.tab_layout.as_ref(),
            ) {
                if self.composed_focus == Some(page.focused()) {
                    self.stats.unchanged_cache_hits += 1;
                } else {
                    self.stats.focus_cache_hits += 1;

                    if let Some(prev_item) = self.composed_focus {
                        if let Some((_, prev_card)) =
                            tab_layout.cards.iter().find(|(id, _)| *id == prev_item)
                        {
                            composed.copy_rect_from(base, *prev_card);
                            self.damage.push(*prev_card);
                        }
                    }

                    if page.last_error.is_none() && page.last_warning.is_none() {
                        composed.copy_rect_from(base, dashboard_status_hit_rect());
                        draw_status_pill(composed, fonts.as_mut(), page);
                        self.damage.push(dashboard_status_hit_rect());
                    }

                    if let Some((_, new_card)) = tab_layout
                        .cards
                        .iter()
                        .find(|(id, _)| *id == page.focused())
                    {
                        self.damage.push(*new_card);
                        composed.fill_solid_rect(*new_card, DASH_CANVAS);
                        draw_setting_card(
                            composed,
                            fonts.as_mut(),
                            page,
                            active_regions,
                            page.focused(),
                            *new_card,
                            true,
                        );
                    }

                    self.composed_focus = Some(page.focused());
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        if !cache_hit {
            self.damage.push(HitRect {
                x: 0.0,
                y: 0.0,
                width: DASHBOARD_WIDTH as f32,
                height: DASHBOARD_HEIGHT as f32,
            });
            self.stats.base_renders += 1;
            let tab_layout = dashboard_tab_layout(&page.active_tab_items());
            let base = self.base.get_or_insert_with(|| {
                RgbaFrame::blank(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, DASH_CANVAS)
            });
            render_settings_base_into(base, fonts.as_mut(), page, active_regions, &tab_layout);

            let composed = self.composed.get_or_insert_with(|| {
                RgbaFrame::blank(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, DASH_CANVAS)
            });
            composed.pixels.copy_from_slice(&base.pixels);
            draw_status_pill(composed, fonts.as_mut(), page);
            if let Some((_, focused_card)) = tab_layout
                .cards
                .iter()
                .find(|(id, _)| *id == page.focused())
            {
                composed.fill_solid_rect(*focused_card, DASH_CANVAS);
                draw_setting_card(
                    composed,
                    fonts.as_mut(),
                    page,
                    active_regions,
                    page.focused(),
                    *focused_card,
                    true,
                );
            }

            self.key = Some(StaticPageKey::from_page(page, active_regions, has_fonts));
            self.tab_layout = Some(tab_layout);
            self.composed_focus = Some(page.focused());
        }
        trim_glyph_cache(fonts);

        self.composed
            .as_mut()
            .expect("cached composed frame")
            .damage
            .clone_from(&self.damage);

        (
            self.composed.as_ref().expect("cached composed frame"),
            cache_hit,
        )
    }
}

fn trim_glyph_cache(fonts: Option<(&mut FontSystem, &mut SwashCache)>) {
    if let Some((_, cache)) = fonts {
        if cache.image_cache.len() > GLYPH_CACHE_LIMIT {
            cache.image_cache.clear();
        }
    }
}

fn dashboard_status_hit_rect() -> HitRect {
    let header_w = DASHBOARD_WIDTH as f32 - 2.0 * DASH_PAD_X;
    HitRect {
        x: DASH_PAD_X + 388.0,
        y: DASH_HEADER_Y + 8.0,
        width: header_w - 404.0,
        height: DASH_HEADER_H - 16.0,
    }
}

fn draw_status_pill(
    frame: &mut RgbaFrame,
    fonts: Option<&mut (&mut FontSystem, &mut SwashCache)>,
    page: &SettingsPage,
) {
    // Header right: error > warning > live recovery status pill.
    let status = dashboard_status_hit_rect();
    let (status_bg, status_edge, status_color, status_text) = if let Some(err) = &page.last_error {
        (DASH_ERROR_BG, DASH_ERROR_EDGE, DASH_ERROR_TEXT, err.clone())
    } else if let Some(warn) = &page.last_warning {
        (DASH_WARN_BG, DASH_WARN_EDGE, DASH_WARN_TEXT, warn.clone())
    } else {
        let dirty = if page.is_dirty() {
            " · 反映待ち"
        } else {
            ""
        };
        (
            DASH_CONTROL,
            DASH_LINE,
            DASH_MUTED,
            format!(
                "{} · 自動復旧: {}{dirty}",
                page.focused().spec().description,
                format_recovery_state(page.recovery_status.state)
            ),
        )
    };
    let status_rect = RoundedRect {
        x: status.x,
        y: status.y,
        w: status.width,
        h: status.height,
        radius: 8.0,
    };
    frame.fill_rounded_rect(status_rect, status_bg);
    frame.stroke_rounded_rect(status_rect, 1.5, status_edge);
    if let Some((system, cache)) = fonts {
        frame.draw_text_in_rect(
            system,
            cache,
            &status_text,
            DASH_STATUS_METRICS,
            status_color,
            (
                status.x as i32 + 14,
                status.y as i32,
                status.width as i32 - 28,
                status.height as i32,
            ),
            false,
            1,
            96,
        );
    }
}

fn draw_setting_card(
    frame: &mut RgbaFrame,
    mut fonts: Option<&mut (&mut FontSystem, &mut SwashCache)>,
    page: &SettingsPage,
    active_regions: &[HitRegion],
    item: SettingId,
    card: HitRect,
    focused: bool,
) {
    let spec = item.spec();
    let card_bg = if focused { DASH_HOVER } else { DASH_SURFACE };
    let (border_color, border_width) = if focused {
        (DASH_BLUE, 3.0)
    } else {
        (DASH_LINE, 1.5)
    };
    let card_rect = RoundedRect {
        x: card.x,
        y: card.y,
        w: card.width,
        h: card.height,
        radius: DASH_CARD_RADIUS,
    };
    frame.fill_rounded_rect(card_rect, card_bg);
    frame.stroke_rounded_rect(card_rect, border_width, border_color);

    let sound_only_note = if item == SettingId::NotificationSoundOnly {
        page.sound_only_disabled_reason()
    } else {
        None
    };
    let ctrl_y = dashboard_control_y(page, item, card);

    if let Some((system, cache)) = fonts.as_deref_mut() {
        let label_width = dashboard_label_width(spec.kind);
        let (label_y, label_h) = if sound_only_note.is_some() {
            (ctrl_y as i32, DASH_CTRL_H as i32)
        } else {
            (card.y as i32, card.height as i32)
        };
        frame.draw_text_in_rect(
            system,
            cache,
            spec.label,
            DASH_LABEL_METRICS,
            DASH_TEXT,
            (card.x as i32 + 18, label_y, label_width, label_h),
            false,
            1,
            32,
        );
        if let Some(reason) = sound_only_note {
            frame.draw_text_in_rect(
                system,
                cache,
                reason,
                DASH_NOTE_METRICS,
                DASH_WARN_TEXT,
                (
                    card.x as i32 + 18,
                    card.y as i32 + 60,
                    card.width as i32 - 36,
                    18,
                ),
                false,
                1,
                64,
            );
        }
    }

    match spec.kind {
        SettingKind::Stepper => {
            let dec = find_region(active_regions, item, HitPart::Decrement).unwrap_or(HitRect {
                x: card.x + DASH_STEPPER_DEC_OFFSET,
                y: ctrl_y,
                width: DASH_STEPPER_BTN_W,
                height: DASH_CTRL_H,
            });
            let inc = find_region(active_regions, item, HitPart::Increment).unwrap_or(HitRect {
                x: card.x + DASH_STEPPER_INC_OFFSET,
                y: ctrl_y,
                width: DASH_STEPPER_BTN_W,
                height: DASH_CTRL_H,
            });
            let btn_edge = if focused { DASH_BLUE } else { DASH_LINE };
            for (btn, symbol) in [(dec, "−"), (inc, "+")] {
                let btn_rect = RoundedRect {
                    x: btn.x,
                    y: btn.y,
                    w: btn.width,
                    h: btn.height,
                    radius: DASH_BTN_RADIUS,
                };
                frame.fill_rounded_rect(btn_rect, DASH_CONTROL);
                frame.stroke_rounded_rect(btn_rect, 1.5, btn_edge);
                if let Some((system, cache)) = fonts.as_deref_mut() {
                    frame.draw_text_in_rect(
                        system,
                        cache,
                        symbol,
                        DASH_HEADER_METRICS,
                        DASH_TEXT,
                        (
                            btn.x as i32,
                            btn.y as i32,
                            btn.width as i32,
                            btn.height as i32,
                        ),
                        true,
                        1,
                        4,
                    );
                }
            }
            let value_text = format_setting_value(page, item);
            let val_left = (dec.x + dec.width + 4.0) as i32;
            let val_width = ((inc.x - 4.0) - (dec.x + dec.width + 4.0)).max(40.0) as i32;
            if let Some((system, cache)) = fonts.as_deref_mut() {
                frame.draw_text_in_rect(
                    system,
                    cache,
                    &value_text,
                    DASH_VALUE_METRICS,
                    DASH_TEXT,
                    (val_left, ctrl_y as i32, val_width, DASH_CTRL_H as i32),
                    true,
                    1,
                    24,
                );
            }
        }
        SettingKind::Choice => {
            let dec = find_region(active_regions, item, HitPart::Decrement).unwrap_or(HitRect {
                x: card.x + DASH_CHOICE_DEC_OFFSET,
                y: ctrl_y,
                width: DASH_CHOICE_BTN_W,
                height: DASH_CTRL_H,
            });
            let inc = find_region(active_regions, item, HitPart::Increment).unwrap_or(HitRect {
                x: card.x + DASH_CHOICE_INC_OFFSET,
                y: ctrl_y,
                width: DASH_CHOICE_BTN_W,
                height: DASH_CTRL_H,
            });
            let btn_edge = if focused { DASH_BLUE } else { DASH_LINE };
            for (btn, symbol) in [(dec, "<"), (inc, ">")] {
                let btn_rect = RoundedRect {
                    x: btn.x,
                    y: btn.y,
                    w: btn.width,
                    h: btn.height,
                    radius: DASH_BTN_RADIUS,
                };
                frame.fill_rounded_rect(btn_rect, DASH_CONTROL);
                frame.stroke_rounded_rect(btn_rect, 1.5, btn_edge);
                if let Some((system, cache)) = fonts.as_deref_mut() {
                    frame.draw_text_in_rect(
                        system,
                        cache,
                        symbol,
                        DASH_HEADER_METRICS,
                        DASH_TEXT,
                        (
                            btn.x as i32,
                            btn.y as i32,
                            btn.width as i32,
                            btn.height as i32,
                        ),
                        true,
                        1,
                        4,
                    );
                }
            }
            let pill_x = dec.x + dec.width + 6.0;
            let pill_w = (inc.x - 6.0 - pill_x).max(60.0);
            let pill_y = dec.y;
            let pill_h = dec.height;
            let pill_rect = RoundedRect {
                x: pill_x,
                y: pill_y,
                w: pill_w,
                h: pill_h,
                radius: DASH_BTN_RADIUS,
            };
            frame.fill_rounded_rect(pill_rect, DASH_BRAND);
            let value_text = format_setting_value(page, item);
            if let Some((system, cache)) = fonts.as_deref_mut() {
                frame.draw_text_in_rect(
                    system,
                    cache,
                    &value_text,
                    DASH_CHOICE_METRICS,
                    DASH_TEXT,
                    (pill_x as i32, pill_y as i32, pill_w as i32, pill_h as i32),
                    true,
                    1,
                    32,
                );
            }
        }
        SettingKind::Toggle => {
            let enabled = matches!(page.value_of(item), SettingValue::Bool(true));
            let pill_w = DASH_TOGGLE_PILL_W;
            let pill_h = DASH_CTRL_H;
            let pill_x = card.x + card.width - pill_w - DASH_CTRL_RIGHT_PAD;
            let pill_y = ctrl_y;
            let (fill, edge, text_color) = if enabled {
                (DASH_GOOD, DASH_GOOD, DASH_ON_ACCENT)
            } else {
                (DASH_CONTROL, DASH_LINE, DASH_MUTED)
            };
            let pill_rect = RoundedRect {
                x: pill_x,
                y: pill_y,
                w: pill_w,
                h: pill_h,
                radius: DASH_BTN_RADIUS,
            };
            frame.fill_rounded_rect(pill_rect, fill);
            frame.stroke_rounded_rect(pill_rect, 1.5, edge);
            let label = format_setting_value(page, item);
            if let Some((system, cache)) = fonts.as_deref_mut() {
                frame.draw_text_in_rect(
                    system,
                    cache,
                    &label,
                    DASH_VALUE_METRICS,
                    text_color,
                    (pill_x as i32, pill_y as i32, pill_w as i32, pill_h as i32),
                    true,
                    1,
                    16,
                );
            }
        }
        SettingKind::Action => {
            let pill_w = DASH_ACTION_PILL_W;
            let pill_h = DASH_CTRL_H;
            let pill_x = card.x + card.width - pill_w - DASH_CTRL_RIGHT_PAD;
            let pill_y = ctrl_y;
            let (fill, edge, text_color) = match item {
                SettingId::TestNotification => (DASH_BRAND, DASH_BRAND_EDGE, DASH_TEXT),
                SettingId::ResetDefaults => (DASH_CONTROL, DASH_ERROR_EDGE, DASH_ERROR_TEXT),
                _ => (DASH_CONTROL, DASH_LINE, DASH_TEXT),
            };
            let pill_rect = RoundedRect {
                x: pill_x,
                y: pill_y,
                w: pill_w,
                h: pill_h,
                radius: DASH_BTN_RADIUS,
            };
            frame.fill_rounded_rect(pill_rect, fill);
            frame.stroke_rounded_rect(pill_rect, 1.5, edge);
            let label = format_action_label(page, item);
            if let Some((system, cache)) = fonts {
                frame.draw_text_in_rect(
                    system,
                    cache,
                    label,
                    DASH_VALUE_METRICS,
                    text_color,
                    (pill_x as i32, pill_y as i32, pill_w as i32, pill_h as i32),
                    true,
                    1,
                    16,
                );
            }
        }
    }
}

fn render_settings_base_into(
    frame: &mut RgbaFrame,
    mut fonts: Option<&mut (&mut FontSystem, &mut SwashCache)>,
    page: &SettingsPage,
    active_regions: &[HitRegion],
    tab_layout: &DashboardTabLayout,
) {
    frame.reset_solid(DASH_CANVAS);

    // Header bar (fixed height so error/warning banners never shift hit targets).
    let header_w = DASHBOARD_WIDTH as f32 - 2.0 * DASH_PAD_X;
    let header_rect = RoundedRect {
        x: DASH_PAD_X,
        y: DASH_HEADER_Y,
        w: header_w,
        h: DASH_HEADER_H,
        radius: DASH_CARD_RADIUS,
    };
    let header_accent = RoundedRect {
        x: DASH_PAD_X + 16.0,
        y: DASH_HEADER_Y + 14.0,
        w: 8.0,
        h: 28.0,
        radius: 4.0,
    };
    frame.fill_rounded_rect(header_rect, DASH_SURFACE);
    frame.stroke_rounded_rect(header_rect, 1.5, DASH_LINE);
    frame.fill_rounded_rect(header_accent, DASH_BRAND);

    if let Some((system, cache)) = fonts.as_deref_mut() {
        frame.draw_text_in_rect(
            system,
            cache,
            "DiToVR  VR 設定",
            DASH_HEADER_METRICS,
            DASH_TEXT,
            (
                DASH_PAD_X as i32 + 36,
                DASH_HEADER_Y as i32,
                340,
                DASH_HEADER_H as i32,
            ),
            false,
            1,
            32,
        );
    }

    // Category tabs bar.
    for (tab_index, tab) in SettingsTab::ALL.into_iter().enumerate() {
        let tab_hit = dashboard_tab_rect(tab_index);
        let active = page.active_tab() == tab;
        let tab_rect = RoundedRect {
            x: tab_hit.x,
            y: tab_hit.y,
            w: tab_hit.width,
            h: tab_hit.height,
            radius: DASH_BTN_RADIUS,
        };
        let (fill, edge, edge_w, text_color) = if active {
            (DASH_BRAND, DASH_BLUE, 2.5, DASH_TEXT)
        } else {
            (DASH_SURFACE, DASH_LINE, 1.5, DASH_MUTED)
        };
        frame.fill_rounded_rect(tab_rect, fill);
        frame.stroke_rounded_rect(tab_rect, edge_w, edge);
        if let Some((system, cache)) = fonts.as_deref_mut() {
            frame.draw_text_in_rect(
                system,
                cache,
                tab.label(),
                DASH_VALUE_METRICS,
                text_color,
                (
                    tab_hit.x as i32,
                    tab_hit.y as i32,
                    tab_hit.width as i32,
                    tab_hit.height as i32,
                ),
                true,
                1,
                24,
            );
        }
    }

    // Section headers and unfocused setting cards for active tab.
    for &(section_y, section_label) in &tab_layout.sections {
        let bar = RoundedRect {
            x: DASH_PAD_X,
            y: section_y + 4.0,
            w: 4.0,
            h: 14.0,
            radius: 2.0,
        };
        let rule = RoundedRect {
            x: DASH_PAD_X,
            y: section_y + DASH_SECTION_H - 1.0,
            w: header_w,
            h: 1.0,
            radius: 0.0,
        };
        frame.fill_rounded_rect(bar, DASH_BLUE);
        frame.fill_rounded_rect(rule, DASH_LINE);
        if let Some((system, cache)) = fonts.as_deref_mut() {
            frame.draw_text_in_rect(
                system,
                cache,
                section_label,
                DASH_SECTION_METRICS,
                DASH_MUTED,
                (
                    DASH_PAD_X as i32 + 12,
                    section_y as i32,
                    320,
                    DASH_SECTION_H as i32 - 2,
                ),
                false,
                1,
                32,
            );
        }
    }

    for &(item, card) in &tab_layout.cards {
        draw_setting_card(
            frame,
            fonts.as_deref_mut(),
            page,
            active_regions,
            item,
            card,
            false,
        );
    }

    // Always-visible notice for settings that stay on PC DiToVR.
    let (pc_title, pc_summary, pc_reason) = SettingsPage::pc_only_settings_notice();
    let pc_w = DASHBOARD_WIDTH as f32 - 2.0 * DASH_PAD_X;
    let pc_rect = RoundedRect {
        x: DASH_PAD_X,
        y: DASH_PC_Y,
        w: pc_w,
        h: DASH_PC_H,
        radius: DASH_CARD_RADIUS,
    };
    let pc_accent = RoundedRect {
        x: DASH_PAD_X + 16.0,
        y: DASH_PC_Y + 14.0,
        w: 6.0,
        h: DASH_PC_H - 28.0,
        radius: 3.0,
    };
    frame.fill_rounded_rect(pc_rect, DASH_SURFACE);
    frame.stroke_rounded_rect(pc_rect, 1.5, DASH_LINE);
    frame.fill_rounded_rect(pc_accent, DASH_LINE);
    if let Some((system, cache)) = fonts {
        let text_x = DASH_PAD_X as i32 + 34;
        let text_w = pc_w as i32 - 52;
        frame.draw_text_in_rect(
            system,
            cache,
            pc_title,
            DASH_VALUE_METRICS,
            DASH_TEXT,
            (text_x, DASH_PC_Y as i32 + 10, text_w, 28),
            false,
            1,
            32,
        );
        frame.draw_text_in_rect(
            system,
            cache,
            pc_summary,
            DASH_STATUS_METRICS,
            DASH_TEXT,
            (text_x, DASH_PC_Y as i32 + 42, text_w, 26),
            false,
            1,
            96,
        );
        frame.draw_text_in_rect(
            system,
            cache,
            pc_reason,
            DASH_STATUS_METRICS,
            DASH_MUTED,
            (text_x, DASH_PC_Y as i32 + 72, text_w, 26),
            false,
            1,
            96,
        );
    }
}

fn render_settings_page_full(
    fonts: Option<&mut OverlayFonts>,
    page: &SettingsPage,
    regions: &[HitRegion],
) -> RgbaFrame {
    let fallback_regions = if regions.is_empty() {
        Some(dashboard_hit_regions(page))
    } else {
        None
    };
    let active_regions = fallback_regions.as_deref().unwrap_or(regions);
    let tab_layout = dashboard_tab_layout(&page.active_tab_items());
    let mut frame = RgbaFrame::blank(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, DASH_CANVAS);
    let mut font_pair = fonts.map(|f| (&mut f.system, &mut f.cache));
    render_settings_base_into(
        &mut frame,
        font_pair.as_mut(),
        page,
        active_regions,
        &tab_layout,
    );
    draw_status_pill(&mut frame, font_pair.as_mut(), page);
    if let Some((_, focused_card)) = tab_layout
        .cards
        .iter()
        .find(|(id, _)| *id == page.focused())
    {
        frame.fill_solid_rect(*focused_card, DASH_CANVAS);
        draw_setting_card(
            &mut frame,
            font_pair.as_mut(),
            page,
            active_regions,
            page.focused(),
            *focused_card,
            true,
        );
    }
    trim_glyph_cache(font_pair);
    frame
}

fn format_setting_value(page: &SettingsPage, item: SettingId) -> String {
    match item {
        SettingId::NotificationSoundOnly => {
            schema::notification_sound_only_label(page.values.notification_sound_only).into()
        }
        _ => match page.value_of(item) {
            SettingValue::Bool(true) => "ON".into(),
            SettingValue::Bool(false) => "OFF".into(),
            SettingValue::OverlayMode(mode) => format_overlay_mode(mode).into(),
            SettingValue::OverlayAnchor(anchor) => format_overlay_anchor(anchor).into(),
            SettingValue::Number(value) => match item {
                SettingId::OverlayX | SettingId::OverlayY | SettingId::OverlayZ => {
                    format!("{value:+.2} m")
                }
                SettingId::OverlayDistance | SettingId::OverlayWidth => format!("{value:.2} m"),
                SettingId::OverlayScale => format!("{value:.1}x"),
                SettingId::OverlayRotation => format!("{value:.0}°"),
                SettingId::OverlayOpacity => format!("{:.0}%", value * 100.0),
                SettingId::NotificationVolume => format!("{value:.0}%"),
                SettingId::NotificationTimeout | SettingId::RecoveryDelaySecs => {
                    format!("{value:.0} 秒")
                }
                SettingId::MaxTitleLength | SettingId::MaxContentLength => {
                    format!("{value:.0} 文字")
                }
                SettingId::RecoveryMaxRestarts => format!("{value:.0} 回"),
                _ => format!("{value:.2}"),
            },
            SettingValue::Action => format_action_label(page, item).into(),
        },
    }
}

const fn format_overlay_mode(mode: OverlayMode) -> &'static str {
    schema::overlay_mode_label(mode)
}

const fn format_overlay_anchor(anchor: OverlayAnchor) -> &'static str {
    schema::overlay_anchor_label(anchor)
}

const fn format_recovery_state(state: RecoveryState) -> &'static str {
    match state {
        RecoveryState::Disabled => "無効",
        RecoveryState::Idle => "待機",
        RecoveryState::Watching => "監視中",
        RecoveryState::Starting => "起動中",
        RecoveryState::Backoff => "再試行待ち",
        RecoveryState::Exhausted => "上限到達",
        RecoveryState::Paused => "一時停止",
        RecoveryState::WaitingSteamVr => "SteamVR待ち",
    }
}

const fn format_action_label(page: &SettingsPage, item: SettingId) -> &'static str {
    match item {
        SettingId::RecoveryPauseToggle => match page.recovery_status.state {
            RecoveryState::Paused | RecoveryState::Exhausted => "再開",
            _ => "一時停止",
        },
        SettingId::RecoveryRestart => "再起動",
        SettingId::TestNotification => "送信",
        SettingId::ResetDefaults => "リセット",
        _ => "実行",
    }
}

fn bounded_text(text: &str, limit: usize) -> std::borrow::Cow<'_, str> {
    use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text.into();
    };
    let mut cursor = GraphemeCursor::new(end, text.len(), true);
    let end = if cursor.is_boundary(text, 0).expect("complete text") {
        end
    } else {
        cursor
            .prev_boundary(text, 0)
            .expect("complete text")
            .unwrap_or(0)
    };
    let end = text[..end]
        .grapheme_indices(true)
        .rfind(|(_, cluster)| !cluster.chars().all(char::is_whitespace))
        .map_or(0, |(start, cluster)| start + cluster.len());
    format!("{}…", &text[..end]).into()
}

fn layout_text(
    fonts: &mut FontSystem,
    text: &str,
    metrics: Metrics,
    limit: usize,
    weight: fontdb::Weight,
) -> Buffer {
    let text = bounded_text(text, limit);
    let mut buffer = Buffer::new_empty(metrics);
    buffer.set_wrap(fonts, Wrap::WordOrGlyph);
    buffer.set_size(
        fonts,
        Some((WIDTH as i32 - TEXT_LEFT - PADDING) as f32),
        None,
    );
    buffer.set_text(
        fonts,
        &text,
        &Attrs::new().weight(weight),
        Shaping::Advanced,
        None,
    );
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_avatar_changes_only_icon_region_and_bad_png_falls_back() {
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 64, 64);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let mut data = vec![0u8; 64 * 64 * 4];
            for pixel in data.as_chunks_mut::<4>().0 {
                *pixel = [220, 70, 30, 255];
            }
            writer.write_image_data(&data).unwrap();
        }
        let default = render_notification_with_avatar(&mut fonts, "sample", "message", None);
        let valid =
            render_notification_with_avatar(&mut fonts, "sample", "message", Some(&encoded));
        let invalid =
            render_notification_with_avatar(&mut fonts, "sample", "message", Some(b"invalid"));
        assert_eq!(default.pixels(), invalid.pixels());
        assert_eq!(
            (default.width(), default.height()),
            (valid.width(), valid.height())
        );
        let mut changed = 0;
        for (index, (before, after)) in default
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(valid.pixels().as_chunks::<4>().0.iter())
            .enumerate()
        {
            if before != after {
                changed += 1;
                let x = index % WIDTH as usize;
                let y = index / WIDTH as usize;
                assert!((PADDING as usize..(PADDING + LOGO_SIZE) as usize).contains(&x));
                assert!((PADDING as usize..(PADDING + LOGO_SIZE) as usize).contains(&y));
            }
        }
        assert!(changed > 0);
        // The rim blends the icon with the card instead of switching in one step.
        let background =
            default.pixels()[((PADDING + LOGO_SIZE / 2) as usize * WIDTH as usize + 8) * 4];
        let partial = (PADDING..PADDING + LOGO_SIZE).any(|y| {
            (PADDING..PADDING + LOGO_SIZE).any(|x| {
                let red = valid.pixels()[(y as usize * WIDTH as usize + x as usize) * 4];
                red > background + 8 && red < 212
            })
        });
        assert!(partial);
    }

    #[test]
    #[ignore = "manual rendering benchmark"]
    fn benchmark_dashboard_real_fonts() {
        let mut fonts = OverlayFonts::load_windows().expect("Windows fonts");
        let base_page = SettingsPage::from_config(&crate::config::Config::default());
        let items = base_page.active_tab_items();
        let page_a = crate::vr::settings_page::focus_item(&base_page, items[0]).unwrap();
        let page_b = crate::vr::settings_page::focus_item(&base_page, items[1]).unwrap();
        let regions = dashboard_hit_regions(&page_a);

        let start = std::time::Instant::now();
        let _ = fonts.render_settings_page_cached(&page_a, &regions);
        println!("cold cached (1st render): {:?}", start.elapsed());

        let start = std::time::Instant::now();
        for i in 0..20 {
            let page = if i % 2 == 0 { &page_b } else { &page_a };
            let _ = fonts.render_settings_page_cached(page, &regions);
        }
        println!(
            "warm focus-only cached mean (20): {:?}",
            start.elapsed() / 20
        );
        println!("stats: {:?}", fonts.dashboard_render_stats());

        let start = std::time::Instant::now();
        for i in 0..10 {
            let page = if i % 2 == 0 { &page_b } else { &page_a };
            let _ = render_settings_page_full(Some(&mut fonts), page, &regions);
        }
        println!("warm full redraw mean (10): {:?}", start.elapsed() / 10);
    }

    #[test]
    fn notification_and_dashboard_share_desktop_dark_palette() {
        assert_eq!(BACKGROUND, [0x19, 0x19, 0x19]);
        assert_eq!(
            DASH_SURFACE,
            [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255]
        );
        assert_eq!(DASH_BLUE, [0x8a, 0xaa, 0xff, 255]);
        assert_eq!(DASH_TEXT.as_rgba_tuple(), (0xed, 0xed, 0xed, 255));
        assert_eq!(TITLE.font_size, 34.0);
        assert_eq!(BODY.font_size, 28.0);
    }

    #[test]
    fn text_limits_preserve_extended_grapheme_clusters() {
        assert_eq!(bounded_text("a👩‍💻b", 2), "a…");
        assert_eq!(bounded_text("a👩‍💻b", 3), "a…");
        assert_eq!(bounded_text("a👩‍💻b", 4), "a👩‍💻…");
        assert_eq!(bounded_text("ae\u{301}b", 2), "a…");
        assert_eq!(bounded_text("e\u{301}b", 1), "…");
        assert_eq!(bounded_text("e\u{301}", 2), "e\u{301}");
        assert_eq!(bounded_text("a\u{600} b", 3), "a\u{600} …");
    }

    #[test]
    fn rejects_relative_paths_missing_fonts_and_invalid_font_data() {
        let Err(error) = OverlayFonts::load_from(Path::new("Fonts")) else {
            panic!("relative path accepted");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let missing_directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let Err(error) = OverlayFonts::load_from(&missing_directory) else {
            panic!("missing fonts accepted");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let error =
            add_typeface(&mut fontdb::Database::new(), "font.ttf", "Font", Vec::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn japanese_wraps_and_reaches_the_rgba_buffer() {
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let japanese = "日本語の通知を折り返します。";
        let body = japanese.repeat(4);
        if ["Meiryo", "Yu Gothic"].iter().all(|family| {
            fonts
                .system
                .db()
                .query(&fontdb::Query {
                    families: &[fontdb::Family::Name(family)],
                    ..Default::default()
                })
                .is_none()
        }) {
            return;
        }
        let layout = layout_text(
            &mut fonts.system,
            &body,
            BODY,
            BODY_CHARS,
            fontdb::Weight::NORMAL,
        );
        assert!(layout.layout_runs().count() > 1);
        assert!(layout
            .layout_runs()
            .flat_map(|row| row.glyphs)
            .all(|glyph| glyph.glyph_id != 0));
        let frame = render_notification(&mut fonts, "通知", &body);
        assert!(frame.height() > 110);
        let rows = frame
            .pixels()
            .as_chunks::<4>()
            .0
            .as_chunks::<{ WIDTH as usize }>()
            .0
            .iter();
        assert!(rows
            .skip((PADDING as f32 + TITLE.line_height) as usize)
            .any(
                |row| row[TEXT_LEFT as usize..(WIDTH as i32 - PADDING) as usize]
                    .iter()
                    .any(|p| p[0] > 100)
            ));
    }

    #[test]
    fn notification_uses_desktop_brand_border_and_text_hierarchy() {
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let frame = render_notification(&mut fonts, "見出し", "日本語の本文");
        let pixels = frame.pixels().as_chunks::<4>().0;
        let logo_sample = pixels[(PADDING as usize + 6) * WIDTH as usize + PADDING as usize + 6];
        assert_eq!(logo_sample[3], 255);
        assert!(
            u16::from(logo_sample[2]) > u16::from(logo_sample[0]) + 80,
            "logo interior should come from the blue desktop icon gradient: {logo_sample:?}"
        );
        assert_eq!(
            pixels[MARGIN as usize * WIDTH as usize + WIDTH as usize / 2],
            DASH_LINE
        );
        let title_rows = &pixels[(PADDING as usize * WIDTH as usize)
            ..((PADDING as f32 + TITLE.line_height) as usize * WIDTH as usize)];
        let body_rows = &pixels[((PADDING as f32 + TITLE.line_height) as usize * WIDTH as usize)..];
        assert!(title_rows.contains(&[0xed, 0xed, 0xed, 255]));
        assert!(body_rows.contains(&[0xaa, 0xaa, 0xaa, 255]));
        let logo_has_white_stroke = (0..LOGO_SIZE as usize).any(|ly| {
            (0..LOGO_SIZE as usize).any(|lx| {
                let p = pixels[(PADDING as usize + ly) * WIDTH as usize + PADDING as usize + lx];
                p[3] == 255 && p[0] > 230 && p[1] > 230 && p[2] > 230
            })
        });
        assert!(logo_has_white_stroke, "VR mark is white");
        assert_eq!(RADIUS, 7.0);
    }

    #[test]
    fn cuts_off_characters_and_excess_rows() {
        assert_eq!(bounded_text("日🛠本", 2), "日🛠…");
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let five_lines = "一\n二\n三\n四\n五";
        let capped = render_notification(&mut fonts, "通知", five_lines);
        let longer = render_notification(&mut fonts, "通知", &format!("{five_lines}\n描画範囲外"));
        assert_eq!(capped.height(), 256);
        assert!(capped.pixels() == longer.pixels());
    }

    #[test]
    fn renders_emoji_with_rounded_transparent_corners_and_valid_dimensions() {
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let has_emoji = fonts
            .system
            .db()
            .query(&fontdb::Query {
                families: &[fontdb::Family::Name("Segoe UI Emoji")],
                ..Default::default()
            })
            .is_some();
        let frame = render_notification(&mut fonts, "", "🙂");
        assert_eq!(frame.width(), 768);
        assert_eq!(frame.height(), 120);
        assert_eq!(
            frame.pixels().len(),
            (frame.width() * frame.height() * 4) as usize
        );
        assert_eq!(&frame.pixels()[..4], &[0, 0, 0, 0]);
        assert_eq!(
            frame.pixels()[(4 * WIDTH * 4 + WIDTH * 2 + 3) as usize],
            255
        );
        let (pixels, _) = frame.pixels().as_chunks::<4>();
        assert!(pixels.iter().any(|p| p[3] > 0 && p[3] < 255));
        if has_emoji {
            assert!(pixels
                .iter()
                .any(|p| p[0] > 150 && p[1] > 100 && p[2] < 100));
        }
    }

    #[test]
    fn settings_page_renders_dashboard_dimensions_focus_and_japanese_pixels() {
        use super::super::settings_page::{move_focus, FocusDirection};
        use crate::config::Config;

        let page = SettingsPage::from_config(&Config::default());
        let regions = dashboard_hit_regions(&page);
        assert!(!regions.is_empty());

        let frame = render_settings_page(&page, &regions);
        assert_eq!(frame.width(), DASHBOARD_WIDTH);
        assert_eq!(frame.height(), DASHBOARD_HEIGHT);
        assert_eq!(
            frame.pixels().len(),
            (DASHBOARD_WIDTH * DASHBOARD_HEIGHT * 4) as usize
        );
        let (pixels, _) = frame.pixels().as_chunks::<4>();
        assert!(pixels.iter().any(|p| *p != DASH_CANVAS && p[3] == 255));
        assert!(pixels.contains(&DASH_BLUE));

        let next_page = move_focus(&page, FocusDirection::Next);
        let next_frame = render_settings_page(&next_page, &regions);
        assert_eq!(next_frame.width(), DASHBOARD_WIDTH);
        assert_eq!(next_frame.height(), DASHBOARD_HEIGHT);
        assert_ne!(frame.pixels(), next_frame.pixels());

        if let Ok(mut fonts) = OverlayFonts::load_windows() {
            let has_japanese_font = ["Meiryo", "Yu Gothic"].iter().any(|family| {
                fonts
                    .system
                    .db()
                    .query(&fontdb::Query {
                        families: &[fontdb::Family::Name(family)],
                        ..Default::default()
                    })
                    .is_some()
            });
            let rendered = render_settings_page_with_fonts(&mut fonts, &page, &regions);
            assert_eq!(rendered.width(), DASHBOARD_WIDTH);
            assert_eq!(rendered.height(), DASHBOARD_HEIGHT);
            if has_japanese_font {
                let header_end =
                    ((DASH_HEADER_Y + DASH_HEADER_H) as u32 * DASHBOARD_WIDTH * 4) as usize;
                let (header_pixels, _) = rendered.pixels()[..header_end].as_chunks::<4>();
                assert!(header_pixels
                    .iter()
                    .any(|p| p[0] > 180 && p[1] > 180 && p[2] > 180));
                let grid_start = (DASH_CONTENT_Y as u32 * DASHBOARD_WIDTH * 4) as usize;
                let (grid_pixels, _) = rendered.pixels()[grid_start..].as_chunks::<4>();
                assert!(grid_pixels
                    .iter()
                    .any(|p| p[0] > 180 && p[1] > 180 && p[2] > 180));
            }
        }
    }

    #[test]
    fn overlay_mode_labels_match_desktop_and_fit_choice_pill() {
        use crate::config::{Config, OverlayMode};

        let expected = [
            (OverlayMode::Xsoverlay, "XSOverlay（既定）"),
            (OverlayMode::Auto, "自動"),
            (OverlayMode::Native, "SteamVR 独自オーバーレイ"),
            (OverlayMode::Disabled, "無効"),
        ];
        for (mode, label) in expected {
            assert_eq!(format_overlay_mode(mode), label);
        }

        let mut fonts = OverlayFonts::load_windows().ok();
        for (mode, label) in expected {
            let page = super::super::settings_page::select_tab(
                &SettingsPage::from_config(&Config {
                    overlay_mode: mode,
                    ..Config::default()
                }),
                SettingsTab::Overlay,
            );
            let regions = dashboard_hit_regions(&page);
            let dec = find_region(&regions, SettingId::OverlayMode, HitPart::Decrement).unwrap();
            let inc = find_region(&regions, SettingId::OverlayMode, HitPart::Increment).unwrap();
            let pill_w = inc.x - 6.0 - (dec.x + dec.width + 6.0);
            let frame = render_settings_page(&page, &regions);
            assert_eq!(frame.width(), DASHBOARD_WIDTH);
            assert_eq!(frame.height(), DASHBOARD_HEIGHT);
            if let Some(fonts) = fonts.as_mut() {
                let mut buffer = Buffer::new_empty(DASH_CHOICE_METRICS);
                buffer.set_wrap(&mut fonts.system, Wrap::WordOrGlyph);
                buffer.set_size(&mut fonts.system, Some(pill_w), None);
                buffer.set_text(
                    &mut fonts.system,
                    label,
                    &Attrs::new(),
                    Shaping::Advanced,
                    None,
                );
                assert_eq!(
                    buffer.layout_runs().count(),
                    1,
                    "label '{label}' wrapped inside choice pill width {pill_w}"
                );
                let label_w = dashboard_label_width(SettingKind::Choice) as f32;
                let mut heading = Buffer::new_empty(DASH_LABEL_METRICS);
                heading.set_wrap(&mut fonts.system, Wrap::WordOrGlyph);
                heading.set_size(&mut fonts.system, Some(label_w), None);
                heading.set_text(
                    &mut fonts.system,
                    SettingId::OverlayMode.spec().label,
                    &Attrs::new(),
                    Shaping::Advanced,
                    None,
                );
                assert_eq!(
                    heading.layout_runs().count(),
                    1,
                    "OverlayMode heading wrapped inside choice label width {label_w}"
                );
            }
        }
    }

    #[test]
    fn settings_page_behavior_tab_and_dashboard_thumbnail_render() {
        use crate::config::Config;

        let behavior_page = super::super::settings_page::select_tab(
            &SettingsPage::from_config(&Config::default()),
            SettingsTab::Behavior,
        );
        let regions = dashboard_hit_regions(&behavior_page);
        assert_eq!(behavior_page.active_tab_items().len(), 7);
        let frame = render_settings_page(&behavior_page, &regions);
        assert_eq!(frame.width(), DASHBOARD_WIDTH);
        assert_eq!(frame.height(), DASHBOARD_HEIGHT);

        let mut fonts = OverlayFonts::load_windows().ok();
        let thumb = render_dashboard_thumbnail(fonts.as_mut());
        assert_eq!(thumb.width(), DASHBOARD_THUMBNAIL_SIZE);
        assert_eq!(thumb.height(), DASHBOARD_THUMBNAIL_SIZE);
        assert_eq!(
            thumb.pixels().len(),
            (DASHBOARD_THUMBNAIL_SIZE * DASHBOARD_THUMBNAIL_SIZE * 4) as usize
        );
        let (thumb_pixels, _) = thumb.pixels().as_chunks::<4>();
        assert_eq!(thumb_pixels[0][3], 0);
        assert!(thumb_pixels.iter().any(|p| p[3] == 255));
        assert!(thumb_pixels
            .iter()
            .any(|p| p[3] == 255 && u16::from(p[2]) > u16::from(p[0]) + 80));
        assert!(thumb_pixels
            .iter()
            .any(|p| p[3] == 255 && p[0] > 230 && p[1] > 230 && p[2] > 230));
    }

    #[test]
    fn all_cards_and_hit_regions_fit_within_dashboard_canvas_without_overlap() {
        use crate::config::Config;

        let base_page = SettingsPage::from_config(&Config::default());
        let visible = base_page.visible_items();
        assert_eq!(visible.len(), 25);
        assert_eq!(
            format_setting_value(&base_page, SettingId::OverlayDistance),
            "1.00 m"
        );
        assert_eq!(
            format_setting_value(&base_page, SettingId::NotificationVolume),
            "0%"
        );
        assert_eq!(
            format_setting_value(&base_page, SettingId::MaxTitleLength),
            "35 文字"
        );
        assert_eq!(
            format_setting_value(&base_page, SettingId::RecoveryMaxRestarts),
            "3 回"
        );
        assert!(DASH_PC_Y + DASH_PC_H <= DASHBOARD_HEIGHT as f32);

        let mut fonts = OverlayFonts::load_windows().ok();
        let mut covered = 0usize;
        for tab in SettingsTab::ALL {
            let page = super::super::settings_page::select_tab(&base_page, tab);
            let tab_items = page.active_tab_items();
            covered += tab_items.len();
            let layout = dashboard_tab_layout(&tab_items);
            assert!(
                !layout.sections.is_empty(),
                "tab {tab:?} needs section headers"
            );
            assert_eq!(layout.cards.len(), tab_items.len());
            for (section_y, _) in &layout.sections {
                assert!(*section_y >= DASH_CONTENT_Y);
                assert!(*section_y + DASH_SECTION_H <= DASH_PC_Y);
            }
            for (index, (item, card)) in layout.cards.iter().enumerate() {
                assert!(card.x >= 0.0 && card.y >= DASH_CONTENT_Y);
                assert!(
                    card.x + card.width <= DASHBOARD_WIDTH as f32,
                    "tab {tab:?} card {index} ({item:?}) overflows width"
                );
                assert!(
                    card.y + card.height <= DASH_PC_Y,
                    "tab {tab:?} card {index} ({item:?}) overlaps PC-only notice card"
                );
                for (_, other) in &layout.cards[index + 1..] {
                    let overlap_x = card.x < other.x + other.width && other.x < card.x + card.width;
                    let overlap_y =
                        card.y < other.y + other.height && other.y < card.y + card.height;
                    assert!(
                        !(overlap_x && overlap_y),
                        "tab {tab:?} cards overlap: {card:?} and {other:?}"
                    );
                }
                if let Some(fonts) = fonts.as_mut() {
                    let label_w = dashboard_label_width(item.spec().kind) as f32;
                    let mut buf = Buffer::new_empty(DASH_LABEL_METRICS);
                    buf.set_wrap(&mut fonts.system, Wrap::WordOrGlyph);
                    buf.set_size(&mut fonts.system, Some(label_w), None);
                    buf.set_text(
                        &mut fonts.system,
                        item.spec().label,
                        &Attrs::new(),
                        Shaping::Advanced,
                        None,
                    );
                    assert_eq!(
                        buf.layout_runs().count(),
                        1,
                        "label '{}' for {item:?} wrapped inside width {label_w}",
                        item.spec().label
                    );
                }
            }

            let regions = dashboard_hit_regions(&page);
            assert_eq!(
                regions
                    .iter()
                    .filter(|r| matches!(r.part, HitPart::SelectTab(_)))
                    .count(),
                SettingsTab::ALL.len()
            );
            for (i, a) in regions.iter().enumerate() {
                assert!(a.rect.x >= 0.0 && a.rect.y >= 0.0);
                assert!(a.rect.x + a.rect.width <= DASHBOARD_WIDTH as f32);
                assert!(a.rect.y + a.rect.height <= DASH_PC_Y);
                for b in &regions[i + 1..] {
                    let overlap_x =
                        a.rect.x < b.rect.x + b.rect.width && b.rect.x < a.rect.x + a.rect.width;
                    let overlap_y =
                        a.rect.y < b.rect.y + b.rect.height && b.rect.y < a.rect.y + a.rect.height;
                    assert!(
                        !(overlap_x && overlap_y),
                        "tab {tab:?} hit regions overlap: {:?} and {:?}",
                        a,
                        b
                    );
                }
            }
            let frame = render_settings_page(&page, &regions);
            assert_eq!(frame.width(), DASHBOARD_WIDTH);
            assert_eq!(frame.height(), DASHBOARD_HEIGHT);
        }
        assert_eq!(covered, visible.len());
    }

    #[test]
    fn dashboard_thumbnail_matches_desktop_icon_png_downscale() {
        let thumb = render_dashboard_thumbnail(None);
        assert_eq!(thumb.width(), DASHBOARD_THUMBNAIL_SIZE);
        assert_eq!(thumb.height(), DASHBOARD_THUMBNAIL_SIZE);
        assert_eq!(
            thumb.pixels().len(),
            (DASHBOARD_THUMBNAIL_SIZE * DASHBOARD_THUMBNAIL_SIZE * 4) as usize
        );

        // No text or extra overlay is drawn on top regardless of font availability.
        if let Ok(mut fonts) = OverlayFonts::load_windows() {
            let with_fonts = render_dashboard_thumbnail(Some(&mut fonts));
            assert_eq!(thumb.pixels(), with_fonts.pixels());
        }

        let (pixels, _) = thumb.pixels().as_chunks::<4>();
        let size = DASHBOARD_THUMBNAIL_SIZE as usize;
        for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size - 1, size - 1)] {
            assert_eq!(
                pixels[y * size + x][3],
                0,
                "rounded corner exterior ({x}, {y}) must be transparent"
            );
        }

        let mut center_blue = 0usize;
        let mut center_white = 0usize;
        for y in (size / 4)..(size * 3 / 4) {
            for x in (size / 4)..(size * 3 / 4) {
                let p = pixels[y * size + x];
                if p[3] == 255 && u16::from(p[2]) > u16::from(p[0]) + 80 {
                    center_blue += 1;
                }
                if p[3] == 255 && p[0] > 230 && p[1] > 230 && p[2] > 230 {
                    center_white += 1;
                }
            }
        }
        assert!(center_blue > 1000, "expected blue icon body near center");
        assert!(center_white > 100, "expected white VR strokes near center");

        // Independent 2x2 premultiplied box-filter reference directly from desktop/assets/icons/icon.png.
        let src = decode_png_rgba(APP_ICON_PNG);
        assert_eq!(src.width(), 512);
        assert_eq!(src.height(), 512);
        let (src_pixels, _) = src.pixels().as_chunks::<4>();
        for dy in 0..size {
            for dx in 0..size {
                let mut sum_a = 0.0f64;
                let mut sum_r = 0.0f64;
                let mut sum_g = 0.0f64;
                let mut sum_b = 0.0f64;
                for oy in 0..2 {
                    for ox in 0..2 {
                        let p = src_pixels[(dy * 2 + oy) * 512 + (dx * 2 + ox)];
                        let a = f64::from(p[3]) / 255.0;
                        sum_a += a;
                        sum_r += f64::from(p[0]) * a;
                        sum_g += f64::from(p[1]) * a;
                        sum_b += f64::from(p[2]) * a;
                    }
                }
                let expected = if sum_a > 0.0 {
                    let a = ((sum_a / 4.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                    if a == 0 {
                        [0, 0, 0, 0]
                    } else {
                        [
                            (sum_r / sum_a).round().clamp(0.0, 255.0) as u8,
                            (sum_g / sum_a).round().clamp(0.0, 255.0) as u8,
                            (sum_b / sum_a).round().clamp(0.0, 255.0) as u8,
                            a,
                        ]
                    }
                } else {
                    [0, 0, 0, 0]
                };
                let actual = pixels[dy * size + dx];
                for ch in 0..4 {
                    assert!(
                        actual[ch].abs_diff(expected[ch]) <= 1,
                        "pixel ({dx}, {dy}) channel {ch} mismatch: actual={actual:?} expected={expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn notification_logo_is_derived_from_desktop_icon_png() {
        let Ok(mut fonts) = OverlayFonts::load_windows() else {
            return;
        };
        let frame = render_notification(&mut fonts, "見出し", "本文");
        let (frame_pixels, _) = frame.pixels().as_chunks::<4>();

        let expected_icon = downscale_area_average_fit(
            &decode_png_rgba(APP_ICON_PNG),
            LOGO_SIZE as u32,
            LOGO_SIZE as u32,
        );
        let mut expected_patch = RgbaFrame::blank(
            LOGO_SIZE as u32,
            LOGO_SIZE as u32,
            [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255],
        );
        expected_patch.blit_alpha(0, 0, &expected_icon);
        let (expected_pixels, _) = expected_patch.pixels().as_chunks::<4>();

        let logo_size = LOGO_SIZE as usize;
        // Rounded corners of the icon preserve alpha and reveal the card background.
        assert_eq!(
            frame_pixels[PADDING as usize * WIDTH as usize + PADDING as usize],
            [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255]
        );
        for ly in 0..logo_size {
            for lx in 0..logo_size {
                let actual = frame_pixels
                    [(PADDING as usize + ly) * WIDTH as usize + (PADDING as usize + lx)];
                let expected = expected_pixels[ly * logo_size + lx];
                assert_eq!(
                    actual, expected,
                    "notification logo pixel ({lx}, {ly}) does not match downscaled desktop icon"
                );
            }
        }
    }

    fn naive_fill_rounded_rect(frame: &mut RgbaFrame, rect: RoundedRect, color: [u8; 4]) {
        let RoundedRect { x, y, w, h, radius } = rect;
        if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 || color[3] == 0 {
            return;
        }
        let r = if radius.is_finite() {
            radius.clamp(0.0, (w * 0.5).min(h * 0.5))
        } else {
            0.0
        };
        let hx = w * 0.5;
        let hy = h * 0.5;
        let cx = x + hx;
        let cy = y + hy;
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(frame.width as i32);
        let y1 = ((y + h).ceil() as i32).min(frame.height as i32);
        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let qy = (py - cy).abs() - (hy - r);
            for px_i in x0..x1 {
                let px = px_i as f32 + 0.5;
                let qx = (px - cx).abs() - (hx - r);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                let dist = outside + inside - r;
                let coverage = (0.5 - dist).clamp(0.0, 1.0);
                let alpha = (f32::from(color[3]) * coverage).round() as u8;
                if alpha != 0 {
                    frame.blend_pixel(px_i, py_i, [color[0], color[1], color[2], alpha]);
                }
            }
        }
    }

    fn naive_stroke_rounded_rect(
        frame: &mut RgbaFrame,
        rect: RoundedRect,
        thickness: f32,
        color: [u8; 4],
    ) {
        let RoundedRect { x, y, w, h, radius } = rect;
        if !w.is_finite()
            || !h.is_finite()
            || !thickness.is_finite()
            || w <= 0.0
            || h <= 0.0
            || thickness <= 0.0
            || color[3] == 0
        {
            return;
        }
        let r = if radius.is_finite() {
            radius.clamp(0.0, (w * 0.5).min(h * 0.5))
        } else {
            0.0
        };
        let hx = w * 0.5;
        let hy = h * 0.5;
        let cx = x + hx;
        let cy = y + hy;
        let x0 = (x.floor() as i32).max(0);
        let y0 = (y.floor() as i32).max(0);
        let x1 = ((x + w).ceil() as i32).min(frame.width as i32);
        let y1 = ((y + h).ceil() as i32).min(frame.height as i32);
        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let qy = (py - cy).abs() - (hy - r);
            for px_i in x0..x1 {
                let px = px_i as f32 + 0.5;
                let qx = (px - cx).abs() - (hx - r);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                let dist = outside + inside - r;
                let outer = (0.5 - dist).clamp(0.0, 1.0);
                let inner = (0.5 - (dist + thickness)).clamp(0.0, 1.0);
                let coverage = (outer - inner).clamp(0.0, 1.0);
                let alpha = (f32::from(color[3]) * coverage).round() as u8;
                if alpha != 0 {
                    frame.blend_pixel(px_i, py_i, [color[0], color[1], color[2], alpha]);
                }
            }
        }
    }

    #[test]
    fn fast_rounded_rect_matches_naive_reference_pixel_for_pixel() {
        let cases = [
            (
                RoundedRect {
                    x: 10.0,
                    y: 8.0,
                    w: 120.0,
                    h: 64.0,
                    radius: 12.0,
                },
                [0x25, 0x25, 0x25, 255],
                3.0,
                [0x8a, 0xaa, 0xff, 255],
            ),
            (
                RoundedRect {
                    x: 4.5,
                    y: 6.25,
                    w: 50.0,
                    h: 30.0,
                    radius: 0.0,
                },
                [0x35, 0x64, 0xdf, 180],
                1.5,
                [0xf0, 0xc3, 0x6d, 200],
            ),
            (
                RoundedRect {
                    x: 20.0,
                    y: 12.0,
                    w: 18.0,
                    h: 18.0,
                    radius: 9.0,
                },
                [0x8b, 0xcb, 0xa9, 255],
                2.0,
                [0x30, 0x30, 0x30, 255],
            ),
            (
                RoundedRect {
                    x: 15.0,
                    y: 10.0,
                    w: 6.0,
                    h: 48.0,
                    radius: 3.0,
                },
                [0x8a, 0xaa, 0xff, 255],
                1.0,
                [0xe5, 0x73, 0x73, 128],
            ),
        ];
        for (rect, fill_color, thickness, stroke_color) in cases {
            let mut fast = RgbaFrame::blank(160, 96, DASH_CANVAS);
            let mut naive = RgbaFrame::blank(160, 96, DASH_CANVAS);
            fast.fill_rounded_rect(rect, fill_color);
            naive_fill_rounded_rect(&mut naive, rect, fill_color);
            assert_eq!(fast.pixels(), naive.pixels(), "fill mismatch");

            fast.stroke_rounded_rect(rect, thickness, stroke_color);
            naive_stroke_rounded_rect(&mut naive, rect, thickness, stroke_color);
            assert_eq!(fast.pixels(), naive.pixels(), "stroke mismatch");
        }
    }

    #[test]
    fn dashboard_panel_cache_hits_on_focus_only_updates_and_matches_full_redraw_pixels() {
        let mut fonts = OverlayFonts::load_windows().ok();
        let mut fallback_cache = DashboardPanelCache::default();
        let base_page = SettingsPage::from_config(&crate::config::Config::default());
        let mut expected_base_renders = 0usize;
        let mut expected_focus_hits = 0usize;
        let mut expected_unchanged_hits = 0usize;

        for tab in SettingsTab::ALL {
            let tab_page = crate::vr::settings_page::select_tab(&base_page, tab);
            let items = tab_page.active_tab_items();
            let regions = dashboard_hit_regions(&tab_page);
            assert!(items.len() >= 2, "tab {tab:?} should have multiple items");

            let mut prev_hash = None;
            for (idx, item) in items.iter().copied().enumerate() {
                let page = crate::vr::settings_page::focus_item(&tab_page, item).unwrap();
                let (cached_bytes, cached_hash, stats) = if let Some(f) = fonts.as_mut() {
                    let frame = f.render_settings_page_cached(&page, &regions);
                    (
                        frame.pixels().to_vec(),
                        frame.content_hash(),
                        f.dashboard_render_stats(),
                    )
                } else {
                    let (frame, _) = fallback_cache.render(None, &page, &regions);
                    (
                        frame.pixels().to_vec(),
                        frame.content_hash(),
                        fallback_cache.stats(),
                    )
                };
                if idx == 0 {
                    expected_base_renders += 1;
                } else {
                    expected_focus_hits += 1;
                }
                assert_eq!(stats.base_renders, expected_base_renders);
                assert_eq!(stats.focus_cache_hits, expected_focus_hits);
                if let Some(prev) = prev_hash {
                    assert_ne!(cached_hash, prev, "focus change must alter rendered pixels");
                }
                prev_hash = Some(cached_hash);

                let full = render_settings_page_full(fonts.as_mut(), &page, &regions);
                assert_eq!(
                    cached_bytes,
                    full.pixels(),
                    "cached render diverged from full redraw for tab={tab:?} item={item:?}"
                );
                assert_eq!(cached_hash, full.content_hash());

                // Re-rendering the exact same page must return the cached composed frame.
                let (repeat_hash, repeat_stats) = if let Some(f) = fonts.as_mut() {
                    let frame = f.render_settings_page_cached(&page, &regions);
                    (frame.content_hash(), f.dashboard_render_stats())
                } else {
                    let (frame, _) = fallback_cache.render(None, &page, &regions);
                    (frame.content_hash(), fallback_cache.stats())
                };
                expected_unchanged_hits += 1;
                assert_eq!(repeat_hash, cached_hash);
                assert_eq!(repeat_stats.unchanged_cache_hits, expected_unchanged_hits);
            }
        }
    }

    #[test]
    fn dashboard_damage_covers_focus_changes_and_full_rebuild() {
        let base = SettingsPage::from_config(&crate::config::Config::default());
        let items = base.active_tab_items();
        let first = crate::vr::settings_page::focus_item(&base, items[0]).unwrap();
        let second = crate::vr::settings_page::focus_item(&base, items[1]).unwrap();
        let regions = dashboard_hit_regions(&first);
        let mut cache = DashboardPanelCache::default();
        let before = cache.render(None, &first, &regions).0.pixels().to_vec();
        assert_eq!(cache.damage().len(), 1);
        assert_eq!(cache.damage()[0].width, DASHBOARD_WIDTH as f32);
        let after = cache.render(None, &second, &regions).0.pixels().to_vec();
        let damage = cache.damage();
        assert_eq!(damage.len(), 3);
        let mut changed = 0;
        for (index, (old, new)) in before
            .as_chunks::<4>()
            .0
            .iter()
            .zip(after.as_chunks::<4>().0.iter())
            .enumerate()
        {
            if old != new {
                changed += 1;
                let x = (index % DASHBOARD_WIDTH as usize) as f32;
                let y = (index / DASHBOARD_WIDTH as usize) as f32;
                assert!(
                    damage
                        .iter()
                        .any(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height),
                    "changed pixel outside damage: {x}, {y}"
                );
            }
        }
        assert!(changed > 0);
        cache.render(None, &second, &regions);
        assert!(cache.damage().is_empty());
    }

    #[test]
    fn value_change_invalidates_dashboard_base_cache_and_updates_content_hash() {
        let mut fonts = OverlayFonts::load_windows().ok();
        let mut fallback_cache = DashboardPanelCache::default();
        let mut page = SettingsPage::from_config(&crate::config::Config::default());
        let regions = dashboard_hit_regions(&page);

        let initial_hash = if let Some(f) = fonts.as_mut() {
            let hash = f
                .render_settings_page_cached(&page, &regions)
                .content_hash();
            assert_eq!(f.dashboard_render_stats().base_renders, 1);
            hash
        } else {
            let hash = fallback_cache
                .render(None, &page, &regions)
                .0
                .content_hash();
            assert_eq!(fallback_cache.stats().base_renders, 1);
            hash
        };

        page.values.notification_timeout = 12.0;
        let (updated_pixels, updated_hash, base_renders) = if let Some(f) = fonts.as_mut() {
            let frame = f.render_settings_page_cached(&page, &regions);
            (
                frame.pixels().to_vec(),
                frame.content_hash(),
                f.dashboard_render_stats().base_renders,
            )
        } else {
            let (frame, _) = fallback_cache.render(None, &page, &regions);
            (
                frame.pixels().to_vec(),
                frame.content_hash(),
                fallback_cache.stats().base_renders,
            )
        };
        assert_eq!(base_renders, 2);
        let full = render_settings_page_full(fonts.as_mut(), &page, &regions);
        assert_eq!(updated_pixels, full.pixels());
        if fonts.is_some() {
            assert_ne!(updated_hash, initial_hash);
        }

        page.last_warning = Some("保存中…".into());
        let (warn_pixels, warn_hash, base_renders) = if let Some(f) = fonts.as_mut() {
            let frame = f.render_settings_page_cached(&page, &regions);
            (
                frame.pixels().to_vec(),
                frame.content_hash(),
                f.dashboard_render_stats().base_renders,
            )
        } else {
            let (frame, _) = fallback_cache.render(None, &page, &regions);
            (
                frame.pixels().to_vec(),
                frame.content_hash(),
                fallback_cache.stats().base_renders,
            )
        };
        assert_eq!(base_renders, 3);
        let full_warn = render_settings_page_full(fonts.as_mut(), &page, &regions);
        assert_eq!(warn_pixels, full_warn.pixels());
        assert_ne!(warn_hash, updated_hash);
    }

    #[test]
    fn dashboard_cursor_dot_has_white_core_accent_ring_dark_rim_and_clear_corners() {
        let frame = render_dashboard_cursor_dot();
        assert_eq!(frame.width(), DASHBOARD_CURSOR_SIZE);
        assert_eq!(frame.height(), DASHBOARD_CURSOR_SIZE);
        assert_eq!(
            frame.pixels().len(),
            (DASHBOARD_CURSOR_SIZE * DASHBOARD_CURSOR_SIZE * 4) as usize
        );
        let px_at = |x: u32, y: u32| -> [u8; 4] {
            let i = ((y * frame.width() + x) * 4) as usize;
            [
                frame.pixels()[i],
                frame.pixels()[i + 1],
                frame.pixels()[i + 2],
                frame.pixels()[i + 3],
            ]
        };
        // Corners stay completely transparent.
        assert_eq!(px_at(0, 0)[3], 0);
        assert_eq!(px_at(31, 0)[3], 0);
        assert_eq!(px_at(0, 31)[3], 0);
        assert_eq!(px_at(31, 31)[3], 0);
        // Center core uses the dark canvas color.
        assert_eq!(px_at(15, 15), DASH_CANVAS);
        // Accent ring (~r=10.5 from 15.5 -> x=26, y=15) carries blue channel > red channel.
        let accent_px = px_at(26, 15);
        assert_eq!(accent_px[3], 255);
        assert!(accent_px[2] > accent_px[0]);
        // Outer white rim (~r=13.5 from 15.5 -> x=29, y=15) is bright and opaque.
        let rim_px = px_at(29, 15);
        assert!(rim_px[3] >= 200);
        assert!(rim_px[0] > 220 && rim_px[1] > 220 && rim_px[2] > 220);
    }
}
