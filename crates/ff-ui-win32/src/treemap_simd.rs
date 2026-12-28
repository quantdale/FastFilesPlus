//! 4-wide SSE2 + multi-threaded horizontal-stripe `CushionTreemap` BGRA8 rasterizer.
//!
//! Mirrors C++ `CushionTreemap::RenderToBgraBuffer` (`CushionTreemap.cpp`, commit `844a7ce`)
//! while keeping `ff-ui-core` strictly `#![forbid(unsafe_code)]`.

use std::sync::atomic::{AtomicBool, Ordering};

use ff_ui_core::storage::{
    CushionSurface, CushionTreemap, K_STORAGE_CATEGORY_COUNT, K_STORAGE_CATEGORY_OTHER,
    K_TREEMAP_MAX_DIMENSION, K_TREEMAP_MAX_PIXELS, StorageTree, TreemapFolderRegion,
    TreemapLayoutOptions, TreemapLeafTile,
};
use ff_ui_core::ui_theme::ColorF;

const K_MAX_DIMENSION: i32 = K_TREEMAP_MAX_DIMENSION as i32;
const K_MIN_MT_PIXELS: usize = 128 * 128;
const K_MIN_MT_TILES: usize = 64;
const K_MAX_STRIPES: usize = 6;

/// Premultiplied BGRA8 4-byte pixel representation (`u32` or `[u8; 4]` in LE memory).
trait SimdBgraPixel: Copy + Send + Sync {
    fn from_u32(v: u32) -> Self;
    fn as_u32_mut_ptr(slice: &mut [Self]) -> *mut u32;
}

impl SimdBgraPixel for u32 {
    #[inline(always)]
    fn from_u32(v: u32) -> Self {
        v
    }

    #[inline(always)]
    fn as_u32_mut_ptr(slice: &mut [Self]) -> *mut u32 {
        slice.as_mut_ptr()
    }
}

impl SimdBgraPixel for [u8; 4] {
    #[inline(always)]
    fn from_u32(v: u32) -> Self {
        v.to_le_bytes()
    }

    #[inline(always)]
    fn as_u32_mut_ptr(slice: &mut [Self]) -> *mut u32 {
        slice.as_mut_ptr().cast::<u32>()
    }
}

/// Shared read-only frame parameters computed once per rasterization pass.
struct RenderContext<'a> {
    tree: &'a StorageTree,
    options: &'a TreemapLayoutOptions,
    folder_regions: &'a [TreemapFolderRegion],
    leaf_tiles: &'a [TreemapLeafTile],
    w_int: i32,
    h_int: i32,
    stride: usize,
    canvas_bg: u32,
    header_fill: u32,
    header_border: u32,
    lx: f32,
    ly: f32,
    lz: f32,
    ia: f32,
    is_diff: f32,
    spotlight_ext: bool,
    spotlight_cat: bool,
    spotlight_active: bool,
    dim_bg_r: f32,
    dim_bg_g: f32,
    dim_bg_b: f32,
    agg_rgb: [f32; 3],
    dir_cat_rgb: [[f32; 3]; K_STORAGE_CATEGORY_COUNT],
    file_no_ext_cat_rgb: [[f32; 3]; K_STORAGE_CATEGORY_COUNT],
    ext_lut: Vec<(u8, [f32; 3])>,
}

#[inline]
fn canvas_bg_u32(dark_theme: bool) -> u32 {
    if dark_theme {
        CushionTreemap::pack_bgra_premultiplied(
            0x12 as f32 / 255.0,
            0x15 as f32 / 255.0,
            0x1A as f32 / 255.0,
            1.0,
        )
    } else {
        CushionTreemap::pack_bgra_premultiplied(
            0xF6 as f32 / 255.0,
            0xF8 as f32 / 255.0,
            0xFB as f32 / 255.0,
            1.0,
        )
    }
}

#[inline]
fn header_colors(dark_theme: bool) -> (u32, u32) {
    let fill = if dark_theme {
        CushionTreemap::pack_bgra_premultiplied(
            0x1F as f32 / 255.0,
            0x25 as f32 / 255.0,
            0x30 as f32 / 255.0,
            1.0,
        )
    } else {
        CushionTreemap::pack_bgra_premultiplied(
            0xE8 as f32 / 255.0,
            0xED as f32 / 255.0,
            0xF5 as f32 / 255.0,
            1.0,
        )
    };
    let border = if dark_theme {
        CushionTreemap::pack_bgra_premultiplied(
            0x2F as f32 / 255.0,
            0x38 as f32 / 255.0,
            0x48 as f32 / 255.0,
            1.0,
        )
    } else {
        CushionTreemap::pack_bgra_premultiplied(
            0xCB as f32 / 255.0,
            0xD5 as f32 / 255.0,
            0xE1 as f32 / 255.0,
            1.0,
        )
    };
    (fill, border)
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

impl<'a> RenderContext<'a> {
    fn new(
        treemap: &'a CushionTreemap,
        tree: &'a StorageTree,
        options: &'a TreemapLayoutOptions,
        w_int: i32,
        h_int: i32,
    ) -> Self {
        const RAW_LX: f64 = -0.35;
        const RAW_LY: f64 = -0.45;
        const RAW_LZ: f64 = 0.82;
        let inv_light_len = 1.0 / (RAW_LX * RAW_LX + RAW_LY * RAW_LY + RAW_LZ * RAW_LZ).sqrt();
        let lx = (RAW_LX * inv_light_len) as f32;
        let ly = (RAW_LY * inv_light_len) as f32;
        let lz = (RAW_LZ * inv_light_len) as f32;

        let ia = options.ambient_light.clamp(0.05, 0.85);
        let is_diff = options.diffuse_light.clamp(0.10, 1.00);

        let spotlight_ext = options.highlight_ext_id != 0;
        let spotlight_cat = !spotlight_ext
            && options.highlight_category >= 0
            && (options.highlight_category as usize) < K_STORAGE_CATEGORY_COUNT;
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

        let agg_rgb = apply_spotlight_and_scale(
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
        let dir_cat_rgb: [[f32; 3]; K_STORAGE_CATEGORY_COUNT] = std::array::from_fn(|c| {
            let base = CushionTreemap::category_color(
                c as u8,
                options.dark_theme,
                options.colorblind_safe,
            );
            apply_spotlight_and_scale(base, spotlight_active, false, dim_bg_r, dim_bg_g, dim_bg_b)
        });
        let file_no_ext_cat_rgb: [[f32; 3]; K_STORAGE_CATEGORY_COUNT] = std::array::from_fn(|c| {
            let base = CushionTreemap::category_color(
                c as u8,
                options.dark_theme,
                options.colorblind_safe,
            );
            let matches = spotlight_cat && c == options.highlight_category as usize;
            apply_spotlight_and_scale(
                base,
                spotlight_active,
                matches,
                dim_bg_r,
                dim_bg_g,
                dim_bg_b,
            )
        });

        let mut ext_lut = Vec::new();
        if !options.colorblind_safe && tree.extensions.len() > 1 {
            ext_lut.resize(tree.extensions.len(), (u8::MAX, [0.0; 3]));
            for (id, ext_lower) in tree.extensions.iter().enumerate().skip(1) {
                if ext_lower.is_empty() {
                    continue;
                }
                let cat = StorageTree::classify_extension(ext_lower);
                let base = CushionTreemap::extension_color(
                    ext_lower,
                    cat,
                    options.dark_theme,
                    false,
                    options.color_by_extension,
                );
                let matches = if spotlight_ext {
                    id as u16 == options.highlight_ext_id
                } else if spotlight_cat {
                    cat == options.highlight_category as u8
                } else {
                    false
                };
                ext_lut[id] = (
                    cat,
                    apply_spotlight_and_scale(
                        base,
                        spotlight_active,
                        matches,
                        dim_bg_r,
                        dim_bg_g,
                        dim_bg_b,
                    ),
                );
            }
        }

        let (header_fill, header_border) = header_colors(options.dark_theme);
        Self {
            tree,
            options,
            folder_regions: treemap.folder_regions(),
            leaf_tiles: treemap.leaf_tiles(),
            w_int,
            h_int,
            stride: w_int as usize,
            canvas_bg: canvas_bg_u32(options.dark_theme),
            header_fill,
            header_border,
            lx,
            ly,
            lz,
            ia,
            is_diff,
            spotlight_ext,
            spotlight_cat,
            spotlight_active,
            dim_bg_r,
            dim_bg_g,
            dim_bg_b,
            agg_rgb,
            dir_cat_rgb,
            file_no_ext_cat_rgb,
            ext_lut,
        }
    }

    #[inline]
    fn resolve_tile_rgb(&self, tile: &TreemapLeafTile) -> [f32; 3] {
        if tile.is_aggregated {
            return self.agg_rgb;
        }
        let cat_idx = if usize::from(tile.category_index) < K_STORAGE_CATEGORY_COUNT {
            usize::from(tile.category_index)
        } else {
            usize::from(K_STORAGE_CATEGORY_OTHER)
        };
        if tile.is_dir {
            return self.dir_cat_rgb[cat_idx];
        }
        if tile.ext_id == 0 || self.options.colorblind_safe {
            if self.spotlight_ext {
                let base = CushionTreemap::category_color(
                    tile.category_index,
                    self.options.dark_theme,
                    self.options.colorblind_safe,
                );
                return apply_spotlight_and_scale(
                    base,
                    true,
                    tile.ext_id == self.options.highlight_ext_id,
                    self.dim_bg_r,
                    self.dim_bg_g,
                    self.dim_bg_b,
                );
            }
            return self.file_no_ext_cat_rgb[cat_idx];
        }
        let eid = usize::from(tile.ext_id);
        if let Some(&(lut_cat, lut_rgb)) = self.ext_lut.get(eid)
            && lut_cat == tile.category_index
        {
            return lut_rgb;
        }
        let base = CushionTreemap::extension_color(
            self.tree.extension_of(tile.ext_id),
            tile.category_index,
            self.options.dark_theme,
            false,
            self.options.color_by_extension,
        );
        let matches = if self.spotlight_ext {
            tile.ext_id == self.options.highlight_ext_id
        } else if self.spotlight_cat {
            tile.category_index == self.options.highlight_category as u8
        } else {
            false
        };
        apply_spotlight_and_scale(
            base,
            self.spotlight_active,
            matches,
            self.dim_bg_r,
            self.dim_bg_g,
            self.dim_bg_b,
        )
    }

    fn render_stripe_bg_and_headers<P: SimdBgraPixel>(
        &self,
        stripe: &mut [P],
        stripe_y0: i32,
        stripe_y1: i32,
    ) {
        stripe.fill(P::from_u32(self.canvas_bg));

        if !self.options.show_folder_headers || self.folder_regions.is_empty() {
            return;
        }
        let header_fill = P::from_u32(self.header_fill);
        let header_border = P::from_u32(self.header_border);
        let stripe_top_f = stripe_y0 as f32;
        let stripe_bot_f = stripe_y1 as f32;

        for reg in self.folder_regions {
            if reg.header_rect.right <= reg.header_rect.left
                || reg.header_rect.bottom <= reg.header_rect.top
                || reg.header_rect.bottom <= stripe_top_f
                || reg.header_rect.top >= stripe_bot_f
            {
                continue;
            }
            let x0 = (reg.header_rect.left.floor() as i32).clamp(0, self.w_int) as usize;
            let y0 = (reg.header_rect.top.floor() as i32).clamp(0, self.h_int);
            let x1 = (reg.header_rect.right.ceil() as i32).clamp(0, self.w_int) as usize;
            let y1 = (reg.header_rect.bottom.ceil() as i32).clamp(0, self.h_int);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let py_begin = y0.max(stripe_y0);
            let py_end = y1.min(stripe_y1);
            for py in py_begin..py_end {
                let row_start = ((py - stripe_y0) as usize) * self.stride;
                let col = if py + 1 == y1 {
                    header_border
                } else {
                    header_fill
                };
                stripe[row_start + x0..row_start + x1].fill(col);
            }
        }
    }
}

#[inline(always)]
fn fast_rsqrt_scalar(x: f32) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE/SSE2 is guaranteed on all x86_64 targets; `_mm_rsqrt_ss` + 1 NR step
        // operates purely on scalar register values.
        unsafe {
            use std::arch::x86_64::*;
            let vx = _mm_set_ss(x);
            let y = _mm_rsqrt_ss(vx);
            let half_x = _mm_mul_ss(_mm_set_ss(0.5), vx);
            let y2 = _mm_mul_ss(y, y);
            let refined = _mm_mul_ss(y, _mm_sub_ss(_mm_set_ss(1.5), _mm_mul_ss(half_x, y2)));
            _mm_cvtss_f32(refined)
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let half_x = 0.5 * x;
        let y = f32::from_bits(0x5f37_59df - (x.to_bits() >> 1));
        y * (1.5 - half_x * y * y)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
// SAFETY: Caller guarantees `stripe_ptr` points to `(stripe_y1 - stripe_y0) * ctx.stride`
// valid writable 4-byte BGRA pixels (`[u8; 4]` or `u32` in LE layout).
unsafe fn render_tile_in_stripe_sse2(
    ctx: &RenderContext<'_>,
    tile: &TreemapLeafTile,
    stripe_ptr: *mut u32,
    stripe_y0: i32,
    stripe_y1: i32,
) {
    use std::arch::x86_64::*;

    let x0 = (tile.rect.left.floor() as i32).clamp(0, ctx.w_int);
    let y0 = (tile.rect.top.floor() as i32).clamp(0, ctx.h_int);
    let x1 = (tile.rect.right.ceil() as i32).clamp(0, ctx.w_int);
    let y1 = (tile.rect.bottom.ceil() as i32).clamp(0, ctx.h_int);
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let py_begin = y0.max(stripe_y0);
    let py_end = y1.min(stripe_y1);
    if py_end <= py_begin {
        return;
    }

    let [br, bg, bb] = ctx.resolve_tile_rgb(tile);
    let CushionSurface { ax, bx, ay, by } = tile.cushion;
    let dnx = (-2.0 * ax) as f32;
    let nx_start = (-(2.0 * ax * (f64::from(x0) + 0.5) + bx)) as f32;
    let draw_edge_hairline = (x1 - x0 >= 4) && (y1 - y0 >= 4);

    let v_lx = _mm_set1_ps(ctx.lx);
    let v_zero = _mm_setzero_ps();
    let v_half = _mm_set1_ps(0.5);
    let v_one_point_five = _mm_set1_ps(1.5);
    let v_max_intensity = _mm_set1_ps(1.08);
    let v_255 = _mm_set1_ps(255.0);
    let v_alpha_mask = _mm_set1_epi32(0xFF00_0000u32 as i32);

    let v_br = _mm_set1_ps(br);
    let v_bg = _mm_set1_ps(bg);
    let v_bb = _mm_set1_ps(bb);
    let v_dnx4 = _mm_set1_ps(dnx * 4.0);
    let v_nx_start4 = _mm_set_ps(
        nx_start + dnx * 3.0,
        nx_start + dnx * 2.0,
        nx_start + dnx,
        nx_start,
    );

    let lx = ctx.lx;
    let ly = ctx.ly;
    let lz = ctx.lz;
    let ia = ctx.ia;
    let is_diff = ctx.is_diff;
    let stride = ctx.stride;

    for py in py_begin..py_end {
        let ny = (-(2.0 * ay * (f64::from(py) + 0.5) + by)) as f32;
        let ny2_plus_1 = ny * ny + 1.0;
        let ny_ly_plus_lz = ny * ly + lz;
        let bottom_edge = draw_edge_hairline && (py + 1 == y1);

        let row_scale = if bottom_edge { 0.88f32 } else { 1.0f32 };
        let ia_row = ia * row_scale;
        let is_row = is_diff * row_scale;
        let x_main_end = if draw_edge_hairline && !bottom_edge {
            x1 - 1
        } else {
            x1
        };

        // SAFETY: `py` is in `[stripe_y0, stripe_y1)` so `(py - stripe_y0) * stride` is in bounds.
        let row_ptr = unsafe { stripe_ptr.add(((py - stripe_y0) as usize) * stride) };
        let mut px = x0;

        if x_main_end - x0 >= 4 {
            let v_ny2_plus_1 = _mm_set1_ps(ny2_plus_1);
            let v_ny_ly_plus_lz = _mm_set1_ps(ny_ly_plus_lz);
            let v_ia_row = _mm_set1_ps(ia_row);
            let v_is_row = _mm_set1_ps(is_row);
            let mut v_nx = v_nx_start4;

            while px + 4 <= x_main_end {
                let v_dot = _mm_add_ps(_mm_mul_ps(v_nx, v_lx), v_ny_ly_plus_lz);
                let v_dot_pos = _mm_max_ps(v_dot, v_zero);
                let v_len_sq = _mm_add_ps(_mm_mul_ps(v_nx, v_nx), v_ny2_plus_1);
                let mut v_inv_len = _mm_rsqrt_ps(v_len_sq);
                // One Newton-Raphson refinement step matching C++ RenderToBgraBuffer.
                v_inv_len = _mm_mul_ps(
                    v_inv_len,
                    _mm_sub_ps(
                        v_one_point_five,
                        _mm_mul_ps(
                            _mm_mul_ps(v_half, v_len_sq),
                            _mm_mul_ps(v_inv_len, v_inv_len),
                        ),
                    ),
                );

                let v_int = _mm_min_ps(
                    _mm_add_ps(
                        v_ia_row,
                        _mm_mul_ps(v_is_row, _mm_mul_ps(v_dot_pos, v_inv_len)),
                    ),
                    v_max_intensity,
                );

                let v_r = _mm_min_ps(_mm_add_ps(_mm_mul_ps(v_br, v_int), v_half), v_255);
                let v_g = _mm_min_ps(_mm_add_ps(_mm_mul_ps(v_bg, v_int), v_half), v_255);
                let v_b = _mm_min_ps(_mm_add_ps(_mm_mul_ps(v_bb, v_int), v_half), v_255);

                let i_r = _mm_cvttps_epi32(v_r);
                let i_g = _mm_cvttps_epi32(v_g);
                let i_b = _mm_cvttps_epi32(v_b);
                let packed = _mm_or_si128(
                    v_alpha_mask,
                    _mm_or_si128(
                        _mm_slli_epi32(i_r, 16),
                        _mm_or_si128(_mm_slli_epi32(i_g, 8), i_b),
                    ),
                );
                // SAFETY: `px + 4 <= x_main_end <= ctx.w_int == stride`; unaligned 16-byte store
                // writes 4 consecutive BGRA pixels inside the current row.
                unsafe {
                    _mm_storeu_si128(row_ptr.add(px as usize).cast::<__m128i>(), packed);
                }

                v_nx = _mm_add_ps(v_nx, v_dnx4);
                px += 4;
            }
        }

        let mut nx = nx_start + dnx * ((px - x0) as f32);
        while px < x_main_end {
            let dot = nx * lx + ny_ly_plus_lz;
            let mut intensity = ia_row;
            if dot > 0.0 {
                intensity += is_row * (dot * fast_rsqrt_scalar(nx * nx + ny2_plus_1));
            }
            if intensity > 1.08 {
                intensity = 1.08;
            }
            let r = (br * intensity + 0.5).min(255.0) as u32;
            let g = (bg * intensity + 0.5).min(255.0) as u32;
            let b = (bb * intensity + 0.5).min(255.0) as u32;
            let packed = 0xFF00_0000u32 | (r << 16) | (g << 8) | b;
            // SAFETY: `px < x_main_end <= ctx.w_int`; unaligned write supports both `u32` and `[u8; 4]`.
            unsafe {
                row_ptr.add(px as usize).write_unaligned(packed);
            }
            nx += dnx;
            px += 1;
        }

        if x_main_end < x1 {
            let dot = nx * lx + ny_ly_plus_lz;
            let mut intensity = ia * 0.88;
            if dot > 0.0 {
                intensity += (is_diff * 0.88) * (dot * fast_rsqrt_scalar(nx * nx + ny2_plus_1));
            }
            if intensity > 1.08 {
                intensity = 1.08;
            }
            let r = (br * intensity + 0.5).min(255.0) as u32;
            let g = (bg * intensity + 0.5).min(255.0) as u32;
            let b = (bb * intensity + 0.5).min(255.0) as u32;
            let packed = 0xFF00_0000u32 | (r << 16) | (g << 8) | b;
            // SAFETY: `x_main_end == x1 - 1 < ctx.w_int`.
            unsafe {
                row_ptr.add(x_main_end as usize).write_unaligned(packed);
            }
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn render_tile_in_stripe_scalar<P: SimdBgraPixel>(
    ctx: &RenderContext<'_>,
    tile: &TreemapLeafTile,
    stripe: &mut [P],
    stripe_y0: i32,
    stripe_y1: i32,
) {
    let x0 = (tile.rect.left.floor() as i32).clamp(0, ctx.w_int);
    let y0 = (tile.rect.top.floor() as i32).clamp(0, ctx.h_int);
    let x1 = (tile.rect.right.ceil() as i32).clamp(0, ctx.w_int);
    let y1 = (tile.rect.bottom.ceil() as i32).clamp(0, ctx.h_int);
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let py_begin = y0.max(stripe_y0);
    let py_end = y1.min(stripe_y1);
    if py_end <= py_begin {
        return;
    }

    let [br, bg, bb] = ctx.resolve_tile_rgb(tile);
    let CushionSurface { ax, bx, ay, by } = tile.cushion;
    let dnx = (-2.0 * ax) as f32;
    let nx_start = (-(2.0 * ax * (f64::from(x0) + 0.5) + bx)) as f32;
    let draw_edge_hairline = (x1 - x0 >= 4) && (y1 - y0 >= 4);

    for py in py_begin..py_end {
        let ny = (-(2.0 * ay * (f64::from(py) + 0.5) + by)) as f32;
        let ny2_plus_1 = ny * ny + 1.0;
        let ny_ly_plus_lz = ny * ctx.ly + ctx.lz;
        let bottom_edge = draw_edge_hairline && (py + 1 == y1);
        let row_scale = if bottom_edge { 0.88f32 } else { 1.0f32 };
        let ia_row = ctx.ia * row_scale;
        let is_row = ctx.is_diff * row_scale;
        let x_main_end = if draw_edge_hairline && !bottom_edge {
            x1 - 1
        } else {
            x1
        };

        let row_start = ((py - stripe_y0) as usize) * ctx.stride;
        let mut nx = nx_start;
        for px in x0..x_main_end {
            let dot = nx * ctx.lx + ny_ly_plus_lz;
            let mut intensity = ia_row;
            if dot > 0.0 {
                intensity += is_row * (dot * fast_rsqrt_scalar(nx * nx + ny2_plus_1));
            }
            intensity = intensity.min(1.08);
            let r = (br * intensity + 0.5).min(255.0) as u32;
            let g = (bg * intensity + 0.5).min(255.0) as u32;
            let b = (bb * intensity + 0.5).min(255.0) as u32;
            stripe[row_start + px as usize] =
                P::from_u32(0xFF00_0000u32 | (r << 16) | (g << 8) | b);
            nx += dnx;
        }
        if x_main_end < x1 {
            let dot = nx * ctx.lx + ny_ly_plus_lz;
            let mut intensity = ctx.ia * 0.88;
            if dot > 0.0 {
                intensity += (ctx.is_diff * 0.88) * (dot * fast_rsqrt_scalar(nx * nx + ny2_plus_1));
            }
            intensity = intensity.min(1.08);
            let r = (br * intensity + 0.5).min(255.0) as u32;
            let g = (bg * intensity + 0.5).min(255.0) as u32;
            let b = (bb * intensity + 0.5).min(255.0) as u32;
            stripe[row_start + x_main_end as usize] =
                P::from_u32(0xFF00_0000u32 | (r << 16) | (g << 8) | b);
        }
    }
}

fn render_stripe_tiles<P: SimdBgraPixel>(
    ctx: &RenderContext<'_>,
    stripe: &mut [P],
    stripe_y0: i32,
    stripe_y1: i32,
    tile_indices: Option<&[u32]>,
    cancel: Option<&AtomicBool>,
) -> bool {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return false;
    }
    ctx.render_stripe_bg_and_headers(stripe, stripe_y0, stripe_y1);

    #[cfg(target_arch = "x86_64")]
    {
        let stripe_ptr = P::as_u32_mut_ptr(stripe);
        match tile_indices {
            Some(indices) => {
                for (i, &ti) in indices.iter().enumerate() {
                    if (i & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return false;
                    }
                    let tile = &ctx.leaf_tiles[ti as usize];
                    // SAFETY: SSE2 is guaranteed on x86_64 and `stripe` has exact length
                    // `(stripe_y1 - stripe_y0) * ctx.stride` 4-byte BGRA pixels.
                    unsafe {
                        render_tile_in_stripe_sse2(ctx, tile, stripe_ptr, stripe_y0, stripe_y1);
                    }
                }
            }
            None => {
                for (i, tile) in ctx.leaf_tiles.iter().enumerate() {
                    if (i & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return false;
                    }
                    // SAFETY: SSE2 is guaranteed on x86_64 and `stripe` has exact length
                    // `(stripe_y1 - stripe_y0) * ctx.stride` 4-byte BGRA pixels.
                    unsafe {
                        render_tile_in_stripe_sse2(ctx, tile, stripe_ptr, stripe_y0, stripe_y1);
                    }
                }
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        match tile_indices {
            Some(indices) => {
                for (i, &ti) in indices.iter().enumerate() {
                    if (i & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return false;
                    }
                    let tile = &ctx.leaf_tiles[ti as usize];
                    render_tile_in_stripe_scalar(ctx, tile, stripe, stripe_y0, stripe_y1);
                }
            }
            None => {
                for (i, tile) in ctx.leaf_tiles.iter().enumerate() {
                    if (i & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return false;
                    }
                    render_tile_in_stripe_scalar(ctx, tile, stripe, stripe_y0, stripe_y1);
                }
            }
        }
    }
    !cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn render_into_pixels<P: SimdBgraPixel>(
    treemap: &CushionTreemap,
    tree: &StorageTree,
    options: &TreemapLayoutOptions,
    w_int: i32,
    h_int: i32,
    pixels: &mut [P],
    cancel: Option<&AtomicBool>,
) -> bool {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return false;
    }
    let ctx = RenderContext::new(treemap, tree, options, w_int, h_int);
    let pixel_count = (w_int as usize) * (h_int as usize);
    let hw_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let num_stripes = if pixel_count >= K_MIN_MT_PIXELS
        && ctx.leaf_tiles.len() >= K_MIN_MT_TILES
        && hw_threads > 1
        && h_int >= 2
    {
        hw_threads.clamp(2, K_MAX_STRIPES).min(h_int as usize)
    } else {
        1
    };

    if num_stripes <= 1 {
        return render_stripe_tiles(&ctx, pixels, 0, h_int, None, cancel);
    }

    // Bucket tile indices into disjoint horizontal stripes in a single pass so each
    // worker touches only its own ~1/num_stripes subset of leaf_tiles.
    let est_per_stripe = (ctx.leaf_tiles.len() / num_stripes) + 256;
    let mut stripe_buckets: Vec<Vec<u32>> = (0..num_stripes)
        .map(|_| Vec::with_capacity(est_per_stripe))
        .collect();

    let h_usize = h_int as usize;
    let stripe_for_row = |y: i32| -> usize {
        ((((y as usize) + 1) * num_stripes - 1) / h_usize).min(num_stripes - 1)
    };
    for (ti, tile) in ctx.leaf_tiles.iter().enumerate() {
        if (ti & 1023) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return false;
        }
        let y0 = (tile.rect.top.floor() as i32).clamp(0, h_int);
        let y1 = (tile.rect.bottom.ceil() as i32).clamp(0, h_int);
        if y1 <= y0 {
            continue;
        }
        let s0 = stripe_for_row(y0);
        let s1 = stripe_for_row(y1 - 1).max(s0);
        for bucket in &mut stripe_buckets[s0..=s1] {
            bucket.push(ti as u32);
        }
    }

    let stride = ctx.stride;
    let mut stripe_slices: Vec<(&mut [P], i32, i32)> = Vec::with_capacity(num_stripes);
    let mut rest = pixels;
    for s in 0..num_stripes {
        let y0 = ((s as i32) * h_int) / (num_stripes as i32);
        let y1 = (((s + 1) as i32) * h_int) / (num_stripes as i32);
        let count = ((y1 - y0) as usize) * stride;
        let (head, tail) = rest.split_at_mut(count);
        stripe_slices.push((head, y0, y1));
        rest = tail;
    }

    let ctx_ref = &ctx;
    std::thread::scope(|scope| {
        let mut iter = stripe_slices.into_iter().zip(stripe_buckets.iter());
        let first = iter.next();
        for ((slice, y0, y1), bucket) in iter {
            scope.spawn(move || {
                let _ =
                    render_stripe_tiles(ctx_ref, slice, y0, y1, Some(bucket.as_slice()), cancel);
            });
        }
        if let Some(((slice, y0, y1), bucket)) = first {
            let _ = render_stripe_tiles(ctx_ref, slice, y0, y1, Some(bucket.as_slice()), cancel);
        }
    });
    !cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Rasterizes `treemap` directly into a reusable premultiplied BGRA8 byte buffer
/// using 4-wide SSE2 intrinsics and horizontal-stripe multi-threading, respecting
/// the combined `K_TREEMAP_MAX_PIXELS` area budget and `cancel` flag.
pub fn render_treemap_into_bgra_bytes_cancellable(
    treemap: &CushionTreemap,
    tree: &StorageTree,
    options: &TreemapLayoutOptions,
    out: &mut Vec<u8>,
    cancel: &AtomicBool,
) -> Option<(u32, u32)> {
    let w_int = treemap.width().round() as i32;
    let h_int = treemap.height().round() as i32;
    if w_int <= 0
        || h_int <= 0
        || w_int > K_MAX_DIMENSION
        || h_int > K_MAX_DIMENSION
        || (w_int as u64).saturating_mul(h_int as u64) > K_TREEMAP_MAX_PIXELS
    {
        out.clear();
        return None;
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let out_width = w_int as u32;
    let out_height = h_int as u32;
    let byte_len = (out_width as usize) * (out_height as usize) * 4;
    if out.capacity() < byte_len {
        out.clear();
        out.reserve_exact(byte_len);
    }
    if out.len() != byte_len {
        out.resize(byte_len, 0);
    }

    let (pixels, _) = out.as_chunks_mut::<4>();
    if render_into_pixels(treemap, tree, options, w_int, h_int, pixels, Some(cancel)) {
        Some((out_width, out_height))
    } else {
        None
    }
}

/// Rasterizes `treemap` directly into a reusable premultiplied BGRA8 byte buffer
/// using 4-wide SSE2 intrinsics and horizontal-stripe multi-threading.
pub fn render_treemap_into_bgra_bytes(
    treemap: &CushionTreemap,
    tree: &StorageTree,
    options: &TreemapLayoutOptions,
    out: &mut Vec<u8>,
) -> (u32, u32) {
    let w_int = treemap.width().round() as i32;
    let h_int = treemap.height().round() as i32;
    if w_int <= 0
        || h_int <= 0
        || w_int > K_MAX_DIMENSION
        || h_int > K_MAX_DIMENSION
        || (w_int as u64).saturating_mul(h_int as u64) > K_TREEMAP_MAX_PIXELS
    {
        out.clear();
        return (0, 0);
    }

    let out_width = w_int as u32;
    let out_height = h_int as u32;
    let byte_len = (out_width as usize) * (out_height as usize) * 4;
    if out.capacity() < byte_len {
        out.clear();
        out.reserve_exact(byte_len);
    }
    if out.len() != byte_len {
        out.resize(byte_len, 0);
    }

    let (pixels, _) = out.as_chunks_mut::<4>();
    let _ = render_into_pixels(treemap, tree, options, w_int, h_int, pixels, None);
    (out_width, out_height)
}

/// Rasterizes `treemap` into a newly allocated premultiplied BGRA8 `Vec<u32>`
/// using 4-wide SSE2 intrinsics and horizontal-stripe multi-threading.
#[must_use]
pub fn render_treemap_to_bgra_u32(
    treemap: &CushionTreemap,
    tree: &StorageTree,
    options: &TreemapLayoutOptions,
) -> (Vec<u32>, u32, u32) {
    let w_int = treemap.width().round() as i32;
    let h_int = treemap.height().round() as i32;
    if w_int <= 0
        || h_int <= 0
        || w_int > K_MAX_DIMENSION
        || h_int > K_MAX_DIMENSION
        || (w_int as u64).saturating_mul(h_int as u64) > K_TREEMAP_MAX_PIXELS
    {
        return (Vec::new(), 0, 0);
    }

    let out_width = w_int as u32;
    let out_height = h_int as u32;
    let pixel_count = (out_width as usize) * (out_height as usize);
    let mut out_bgra = vec![0u32; pixel_count];
    let _ = render_into_pixels(treemap, tree, options, w_int, h_int, &mut out_bgra, None);
    (out_bgra, out_width, out_height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::storage::{K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode};

    #[test]
    fn u6_simd_render_honors_cancellation_and_pixel_budget() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\".to_owned();
        let (o0, l0) = tree.append_name("C:");
        let (o1, l1) = tree.append_name("file.bin");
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
            logical_bytes: 4096,
            allocated_bytes: 4096,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 1);

        let opts = TreemapLayoutOptions {
            width: 256.0,
            height: 256.0,
            ..Default::default()
        };
        let mut tm = CushionTreemap::new();
        tm.build_layout(&tree, &opts);

        let mut buf = Vec::new();
        let cancel_yes = AtomicBool::new(true);
        assert!(
            render_treemap_into_bgra_bytes_cancellable(&tm, &tree, &opts, &mut buf, &cancel_yes)
                .is_none()
        );
        let cancel_no = AtomicBool::new(false);
        assert_eq!(
            render_treemap_into_bgra_bytes_cancellable(&tm, &tree, &opts, &mut buf, &cancel_no),
            Some((256, 256))
        );
        assert_eq!(buf.len(), 256 * 256 * 4);
    }
}
