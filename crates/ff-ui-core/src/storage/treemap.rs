//! Nested pixel-space Bruls squarified treemap with van Wijk parabolic cushion
//! rasterization and 64x64 CSR hit-test grid (`CushionTreemap.h/.cpp`).

use crate::ui_theme::{ColorF, RectF};

use super::ranking::K_MAX_STORAGE_CATEGORIES;
use super::tree::{K_STORAGE_CATEGORY_COUNT, K_STORAGE_CATEGORY_OTHER, StorageTree};

/// Maximum single-axis treemap raster dimension in pixels.
pub const K_TREEMAP_MAX_DIMENSION: u32 = 8_192;

/// Combined pixel budget (`width * height`) for treemap CPU scratch and GPU texture
/// (16 MP = 64 MiB BGRA8 scratch + 64 MiB GPU texture, capping combined budget at 128 MiB).
pub const K_TREEMAP_MAX_PIXELS: u64 = 16_777_216;

/// Clamps requested `(raw_w, raw_h)` pixel dimensions into both `max_dim` per axis and
/// the combined `max_pixels` (`w * h`) area budget while preserving aspect ratio.
#[must_use]
pub fn clamp_treemap_dimensions_to_budget(
    raw_w: u32,
    raw_h: u32,
    max_pixels: u64,
    max_dim: u32,
) -> (u32, u32) {
    if raw_w == 0 || raw_h == 0 || max_pixels == 0 || max_dim == 0 {
        return (0, 0);
    }
    let mut w = f64::from(raw_w);
    let mut h = f64::from(raw_h);
    let max_d = f64::from(max_dim);
    if w > max_d || h > max_d {
        let scale = (max_d / w).min(max_d / h);
        w *= scale;
        h *= scale;
    }
    let area = w * h;
    let max_a = max_pixels as f64;
    if area > max_a {
        let scale = (max_a / area).sqrt();
        w *= scale;
        h *= scale;
    }
    let mut out_w = (w.floor() as u32).clamp(1, max_dim);
    let mut out_h = (h.floor() as u32).clamp(1, max_dim);
    while u64::from(out_w).saturating_mul(u64::from(out_h)) > max_pixels {
        if out_w >= out_h && out_w > 1 {
            out_w -= 1;
        } else if out_h > 1 {
            out_h -= 1;
        } else {
            break;
        }
    }
    (out_w, out_h)
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CushionSurface {
    pub ax: f64,
    pub bx: f64,
    pub ay: f64,
    pub by: f64,
}

impl CushionSurface {
    pub fn add_ridge(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, h: f64) {
        let w = x2 - x1;
        if w > 1e-6 {
            let fx = (4.0 * h) / w;
            self.ax -= fx;
            self.bx += fx * (x1 + x2);
        }
        let hh = y2 - y1;
        if hh > 1e-6 {
            let fy = (4.0 * h) / hh;
            self.ay -= fy;
            self.by += fy * (y1 + y2);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreemapLayoutOptions {
    pub width: f32,
    pub height: f32,
    pub root_node_idx: u32,
    pub use_allocated_bytes: bool,
    pub dark_theme: bool,
    pub colorblind_safe: bool,
    pub color_by_extension: bool,
    pub show_folder_headers: bool,
    pub folder_header_height: f32,
    pub max_depth: u32,
    pub min_tile_dim_px: f32,
    pub min_tile_area_px: f32,
    pub cushion_height: f32,
    pub cushion_scale: f32,
    pub ambient_light: f32,
    pub diffuse_light: f32,
    pub highlight_ext_id: u16,
    pub highlight_category: i8,
    pub selected_node_idx: u32,
}

impl Default for TreemapLayoutOptions {
    fn default() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            root_node_idx: 0,
            use_allocated_bytes: false,
            dark_theme: true,
            colorblind_safe: false,
            color_by_extension: false,
            show_folder_headers: false,
            folder_header_height: 18.0,
            max_depth: 16,
            min_tile_dim_px: 2.0,
            min_tile_area_px: 6.0,
            cushion_height: 0.50,
            cushion_scale: 0.78,
            ambient_light: 0.24,
            diffuse_light: 0.76,
            highlight_ext_id: 0,
            highlight_category: -1,
            selected_node_idx: u32::MAX,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapLeafTile {
    pub node_idx: u32,
    pub parent_node_idx: u32,
    pub rect: RectF,
    pub parent_rect: RectF,
    pub cushion: CushionSurface,
    pub bytes: u64,
    pub ext_id: u16,
    pub category_index: u8,
    pub depth: u8,
    pub aggregated_count: u32,
    pub is_dir: bool,
    pub is_aggregated: bool,
    pub is_cloud_placeholder: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapFolderRegion {
    pub node_idx: u32,
    pub rect: RectF,
    pub header_rect: RectF,
    pub bytes: u64,
    pub depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapHitResult {
    pub hit: bool,
    pub tile_index: u32,
    pub node_idx: u32,
    pub parent_node_idx: u32,
    pub tile_rect: RectF,
    pub parent_rect: RectF,
    pub is_aggregated: bool,
    pub aggregated_count: u32,
}

#[derive(Debug, Clone, Copy)]
struct ChildWeight {
    node_idx: u32,
    bytes: u64,
    weight: f64,
}

fn fnv1a_hash(text: &str) -> u32 {
    let mut h = 2_166_136_261u32;
    for unit in text.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(16_777_619);
    }
    h
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let delta = max_c - min_c;
    let l = 0.5 * (max_c + min_c);
    if delta < 1e-5 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        delta / (2.0 - max_c - min_c)
    } else {
        delta / (max_c + min_c)
    };
    let h = if (max_c - r).abs() < f32::EPSILON {
        (g - b) / delta + if g < b { 6.0 } else { 0.0 }
    } else if (max_c - g).abs() < f32::EPSILON {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (h * 60.0, s, l)
}

fn hue_to_rgb_channel(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> ColorF {
    let mut h = h_deg % 360.0;
    if h < 0.0 {
        h += 360.0;
    }
    let h_norm = h / 360.0;
    let sat = s.clamp(0.0, 1.0);
    let lig = l.clamp(0.0, 1.0);
    if sat < 1e-5 {
        return ColorF::new(lig, lig, lig, 1.0);
    }
    let q = if lig < 0.5 {
        lig * (1.0 + sat)
    } else {
        lig + sat - lig * sat
    };
    let p = 2.0 * lig - q;
    ColorF::new(
        hue_to_rgb_channel(p, q, h_norm + 1.0 / 3.0),
        hue_to_rgb_channel(p, q, h_norm),
        hue_to_rgb_channel(p, q, h_norm - 1.0 / 3.0),
        1.0,
    )
}

fn worst_aspect_ratio(sum_area: f64, max_area: f64, min_area: f64, side_len: f64) -> f64 {
    if sum_area <= 0.0 || min_area <= 0.0 || side_len <= 0.0 {
        return f64::MAX;
    }
    let s2 = side_len * side_len;
    let sum2 = sum_area * sum_area;
    let r1 = (s2 * max_area) / sum2;
    let r2 = sum2 / (s2 * min_area);
    r1.max(r2)
}

const fn make_rect_f(x1: f64, y1: f64, x2: f64, y2: f64) -> RectF {
    RectF::new(x1 as f32, y1 as f32, x2 as f32, y2 as f32)
}

trait BgraPixel: Copy {
    fn from_bgra_u32(v: u32) -> Self;
    fn from_rgb_opaque(r: u8, g: u8, b: u8) -> Self;
}

impl BgraPixel for u32 {
    #[inline]
    fn from_bgra_u32(v: u32) -> Self {
        v
    }

    #[inline]
    fn from_rgb_opaque(r: u8, g: u8, b: u8) -> Self {
        0xFF00_0000 | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
    }
}

impl BgraPixel for [u8; 4] {
    #[inline]
    fn from_bgra_u32(v: u32) -> Self {
        v.to_le_bytes()
    }

    #[inline]
    fn from_rgb_opaque(r: u8, g: u8, b: u8) -> Self {
        [b, g, r, 0xFF]
    }
}

/// Fast 1/sqrt(x) for positive finite `x >= 1.0` using Quake III bitseed + 1 Newton-Raphson step
/// (relative error < 0.0017, yielding <= 1 LSB error on 8-bit quantized cushion intensities).
#[inline(always)]
fn fast_inv_sqrt(x: f32) -> f32 {
    let half_x = 0.5 * x;
    let y = f32::from_bits(0x5f37_59df - (x.to_bits() >> 1));
    y * (1.5 - half_x * y * y)
}

#[derive(Debug, Clone, Default)]
pub struct CushionTreemap {
    width: f32,
    height: f32,
    root_node_idx: u32,
    total_bytes: u64,
    leaf_tiles: Vec<TreemapLeafTile>,
    leaf_rects: Vec<RectF>,
    folder_regions: Vec<TreemapFolderRegion>,
    grid_offsets: Vec<u32>,
    grid_tile_indices: Vec<u32>,
    grid_tile_ranges: Vec<u32>,
    grid_write_cursor: Vec<u32>,
    layout_scratch: Vec<ChildWeight>,
}

impl CushionTreemap {
    const GRID_COLS: u32 = 128;
    const GRID_ROWS: u32 = 128;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn leaf_tiles(&self) -> &[TreemapLeafTile] {
        &self.leaf_tiles
    }

    #[must_use]
    pub fn folder_regions(&self) -> &[TreemapFolderRegion] {
        &self.folder_regions
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    #[must_use]
    pub const fn root_node_idx(&self) -> u32 {
        self.root_node_idx
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Clears all treemap layout geometry and spatial grid indices and shrinks backing buffers
    /// back to zero capacity so navigating away from Disk Map releases treemap memory cleanly.
    pub fn clear_and_shrink(&mut self) {
        self.width = 0.0;
        self.height = 0.0;
        self.root_node_idx = 0;
        self.total_bytes = 0;
        self.leaf_tiles.clear();
        self.leaf_tiles.shrink_to_fit();
        self.leaf_rects.clear();
        self.leaf_rects.shrink_to_fit();
        self.folder_regions.clear();
        self.folder_regions.shrink_to_fit();
        self.grid_offsets.clear();
        self.grid_offsets.shrink_to_fit();
        self.grid_tile_indices.clear();
        self.grid_tile_indices.shrink_to_fit();
        self.grid_tile_ranges.clear();
        self.grid_tile_ranges.shrink_to_fit();
        self.grid_write_cursor.clear();
        self.grid_write_cursor.shrink_to_fit();
        self.layout_scratch.clear();
        self.layout_scratch.shrink_to_fit();
    }

    /// Approximate heap bytes retained by internal treemap layout/grid buffers.
    #[must_use]
    pub fn retained_buffer_bytes(&self) -> usize {
        self.leaf_tiles.capacity() * std::mem::size_of::<TreemapLeafTile>()
            + self.leaf_rects.capacity() * std::mem::size_of::<RectF>()
            + self.folder_regions.capacity() * std::mem::size_of::<TreemapFolderRegion>()
            + (self.grid_offsets.capacity()
                + self.grid_tile_indices.capacity()
                + self.grid_tile_ranges.capacity()
                + self.grid_write_cursor.capacity())
                * std::mem::size_of::<u32>()
            + self.layout_scratch.capacity() * std::mem::size_of::<ChildWeight>()
    }

    #[must_use]
    pub fn pack_bgra_premultiplied(r: f32, g: f32, b: f32, a: f32) -> u32 {
        let alpha = a.clamp(0.0, 1.0);
        let ab = (alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let rb = (r * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let gb = (g * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        let bb = (b * alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        (ab << 24) | (rb << 16) | (gb << 8) | bb
    }

    #[must_use]
    pub const fn category_color(
        category_index: u8,
        dark_theme: bool,
        colorblind_safe: bool,
    ) -> ColorF {
        let idx = if (category_index as usize) < K_MAX_STORAGE_CATEGORIES {
            category_index as usize
        } else {
            K_STORAGE_CATEGORY_OTHER as usize
        };
        if colorblind_safe {
            const OKABE_ITO_DARK: [u32; K_STORAGE_CATEGORY_COUNT] = [
                0x788492, 0xD55E00, 0x009E73, 0xE69F00, 0x0072B2, 0xCC79A7, 0xD9CC3B, 0x56B4E9,
                0x3D5A80, 0xA65628,
            ];
            const OKABE_ITO_LIGHT: [u32; K_STORAGE_CATEGORY_COUNT] = [
                0x8795A3, 0xD55E00, 0x009E73, 0xE69F00, 0x0072B2, 0xCC79A7, 0xE6D839, 0x56B4E9,
                0x456990, 0xB05E2E,
            ];
            if idx < K_STORAGE_CATEGORY_COUNT {
                return ColorF::from_rgb(if dark_theme {
                    OKABE_ITO_DARK[idx]
                } else {
                    OKABE_ITO_LIGHT[idx]
                });
            }
            // Deterministic colorblind-safe extension slots for custom categories (10..64).
            const CUSTOM_CB_DARK: [u32; 8] = [
                0xE07A5F, 0x2A9D8F, 0xF4A261, 0x2B7BBA, 0xD48CB8, 0xC9B93B, 0x6EC4EE, 0x52749E,
            ];
            const CUSTOM_CB_LIGHT: [u32; 8] = [
                0xD6694D, 0x1F8F81, 0xE8924E, 0x1F6DA8, 0xC479A8, 0xB8A82C, 0x4FB0DF, 0x44638A,
            ];
            let slot = (idx - K_STORAGE_CATEGORY_COUNT) % CUSTOM_CB_DARK.len();
            return ColorF::from_rgb(if dark_theme {
                CUSTOM_CB_DARK[slot]
            } else {
                CUSTOM_CB_LIGHT[slot]
            });
        }
        const FLUENT_DARK: [u32; K_STORAGE_CATEGORY_COUNT] = [
            0x6E7B8B, 0xD96B78, 0x3BB5A5, 0xD99B43, 0x4F8FE8, 0x8B76E6, 0xD97E4A, 0x52AD77,
            0x439EC4, 0xC26DB8,
        ];
        const FLUENT_LIGHT: [u32; K_STORAGE_CATEGORY_COUNT] = [
            0x8B98A8, 0xDE6876, 0x2FA898, 0xDF9B35, 0x4482E0, 0x7E68DE, 0xDE7D45, 0x48A66E,
            0x3A95BD, 0xBD65B3,
        ];
        if idx < K_STORAGE_CATEGORY_COUNT {
            return ColorF::from_rgb(if dark_theme {
                FLUENT_DARK[idx]
            } else {
                FLUENT_LIGHT[idx]
            });
        }
        const CUSTOM_FLUENT_DARK: [u32; 12] = [
            0xE0825B, 0x4EC496, 0x6AA3EB, 0xA885ED, 0xDF9E52, 0x56B8D6, 0xD673A8, 0x7EC26E,
            0xE37272, 0x46B8B8, 0xC7A652, 0x8C95E6,
        ];
        const CUSTOM_FLUENT_LIGHT: [u32; 12] = [
            0xD47248, 0x3CB084, 0x558FD9, 0x946EE0, 0xD18D3D, 0x42A3C2, 0xC76197, 0x6BB05B,
            0xD65F5F, 0x35A3A3, 0xB8943E, 0x7882D9,
        ];
        let slot = (idx - K_STORAGE_CATEGORY_COUNT) % CUSTOM_FLUENT_DARK.len();
        ColorF::from_rgb(if dark_theme {
            CUSTOM_FLUENT_DARK[slot]
        } else {
            CUSTOM_FLUENT_LIGHT[slot]
        })
    }

    #[must_use]
    pub fn extension_color(
        ext_lower: &str,
        category_index: u8,
        dark_theme: bool,
        colorblind_safe: bool,
        color_by_extension: bool,
    ) -> ColorF {
        if colorblind_safe {
            return Self::category_color(category_index, dark_theme, true);
        }
        if color_by_extension && !ext_lower.is_empty() {
            let hash = fnv1a_hash(ext_lower);
            let hue = ((hash & 0xFFFF) as f32 * 137.507_77) % 360.0;
            let sat = if dark_theme {
                0.50 + ((hash >> 16) & 0xF) as f32 * 0.008
            } else {
                0.54 + ((hash >> 16) & 0xF) as f32 * 0.008
            };
            let lig = if dark_theme {
                0.50 + ((hash >> 20) & 0xF) as f32 * 0.006
            } else {
                0.53 + ((hash >> 20) & 0xF) as f32 * 0.006
            };
            return hsl_to_rgb(hue, sat, lig);
        }
        let base = Self::category_color(category_index, dark_theme, false);
        if ext_lower.is_empty() {
            return base;
        }
        let hash = fnv1a_hash(ext_lower);
        let (h, s, l) = rgb_to_hsl(base.r, base.g, base.b);
        let hue_shift = (((hash & 0x1F) as f32 / 31.0) - 0.5) * 16.0;
        let lig_shift = ((((hash >> 8) & 0x1F) as f32 / 31.0) - 0.5) * 0.08;
        hsl_to_rgb(h + hue_shift, s, (l + lig_shift).clamp(0.28, 0.78))
    }

    pub fn build_layout(&mut self, tree: &StorageTree, options: &TreemapLayoutOptions) {
        let _ = self.build_layout_cancellable(tree, options, || false);
    }

    /// Builds the squarified cushion treemap layout and spatial hit-test grid while
    /// periodically checking `is_cancelled`.
    ///
    /// Returns `true` when layout and grid completed normally, or `false` if cancelled early
    /// (clearing partial geometry so incomplete layouts are never exposed).
    pub fn build_layout_cancellable(
        &mut self,
        tree: &StorageTree,
        options: &TreemapLayoutOptions,
        is_cancelled: impl Fn() -> bool,
    ) -> bool {
        self.leaf_tiles.clear();
        self.leaf_rects.clear();
        self.folder_regions.clear();
        self.grid_offsets.clear();
        self.grid_tile_indices.clear();
        self.layout_scratch.clear();

        self.width = if options.width.is_finite() {
            options.width.max(0.0)
        } else {
            0.0
        };
        self.height = if options.height.is_finite() {
            options.height.max(0.0)
        } else {
            0.0
        };
        self.root_node_idx = options.root_node_idx;
        self.total_bytes = 0;

        if is_cancelled() {
            return false;
        }

        if self.width < 1.0
            || self.height < 1.0
            || tree.is_empty()
            || (self.root_node_idx as usize) >= tree.nodes.len()
        {
            return true;
        }

        let root = tree.nodes[self.root_node_idx as usize];
        self.total_bytes = tree.metric_bytes(self.root_node_idx, options.use_allocated_bytes);
        if self.total_bytes == 0 {
            return true;
        }

        let full_rect = RectF::new(0.0, 0.0, self.width, self.height);
        let mut base_cushion = CushionSurface::default();

        if !root.is_dir() || root.child_count == 0 {
            base_cushion.add_ridge(
                0.0,
                0.0,
                f64::from(self.width),
                f64::from(self.height),
                f64::from(options.cushion_height),
            );
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: self.root_node_idx,
                parent_node_idx: root.parent_idx,
                rect: full_rect,
                parent_rect: full_rect,
                cushion: base_cushion,
                bytes: self.total_bytes,
                ext_id: root.ext_id,
                category_index: root.category_index,
                depth: 0,
                aggregated_count: 0,
                is_dir: root.is_dir(),
                is_aggregated: false,
                is_cloud_placeholder: root.is_cloud_placeholder(),
            });
        } else {
            self.leaf_tiles.reserve(4096);
            self.folder_regions.reserve(512);
            let mut cancel_counter = 0u32;
            if !self.layout_directory(
                tree,
                self.root_node_idx,
                0.0,
                0.0,
                f64::from(self.width),
                f64::from(self.height),
                base_cushion,
                f64::from(options.cushion_height),
                0,
                options,
                full_rect,
                &is_cancelled,
                &mut cancel_counter,
            ) {
                self.leaf_tiles.clear();
                self.leaf_rects.clear();
                self.folder_regions.clear();
                self.layout_scratch.clear();
                return false;
            }
        }

        if !self.build_spatial_grid(&is_cancelled) {
            self.leaf_tiles.clear();
            self.leaf_rects.clear();
            self.folder_regions.clear();
            self.grid_offsets.clear();
            self.grid_tile_indices.clear();
            return false;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_directory<F: Fn() -> bool>(
        &mut self,
        tree: &StorageTree,
        dir_node_idx: u32,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        parent_cushion: CushionSurface,
        cushion_height: f64,
        depth: u32,
        options: &TreemapLayoutOptions,
        enclosing_parent_rect: RectF,
        is_cancelled: &F,
        cancel_counter: &mut u32,
    ) -> bool {
        *cancel_counter = cancel_counter.wrapping_add(1);
        if (*cancel_counter & 63) == 0 && is_cancelled() {
            return false;
        }
        if w <= 0.0 || h <= 0.0 || (dir_node_idx as usize) >= tree.nodes.len() {
            return true;
        }
        let dir = tree.nodes[dir_node_idx as usize];
        let dir_rect = make_rect_f(x, y, x + w, y + h);

        let mut dir_cushion = parent_cushion;
        if depth > 0 {
            dir_cushion.add_ridge(x, y, x + w, y + h, cushion_height);
        }

        let mut cx = x;
        let mut cy = y;
        let mut cw = w;
        let mut ch = h;

        let mut header_rect = RectF::default();
        let header_h = f64::from(options.folder_header_height.max(12.0));
        let use_header = options.show_folder_headers
            && depth > 0
            && depth <= 3
            && w >= 64.0
            && h >= header_h + 24.0;
        if use_header {
            header_rect = make_rect_f(x, y, x + w, y + header_h);
            cx = x + 1.0;
            cy = y + header_h;
            cw = (w - 2.0).max(0.0);
            ch = (h - header_h - 1.0).max(0.0);
        }

        if depth > 0 && (use_header || (w >= 24.0 && h >= 18.0)) {
            self.folder_regions.push(TreemapFolderRegion {
                node_idx: dir_node_idx,
                rect: dir_rect,
                header_rect,
                bytes: tree.metric_bytes(dir_node_idx, options.use_allocated_bytes),
                depth: depth.min(255) as u8,
            });
        }

        let start = dir.first_child_idx as usize;
        let count = dir.child_count as usize;
        if count == 0 || start >= tree.nodes.len() || count > tree.nodes.len() - start {
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: dir_node_idx,
                parent_node_idx: dir.parent_idx,
                rect: dir_rect,
                parent_rect: enclosing_parent_rect,
                cushion: dir_cushion,
                bytes: tree.metric_bytes(dir_node_idx, options.use_allocated_bytes),
                ext_id: 0,
                category_index: K_STORAGE_CATEGORY_OTHER,
                depth: depth.min(255) as u8,
                aggregated_count: 0,
                is_dir: true,
                is_aggregated: false,
                is_cloud_placeholder: false,
            });
            return true;
        }

        let scratch_base = self.layout_scratch.len();
        self.layout_scratch.reserve(count);
        let mut total_weight = 0.0f64;
        let mut already_sorted = true;
        let mut prev_weight = f64::MAX;

        for c in start..start + count {
            let b = tree.metric_bytes(c as u32, options.use_allocated_bytes);
            if b == 0 {
                continue;
            }
            let wt = b as f64;
            if wt > prev_weight {
                already_sorted = false;
            }
            prev_weight = wt;
            total_weight += wt;
            self.layout_scratch.push(ChildWeight {
                node_idx: c as u32,
                bytes: b,
                weight: wt,
            });
        }

        let n = self.layout_scratch.len() - scratch_base;
        if n == 0 || total_weight <= 0.0 || cw <= 0.0 || ch <= 0.0 {
            self.layout_scratch.truncate(scratch_base);
            let own_bytes = tree.metric_bytes(dir_node_idx, options.use_allocated_bytes);
            if own_bytes > 0 && w > 0.0 && h > 0.0 {
                self.leaf_tiles.push(TreemapLeafTile {
                    node_idx: dir_node_idx,
                    parent_node_idx: dir.parent_idx,
                    rect: dir_rect,
                    parent_rect: enclosing_parent_rect,
                    cushion: dir_cushion,
                    bytes: own_bytes,
                    ext_id: 0,
                    category_index: K_STORAGE_CATEGORY_OTHER,
                    depth: depth.min(255) as u8,
                    aggregated_count: 0,
                    is_dir: true,
                    is_aggregated: false,
                    is_cloud_placeholder: false,
                });
            }
            return true;
        }

        if !already_sorted {
            self.layout_scratch[scratch_base..].sort_unstable_by(|a, b| {
                b.bytes
                    .cmp(&a.bytes)
                    .then_with(|| a.node_idx.cmp(&b.node_idx))
            });
        }

        let min_dim = f64::from(options.min_tile_dim_px.max(1.0));
        let min_area = f64::from(options.min_tile_area_px.max(1.0));
        let next_cushion_height = if depth == 0 {
            cushion_height
        } else {
            cushion_height * f64::from(options.cushion_scale)
        };

        let mut idx = 0usize;
        let mut remaining_weight = total_weight;

        while idx < n && cw > 0.0 && ch > 0.0 && remaining_weight > 0.0 {
            let rem_area = cw * ch;
            let area_per_byte = rem_area / remaining_weight;
            let first_item = self.layout_scratch[scratch_base + idx];
            let largest_remaining_area = first_item.weight * area_per_byte;
            if cw < min_dim
                || ch < min_dim
                || rem_area < min_area
                || (largest_remaining_area < 1.5 && (n - idx) > 1)
            {
                let tail_bytes: u64 = self.layout_scratch[scratch_base + idx..scratch_base + n]
                    .iter()
                    .map(|it| it.bytes)
                    .fold(0u64, u64::saturating_add);
                let mut tail_cushion = dir_cushion;
                tail_cushion.add_ridge(cx, cy, cx + cw, cy + ch, next_cushion_height);
                self.leaf_tiles.push(TreemapLeafTile {
                    node_idx: dir_node_idx,
                    parent_node_idx: dir_node_idx,
                    rect: make_rect_f(cx, cy, cx + cw, cy + ch),
                    parent_rect: dir_rect,
                    cushion: tail_cushion,
                    bytes: tail_bytes,
                    ext_id: 0,
                    category_index: K_STORAGE_CATEGORY_OTHER,
                    depth: (depth + 1).min(255) as u8,
                    aggregated_count: (n - idx) as u32,
                    is_dir: true,
                    is_aggregated: true,
                    is_cloud_placeholder: false,
                });
                break;
            }

            let short_side = cw.min(ch);
            let mut row_weight = first_item.weight;
            let mut row_area = first_item.weight * area_per_byte;
            let max_item_area = row_area;
            let mut current_worst =
                worst_aspect_ratio(row_area, max_item_area, row_area, short_side);

            let mut row_end = idx + 1;
            while row_end < n {
                let next_w = self.layout_scratch[scratch_base + row_end].weight;
                let next_item_area = next_w * area_per_byte;
                if next_item_area < 0.75 {
                    break;
                }
                let next_row_area = row_area + next_item_area;
                let next_worst =
                    worst_aspect_ratio(next_row_area, max_item_area, next_item_area, short_side);
                if next_worst <= current_worst {
                    row_weight += next_w;
                    row_area = next_row_area;
                    current_worst = next_worst;
                    row_end += 1;
                } else {
                    break;
                }
            }

            let horizontal_split = cw >= ch;
            if horizontal_split {
                let strip_w = if row_end == n {
                    cw
                } else {
                    cw.min(row_area / ch)
                };
                let mut cursor_y = cy;
                let end_y = cy + ch;

                for k in idx..row_end {
                    let item = self.layout_scratch[scratch_base + k];
                    let item_h = if k + 1 == row_end {
                        end_y - cursor_y
                    } else if row_weight > 0.0 {
                        (item.weight / row_weight) * ch
                    } else {
                        0.0
                    };
                    let ix1 = cx;
                    let iy1 = cursor_y;
                    let ix2 = cx + strip_w;
                    let iy2 = if k + 1 == row_end {
                        end_y
                    } else {
                        cursor_y + item_h
                    };
                    cursor_y = iy2;

                    let iw = ix2 - ix1;
                    let ih = iy2 - iy1;
                    if iw <= 0.0 || ih <= 0.0 {
                        continue;
                    }
                    if !self.emit_or_recurse(
                        tree,
                        dir_node_idx,
                        item,
                        ix1,
                        iy1,
                        ix2,
                        iy2,
                        dir_cushion,
                        next_cushion_height,
                        depth,
                        options,
                        dir_rect,
                        min_dim,
                        min_area,
                        is_cancelled,
                        cancel_counter,
                    ) {
                        self.layout_scratch.truncate(scratch_base);
                        return false;
                    }
                }
                cx += strip_w;
                cw = (cw - strip_w).max(0.0);
            } else {
                let strip_h = if row_end == n {
                    ch
                } else {
                    ch.min(row_area / cw)
                };
                let mut cursor_x = cx;
                let end_x = cx + cw;

                for k in idx..row_end {
                    let item = self.layout_scratch[scratch_base + k];
                    let item_w = if k + 1 == row_end {
                        end_x - cursor_x
                    } else if row_weight > 0.0 {
                        (item.weight / row_weight) * cw
                    } else {
                        0.0
                    };
                    let ix1 = cursor_x;
                    let iy1 = cy;
                    let ix2 = if k + 1 == row_end {
                        end_x
                    } else {
                        cursor_x + item_w
                    };
                    let iy2 = cy + strip_h;
                    cursor_x = ix2;

                    let iw = ix2 - ix1;
                    let ih = iy2 - iy1;
                    if iw <= 0.0 || ih <= 0.0 {
                        continue;
                    }
                    if !self.emit_or_recurse(
                        tree,
                        dir_node_idx,
                        item,
                        ix1,
                        iy1,
                        ix2,
                        iy2,
                        dir_cushion,
                        next_cushion_height,
                        depth,
                        options,
                        dir_rect,
                        min_dim,
                        min_area,
                        is_cancelled,
                        cancel_counter,
                    ) {
                        self.layout_scratch.truncate(scratch_base);
                        return false;
                    }
                }
                cy += strip_h;
                ch = (ch - strip_h).max(0.0);
            }

            remaining_weight = (remaining_weight - row_weight).max(0.0);
            idx = row_end;
        }
        self.layout_scratch.truncate(scratch_base);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_or_recurse<F: Fn() -> bool>(
        &mut self,
        tree: &StorageTree,
        dir_node_idx: u32,
        item: ChildWeight,
        ix1: f64,
        iy1: f64,
        ix2: f64,
        iy2: f64,
        dir_cushion: CushionSurface,
        next_cushion_height: f64,
        depth: u32,
        options: &TreemapLayoutOptions,
        dir_rect: RectF,
        min_dim: f64,
        min_area: f64,
        is_cancelled: &F,
        cancel_counter: &mut u32,
    ) -> bool {
        let iw = ix2 - ix1;
        let ih = iy2 - iy1;
        let child_idx = item.node_idx;
        let child_node = tree.nodes[child_idx as usize];
        let can_recurse = child_node.is_dir()
            && child_node.child_count > 0
            && (depth + 1 < options.max_depth)
            && iw >= min_dim
            && ih >= min_dim
            && (iw * ih) >= min_area;
        if can_recurse {
            self.layout_directory(
                tree,
                child_idx,
                ix1,
                iy1,
                iw,
                ih,
                dir_cushion,
                next_cushion_height,
                depth + 1,
                options,
                dir_rect,
                is_cancelled,
                cancel_counter,
            )
        } else {
            let mut tile_cushion = dir_cushion;
            tile_cushion.add_ridge(ix1, iy1, ix2, iy2, next_cushion_height);
            self.leaf_tiles.push(TreemapLeafTile {
                node_idx: child_idx,
                parent_node_idx: dir_node_idx,
                rect: make_rect_f(ix1, iy1, ix2, iy2),
                parent_rect: dir_rect,
                cushion: tile_cushion,
                bytes: item.bytes,
                ext_id: child_node.ext_id,
                category_index: tree.file_category(&child_node),
                depth: (depth + 1).min(255) as u8,
                aggregated_count: 0,
                is_dir: child_node.is_dir(),
                is_aggregated: false,
                is_cloud_placeholder: child_node.is_cloud_placeholder(),
            });
            true
        }
    }

    fn build_spatial_grid<F: Fn() -> bool>(&mut self, is_cancelled: &F) -> bool {
        let cell_count = (Self::GRID_COLS * Self::GRID_ROWS) as usize;
        self.grid_offsets.clear();
        self.grid_offsets.resize(cell_count + 1, 0);
        self.grid_tile_indices.clear();
        self.leaf_rects.clear();

        if self.leaf_tiles.is_empty() || self.width <= 0.0 || self.height <= 0.0 {
            return true;
        }

        let scale_x = Self::GRID_COLS as f32 / self.width;
        let scale_y = Self::GRID_ROWS as f32 / self.height;
        let max_col = Self::GRID_COLS as i32 - 1;
        let max_row = Self::GRID_ROWS as i32 - 1;

        self.leaf_rects.reserve(self.leaf_tiles.len());
        self.grid_tile_ranges.clear();
        self.grid_tile_ranges.reserve(self.leaf_tiles.len());

        for (i, tile) in self.leaf_tiles.iter().enumerate() {
            if (i & 1023) == 0 && is_cancelled() {
                return false;
            }
            let r = tile.rect;
            self.leaf_rects.push(r);
            let gx0 = (r.left * scale_x).floor() as i32;
            let gy0 = (r.top * scale_y).floor() as i32;
            let gx1 = (r.right * scale_x).floor() as i32;
            let gy1 = (r.bottom * scale_y).floor() as i32;
            let x0 = gx0.clamp(0, max_col) as u32;
            let y0 = gy0.clamp(0, max_row) as u32;
            let x1 = gx1.clamp(0, max_col).max(x0 as i32) as u32;
            let y1 = gy1.clamp(0, max_row).max(y0 as i32) as u32;
            self.grid_tile_ranges
                .push(x0 | (y0 << 8) | (x1 << 16) | (y1 << 24));
            for gy in y0..=y1 {
                let row_base = gy * Self::GRID_COLS;
                for gx in x0..=x1 {
                    self.grid_offsets[(row_base + gx) as usize + 1] += 1;
                }
            }
        }

        for i in 0..cell_count {
            self.grid_offsets[i + 1] += self.grid_offsets[i];
        }

        self.grid_tile_indices
            .resize(self.grid_offsets[cell_count] as usize, 0);
        self.grid_write_cursor.clear();
        self.grid_write_cursor
            .extend_from_slice(&self.grid_offsets[..cell_count]);

        for (ti, &packed) in self.grid_tile_ranges.iter().enumerate() {
            if (ti & 1023) == 0 && is_cancelled() {
                return false;
            }
            let x0 = packed & 0xFF;
            let y0 = (packed >> 8) & 0xFF;
            let x1 = (packed >> 16) & 0xFF;
            let y1 = (packed >> 24) & 0xFF;
            for gy in y0..=y1 {
                let row_base = gy * Self::GRID_COLS;
                for gx in x0..=x1 {
                    let cell = (row_base + gx) as usize;
                    let slot = self.grid_write_cursor[cell] as usize;
                    self.grid_tile_indices[slot] = ti as u32;
                    self.grid_write_cursor[cell] += 1;
                }
            }
        }
        true
    }

    pub fn render_to_bgra_buffer(
        &self,
        tree: &StorageTree,
        options: &TreemapLayoutOptions,
    ) -> (Vec<u32>, u32, u32) {
        let w_int = self.width.round() as i32;
        let h_int = self.height.round() as i32;
        if w_int <= 0
            || h_int <= 0
            || w_int > K_TREEMAP_MAX_DIMENSION as i32
            || h_int > K_TREEMAP_MAX_DIMENSION as i32
            || (w_int as u64).saturating_mul(h_int as u64) > K_TREEMAP_MAX_PIXELS
        {
            return (Vec::new(), 0, 0);
        }

        let out_width = w_int as u32;
        let out_height = h_int as u32;
        let pixel_count = (out_width as usize) * (out_height as usize);
        let canvas_bg = Self::canvas_bg_u32(options.dark_theme);
        let mut out_bgra = vec![canvas_bg; pixel_count];
        self.render_into_pixels(tree, options, out_width, out_height, &mut out_bgra);
        (out_bgra, out_width, out_height)
    }

    /// Rasterizes directly into a reusable premultiplied BGRA8 byte buffer without
    /// allocating an intermediate `Vec<u32>`.
    pub fn render_into_bgra_bytes(
        &self,
        tree: &StorageTree,
        options: &TreemapLayoutOptions,
        out: &mut Vec<u8>,
    ) -> (u32, u32) {
        let w_int = self.width.round() as i32;
        let h_int = self.height.round() as i32;
        if w_int <= 0
            || h_int <= 0
            || w_int > K_TREEMAP_MAX_DIMENSION as i32
            || h_int > K_TREEMAP_MAX_DIMENSION as i32
            || (w_int as u64).saturating_mul(h_int as u64) > K_TREEMAP_MAX_PIXELS
        {
            out.clear();
            return (0, 0);
        }

        let out_width = w_int as u32;
        let out_height = h_int as u32;
        let pixel_count = (out_width as usize) * (out_height as usize);
        let byte_len = pixel_count * 4;
        if out.capacity() < byte_len {
            out.clear();
            out.reserve_exact(byte_len);
        }
        if out.len() != byte_len {
            out.resize(byte_len, 0);
        }
        let bg = <[u8; 4]>::from_bgra_u32(Self::canvas_bg_u32(options.dark_theme));
        let (pixels, _) = out.as_chunks_mut::<4>();
        pixels.fill(bg);
        self.render_into_pixels(tree, options, out_width, out_height, pixels);
        (out_width, out_height)
    }

    #[inline]
    fn canvas_bg_u32(dark_theme: bool) -> u32 {
        if dark_theme {
            Self::pack_bgra_premultiplied(
                0x12 as f32 / 255.0,
                0x15 as f32 / 255.0,
                0x1A as f32 / 255.0,
                1.0,
            )
        } else {
            Self::pack_bgra_premultiplied(
                0xF6 as f32 / 255.0,
                0xF8 as f32 / 255.0,
                0xFB as f32 / 255.0,
                1.0,
            )
        }
    }

    #[inline]
    fn apply_spotlight_and_scale(
        mut color: ColorF,
        spotlight_active: bool,
        matches: bool,
        dim_bg_r: f32,
        dim_bg_g: f32,
        dim_bg_b: f32,
    ) -> [f32; 3] {
        if spotlight_active {
            if matches {
                color.r = (color.r * 1.12).min(1.0);
                color.g = (color.g * 1.12).min(1.0);
                color.b = (color.b * 1.12).min(1.0);
            } else {
                let luma = 0.299 * color.r + 0.587 * color.g + 0.114 * color.b;
                let desat_r = color.r * 0.55 + luma * 0.45;
                let desat_g = color.g * 0.55 + luma * 0.45;
                let desat_b = color.b * 0.55 + luma * 0.45;
                color.r = desat_r * 0.25 + dim_bg_r * 0.12;
                color.g = desat_g * 0.25 + dim_bg_g * 0.12;
                color.b = desat_b * 0.25 + dim_bg_b * 0.12;
            }
        }
        [color.r * 255.0, color.g * 255.0, color.b * 255.0]
    }

    fn render_into_pixels<P: BgraPixel>(
        &self,
        tree: &StorageTree,
        options: &TreemapLayoutOptions,
        out_width: u32,
        out_height: u32,
        out_bgra: &mut [P],
    ) {
        let w_int = out_width as i32;
        let h_int = out_height as i32;
        let width_usize = out_width as usize;

        if options.show_folder_headers && !self.folder_regions.is_empty() {
            let header_fill = P::from_bgra_u32(if options.dark_theme {
                Self::pack_bgra_premultiplied(
                    0x1F as f32 / 255.0,
                    0x25 as f32 / 255.0,
                    0x30 as f32 / 255.0,
                    1.0,
                )
            } else {
                Self::pack_bgra_premultiplied(
                    0xE8 as f32 / 255.0,
                    0xED as f32 / 255.0,
                    0xF5 as f32 / 255.0,
                    1.0,
                )
            });
            let header_border = P::from_bgra_u32(if options.dark_theme {
                Self::pack_bgra_premultiplied(
                    0x2F as f32 / 255.0,
                    0x38 as f32 / 255.0,
                    0x48 as f32 / 255.0,
                    1.0,
                )
            } else {
                Self::pack_bgra_premultiplied(
                    0xCB as f32 / 255.0,
                    0xD5 as f32 / 255.0,
                    0xE1 as f32 / 255.0,
                    1.0,
                )
            });
            for reg in &self.folder_regions {
                if reg.header_rect.right <= reg.header_rect.left
                    || reg.header_rect.bottom <= reg.header_rect.top
                {
                    continue;
                }
                let x0 = (reg.header_rect.left.floor() as i32).clamp(0, w_int) as usize;
                let y0 = (reg.header_rect.top.floor() as i32).clamp(0, h_int);
                let x1 = (reg.header_rect.right.ceil() as i32).clamp(0, w_int) as usize;
                let y1 = (reg.header_rect.bottom.ceil() as i32).clamp(0, h_int);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                for py in y0..y1 {
                    let row_start = (py as usize) * width_usize;
                    let col = if py + 1 == y1 {
                        header_border
                    } else {
                        header_fill
                    };
                    out_bgra[row_start + x0..row_start + x1].fill(col);
                }
            }
        }

        const RAW_LX: f64 = -0.35;
        const RAW_LY: f64 = -0.45;
        const RAW_LZ: f64 = 0.82;
        let inv_light_len = 1.0 / (RAW_LX * RAW_LX + RAW_LY * RAW_LY + RAW_LZ * RAW_LZ).sqrt();
        let lx = (RAW_LX * inv_light_len) as f32;
        let ly = (RAW_LY * inv_light_len) as f32;
        let lz = (RAW_LZ * inv_light_len) as f32;

        let ia = options.ambient_light.clamp(0.05, 0.85);
        let is_diff = options.diffuse_light.clamp(0.10, 1.00);
        let ia_edge = ia * 0.88;
        let is_diff_edge = is_diff * 0.88;

        let spotlight_ext = options.highlight_ext_id != 0;
        let spotlight_cat = !spotlight_ext
            && options.highlight_category >= 0
            && (options.highlight_category as usize) < K_MAX_STORAGE_CATEGORIES;
        let spotlight_active = spotlight_ext || spotlight_cat;

        let dim_bg_r = if options.dark_theme {
            0x12 as f32 / 255.0
        } else {
            0xE8 as f32 / 255.0
        };
        let dim_bg_g = if options.dark_theme {
            0x15 as f32 / 255.0
        } else {
            0xED as f32 / 255.0
        };
        let dim_bg_b = if options.dark_theme {
            0x1A as f32 / 255.0
        } else {
            0xF3 as f32 / 255.0
        };

        // Precompute per-category palettes and lazy per-ext_id LUT once per render pass.
        let agg_rgb = Self::apply_spotlight_and_scale(
            ColorF::from_rgb(if options.dark_theme {
                0x4E5968
            } else {
                0x9BA7B6
            }),
            spotlight_active,
            false,
            dim_bg_r,
            dim_bg_g,
            dim_bg_b,
        );
        let dir_cat_rgb: [[f32; 3]; K_MAX_STORAGE_CATEGORIES] = std::array::from_fn(|c| {
            let base = Self::category_color(c as u8, options.dark_theme, options.colorblind_safe);
            Self::apply_spotlight_and_scale(
                base,
                spotlight_active,
                false,
                dim_bg_r,
                dim_bg_g,
                dim_bg_b,
            )
        });
        let file_no_ext_cat_rgb: [[f32; 3]; K_MAX_STORAGE_CATEGORIES] = std::array::from_fn(|c| {
            let base = Self::category_color(c as u8, options.dark_theme, options.colorblind_safe);
            let matches = spotlight_cat && c == options.highlight_category as usize;
            Self::apply_spotlight_and_scale(
                base,
                spotlight_active,
                matches,
                dim_bg_r,
                dim_bg_g,
                dim_bg_b,
            )
        });

        let mut ext_lut: Vec<(u8, [f32; 3])> = if options.colorblind_safe {
            Vec::new()
        } else {
            vec![(u8::MAX, [0.0; 3]); tree.extensions.len()]
        };

        for tile in &self.leaf_tiles {
            let x0 = (tile.rect.left.floor() as i32).clamp(0, w_int);
            let y0 = (tile.rect.top.floor() as i32).clamp(0, h_int);
            let x1 = (tile.rect.right.ceil() as i32).clamp(0, w_int);
            let y1 = (tile.rect.bottom.ceil() as i32).clamp(0, h_int);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }

            let [br, bg, bb] = if tile.is_aggregated {
                agg_rgb
            } else {
                let cat_idx = if usize::from(tile.category_index) < K_MAX_STORAGE_CATEGORIES {
                    usize::from(tile.category_index)
                } else {
                    usize::from(K_STORAGE_CATEGORY_OTHER)
                };
                if tile.is_dir {
                    dir_cat_rgb[cat_idx]
                } else if tile.ext_id == 0 || options.colorblind_safe {
                    if spotlight_ext {
                        let base = Self::category_color(
                            tile.category_index,
                            options.dark_theme,
                            options.colorblind_safe,
                        );
                        Self::apply_spotlight_and_scale(
                            base,
                            true,
                            tile.ext_id == options.highlight_ext_id,
                            dim_bg_r,
                            dim_bg_g,
                            dim_bg_b,
                        )
                    } else {
                        file_no_ext_cat_rgb[cat_idx]
                    }
                } else {
                    let eid = usize::from(tile.ext_id);
                    if let Some(slot) = ext_lut.get_mut(eid)
                        && slot.0 == tile.category_index
                    {
                        slot.1
                    } else {
                        let base = Self::extension_color(
                            tree.extension_of(tile.ext_id),
                            tile.category_index,
                            options.dark_theme,
                            false,
                            options.color_by_extension,
                        );
                        let matches = if spotlight_ext {
                            tile.ext_id == options.highlight_ext_id
                        } else if spotlight_cat {
                            tile.category_index == options.highlight_category as u8
                        } else {
                            false
                        };
                        let rgb = Self::apply_spotlight_and_scale(
                            base,
                            spotlight_active,
                            matches,
                            dim_bg_r,
                            dim_bg_g,
                            dim_bg_b,
                        );
                        if let Some(slot) = ext_lut.get_mut(eid)
                            && slot.0 == u8::MAX
                        {
                            *slot = (tile.category_index, rgb);
                        }
                        rgb
                    }
                }
            };

            let CushionSurface { ax, bx, ay, by } = tile.cushion;
            let dnx = (-2.0 * ax) as f32;
            let dny = (-2.0 * ay) as f32;
            // Compute initial normal in f64 to avoid catastrophic cancellation at high coordinates.
            let nx_start = (-(2.0 * ax * (f64::from(x0) + 0.5) + bx)) as f32;
            let mut ny = (-(2.0 * ay * (f64::from(y0) + 0.5) + by)) as f32;
            let draw_edge_hairline = (x1 - x0 >= 4) && (y1 - y0 >= 4);
            let x0_u = x0 as usize;
            let x1_u = x1 as usize;
            let span_len = x1_u - x0_u;

            for py in y0..y1 {
                let ny2_plus_1 = ny * ny + 1.0;
                let ny_ly_plus_lz = ny * ly + lz;
                let bottom_edge = draw_edge_hairline && (py + 1 == y1);
                let row_start = (py as usize) * width_usize;
                let row = &mut out_bgra[row_start + x0_u..row_start + x1_u];
                let mut nx = nx_start;

                if bottom_edge {
                    for dst in row.iter_mut() {
                        let dot = (nx * lx + ny_ly_plus_lz).max(0.0);
                        let intensity = (ia_edge
                            + is_diff_edge * (dot * fast_inv_sqrt(nx * nx + ny2_plus_1)))
                        .min(1.08);
                        let r = (br * intensity + 0.5).min(255.0) as u8;
                        let g = (bg * intensity + 0.5).min(255.0) as u8;
                        let b = (bb * intensity + 0.5).min(255.0) as u8;
                        *dst = P::from_rgb_opaque(r, g, b);
                        nx += dnx;
                    }
                } else {
                    let inner_len = if draw_edge_hairline {
                        span_len - 1
                    } else {
                        span_len
                    };
                    for dst in &mut row[..inner_len] {
                        let dot = (nx * lx + ny_ly_plus_lz).max(0.0);
                        let intensity =
                            (ia + is_diff * (dot * fast_inv_sqrt(nx * nx + ny2_plus_1))).min(1.08);
                        let r = (br * intensity + 0.5).min(255.0) as u8;
                        let g = (bg * intensity + 0.5).min(255.0) as u8;
                        let b = (bb * intensity + 0.5).min(255.0) as u8;
                        *dst = P::from_rgb_opaque(r, g, b);
                        nx += dnx;
                    }
                    if draw_edge_hairline {
                        let dot = (nx * lx + ny_ly_plus_lz).max(0.0);
                        let intensity = (ia_edge
                            + is_diff_edge * (dot * fast_inv_sqrt(nx * nx + ny2_plus_1)))
                        .min(1.08);
                        let r = (br * intensity + 0.5).min(255.0) as u8;
                        let g = (bg * intensity + 0.5).min(255.0) as u8;
                        let b = (bb * intensity + 0.5).min(255.0) as u8;
                        row[inner_len] = P::from_rgb_opaque(r, g, b);
                    }
                }
                ny += dny;
            }
        }
    }

    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> TreemapHitResult {
        if self.leaf_tiles.is_empty()
            || self.grid_offsets.is_empty()
            || x < 0.0
            || y < 0.0
            || x >= self.width
            || y >= self.height
        {
            return TreemapHitResult::default();
        }
        let scale_x = Self::GRID_COLS as f32 / self.width;
        let scale_y = Self::GRID_ROWS as f32 / self.height;
        let gx = ((x * scale_x).floor() as i32).clamp(0, Self::GRID_COLS as i32 - 1) as u32;
        let gy = ((y * scale_y).floor() as i32).clamp(0, Self::GRID_ROWS as i32 - 1) as u32;

        let cell = (gy * Self::GRID_COLS + gx) as usize;
        let begin = self.grid_offsets[cell] as usize;
        let end = self.grid_offsets[cell + 1] as usize;

        for &ti in &self.grid_tile_indices[begin..end] {
            if self.leaf_rects[ti as usize].contains(x, y) {
                let tile = &self.leaf_tiles[ti as usize];
                return TreemapHitResult {
                    hit: true,
                    tile_index: ti,
                    node_idx: tile.node_idx,
                    parent_node_idx: tile.parent_node_idx,
                    tile_rect: tile.rect,
                    parent_rect: tile.parent_rect,
                    is_aggregated: tile.is_aggregated,
                    aggregated_count: tile.aggregated_count,
                };
            }
        }
        TreemapHitResult::default()
    }

    #[must_use]
    pub fn try_get_node_rect(&self, node_idx: u32) -> Option<RectF> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        if node_idx == self.root_node_idx {
            return Some(RectF::new(0.0, 0.0, self.width, self.height));
        }
        for reg in &self.folder_regions {
            if reg.node_idx == node_idx {
                return Some(reg.rect);
            }
        }
        for tile in &self.leaf_tiles {
            if !tile.is_aggregated && tile.node_idx == node_idx {
                return Some(tile.rect);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode};

    #[test]
    fn render_into_bgra_bytes_matches_render_to_bgra_buffer_bit_for_bit() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\".to_owned();
        let (o0, l0) = tree.append_name("C:");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 6,
            name_offset: o0,
            name_len: l0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        for (i, ext) in [".rs", ".mp4", ".png", ".pdf", ".zip", ""]
            .iter()
            .enumerate()
        {
            let name = format!("f_{i}{ext}");
            let (off, len) = tree.append_name(&name);
            let (ext_id, cat) = tree.intern_extension_for_name(&name);
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                name_offset: off,
                name_len: len,
                ext_id,
                category_index: cat,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: ((i + 1) as u64) * 100_000,
                allocated_bytes: ((i + 1) as u64) * 102_400,
                file_count: 1,
                ..Default::default()
            });
        }
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);

        let opts = TreemapLayoutOptions {
            width: 320.0,
            height: 200.0,
            color_by_extension: true,
            show_folder_headers: true,
            ..Default::default()
        };
        let mut tm = CushionTreemap::new();
        tm.build_layout(&tree, &opts);
        let (u32_buf, w1, h1) = tm.render_to_bgra_buffer(&tree, &opts);
        let mut byte_buf = Vec::new();
        let (w2, h2) = tm.render_into_bgra_bytes(&tree, &opts, &mut byte_buf);
        assert_eq!((w1, h1), (w2, h2));
        assert_eq!(byte_buf.len(), u32_buf.len() * 4);
        for (px_u32, chunk) in u32_buf.iter().zip(byte_buf.as_chunks::<4>().0.iter()) {
            assert_eq!(px_u32.to_le_bytes(), *chunk);
        }
        // Hit test verifies spatial grid finds every leaf center.
        for tile in tm.leaf_tiles() {
            let cx = 0.5 * (tile.rect.left + tile.rect.right);
            let cy = 0.5 * (tile.rect.top + tile.rect.bottom);
            let hit = tm.hit_test(cx, cy);
            assert!(hit.hit);
            assert_eq!(hit.node_idx, tile.node_idx);
        }

        // Verify fast_inv_sqrt relative error is < 0.2% across the full cushion domain [1.0, 1e6].
        for i in 0..1000u32 {
            let x = 1.0f32 + (i as f32) * (i as f32) * 0.5;
            let exact = 1.0 / f64::from(x).sqrt();
            let approx = f64::from(fast_inv_sqrt(x));
            let rel_err = (approx - exact).abs() / exact;
            assert!(rel_err < 0.002, "x={x} rel_err={rel_err}");
        }
    }

    #[test]
    fn u6_pixel_budget_clamps_oversized_dimensions_preserving_aspect_and_layout_cancels() {
        let (w1, h1) = clamp_treemap_dimensions_to_budget(
            16_384,
            16_384,
            K_TREEMAP_MAX_PIXELS,
            K_TREEMAP_MAX_DIMENSION,
        );
        assert_eq!((w1, h1), (4096, 4096));
        assert!(u64::from(w1) * u64::from(h1) <= K_TREEMAP_MAX_PIXELS);

        let (w2, h2) = clamp_treemap_dimensions_to_budget(
            16_384,
            4_096,
            K_TREEMAP_MAX_PIXELS,
            K_TREEMAP_MAX_DIMENSION,
        );
        assert_eq!((w2, h2), (8192, 2048));
        assert!(u64::from(w2) * u64::from(h2) <= K_TREEMAP_MAX_PIXELS);

        // Normal 4K fits natively within budget.
        let (w3, h3) = clamp_treemap_dimensions_to_budget(
            3840,
            2160,
            K_TREEMAP_MAX_PIXELS,
            K_TREEMAP_MAX_DIMENSION,
        );
        assert_eq!((w3, h3), (3840, 2160));

        // Cancellable layout exits immediately when cancelled.
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\".to_owned();
        let (o0, l0) = tree.append_name("C:");
        let (o1, l1) = tree.append_name("a.bin");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: o0,
            name_len: l0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: o1,
            name_len: l1,
            logical_bytes: 1024,
            allocated_bytes: 1024,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 1);
        let mut tm = CushionTreemap::new();
        let ok = tm.build_layout_cancellable(
            &tree,
            &TreemapLayoutOptions {
                width: 400.0,
                height: 300.0,
                ..Default::default()
            },
            || true,
        );
        assert!(!ok);
        assert!(tm.leaf_tiles().is_empty());
    }
}
