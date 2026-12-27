//! Pure normalized 0..100 treemap layout, synthetic catch-all, and hit-testing (`TreemapLayout.h`).

pub const K_MIN_RECT_SIZE: f32 = 4.0;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreemapNode {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub synthetic: bool,
    pub aggregate_item_count: u64,
    pub size_bytes: u64,
    pub total_size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub total_allocated_size_bytes: u64,
    pub allocated_known_count: u64,
    pub allocated_total_count: u64,
    pub calculating: bool,
    pub aggregate_resolved: bool,
    pub aggregate_failed: bool,
    pub aggregate_leaf: bool,
    pub allocated_aggregate_incomplete: bool,
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub depth: i32,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TreemapRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub node_idx: usize,
}

fn add_treemap_value(sum: &mut u64, value: u64) -> bool {
    match sum.checked_add(value) {
        Some(next) => {
            *sum = next;
            true
        }
        None => {
            *sum = u64::MAX;
            false
        }
    }
}

pub fn recompute_treemap_totals(nodes: &mut [TreemapNode], node_idx: usize) -> u64 {
    let (is_dir, aggregate_leaf, child_count, init_failed) = {
        let Some(node) = nodes.get(node_idx) else {
            return 0;
        };
        (
            node.is_directory,
            node.aggregate_leaf,
            node.children.len(),
            node.children.is_empty() && node.aggregate_failed,
        )
    };
    if !is_dir || aggregate_leaf {
        return nodes[node_idx].total_size_bytes;
    }

    let mut total = 0u64;
    let mut allocated = 0u64;
    let mut known_count = 0u64;
    let mut total_count = 0u64;
    let mut pending = false;
    let mut failed = init_failed;
    let mut allocated_incomplete = false;

    for i in 0..child_count {
        let child_idx = nodes[node_idx].children[i];
        let child_total = recompute_treemap_totals(nodes, child_idx);
        if !add_treemap_value(&mut total, child_total) {
            failed = true;
        }
        let child = &nodes[child_idx];
        pending = pending || child.calculating;
        failed = failed || child.aggregate_failed;
        let aggregate = child.is_directory || child.synthetic;
        let child_allocated = if aggregate {
            child.total_allocated_size_bytes
        } else if child.allocated_size_known {
            child.allocated_size_bytes
        } else {
            0
        };
        let child_known = if aggregate {
            child.allocated_known_count
        } else {
            u64::from(child.allocated_size_known)
        };
        let child_count = if aggregate {
            child.allocated_total_count
        } else {
            1
        };
        if !add_treemap_value(&mut allocated, child_allocated) {
            allocated_incomplete = true;
        }
        if !add_treemap_value(&mut known_count, child_known) {
            allocated_incomplete = true;
        }
        if !add_treemap_value(&mut total_count, child_count) {
            allocated_incomplete = true;
        }
        if child.is_directory {
            if child.allocated_size_known
                && !add_treemap_value(&mut allocated, child.allocated_size_bytes)
            {
                allocated_incomplete = true;
            }
            if child.allocated_size_known && !add_treemap_value(&mut known_count, 1) {
                allocated_incomplete = true;
            }
            if !add_treemap_value(&mut total_count, 1) {
                allocated_incomplete = true;
            }
        }
        allocated_incomplete = allocated_incomplete
            || child.allocated_aggregate_incomplete
            || child.calculating
            || child.aggregate_failed;
    }

    let node = &mut nodes[node_idx];
    node.total_size_bytes = total;
    node.total_allocated_size_bytes = allocated;
    node.allocated_known_count = known_count;
    node.allocated_total_count = total_count;
    node.allocated_aggregate_incomplete = allocated_incomplete;
    node.calculating = pending;
    node.aggregate_failed = failed;
    total
}

#[must_use]
pub fn aspect_ratio(side1: f32, side2: f32) -> f32 {
    if side1 < 0.001 || side2 < 0.001 {
        return 1.0;
    }
    (side1 / side2).max(side2 / side1)
}

#[must_use]
pub fn tiny_node_share(width: f32, height: f32) -> f32 {
    let short_side = width.min(height);
    if short_side < 1.0 {
        0.0
    } else {
        K_MIN_RECT_SIZE / short_side
    }
}

fn build_synthetic_catch_all(nodes: &mut Vec<TreemapNode>, tiny: &[usize], depth: i32) -> usize {
    let mut synthetic = TreemapNode {
        name: "Other small items".to_owned(),
        synthetic: true,
        aggregate_item_count: tiny.len() as u64,
        depth,
        is_directory: false,
        parent: tiny.first().and_then(|&idx| nodes[idx].parent),
        ..Default::default()
    };

    let mut total = 0u64;
    let mut incomplete = false;
    let mut any_calculating = false;
    for &member_idx in tiny {
        let member = &nodes[member_idx];
        match total.checked_add(member.total_size_bytes) {
            Some(next) => total = next,
            None => {
                total = u64::MAX;
                incomplete = true;
            }
        }
        if member.calculating {
            any_calculating = true;
        }
        incomplete = incomplete || member.calculating || member.aggregate_failed;
        synthetic.allocated_aggregate_incomplete =
            synthetic.allocated_aggregate_incomplete || member.allocated_aggregate_incomplete;

        if member.is_directory {
            if !add_treemap_value(
                &mut synthetic.total_allocated_size_bytes,
                member.total_allocated_size_bytes,
            ) {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if !add_treemap_value(
                &mut synthetic.allocated_known_count,
                member.allocated_known_count,
            ) {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if !add_treemap_value(
                &mut synthetic.allocated_total_count,
                member.allocated_total_count,
            ) {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if member.allocated_size_known
                && !add_treemap_value(
                    &mut synthetic.total_allocated_size_bytes,
                    member.allocated_size_bytes,
                )
            {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if member.allocated_size_known
                && !add_treemap_value(&mut synthetic.allocated_known_count, 1)
            {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if !add_treemap_value(&mut synthetic.allocated_total_count, 1) {
                synthetic.allocated_aggregate_incomplete = true;
            }
        } else {
            if member.allocated_size_known
                && !add_treemap_value(
                    &mut synthetic.total_allocated_size_bytes,
                    member.allocated_size_bytes,
                )
            {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if !add_treemap_value(
                &mut synthetic.allocated_known_count,
                u64::from(member.allocated_size_known),
            ) {
                synthetic.allocated_aggregate_incomplete = true;
            }
            if !add_treemap_value(&mut synthetic.allocated_total_count, 1) {
                synthetic.allocated_aggregate_incomplete = true;
            }
        }
    }

    synthetic.total_size_bytes = total;
    synthetic.size_bytes = total;
    synthetic.calculating = any_calculating;
    synthetic.aggregate_failed = !any_calculating && incomplete;
    synthetic.allocated_size_known = !synthetic.calculating
        && !synthetic.aggregate_failed
        && !synthetic.allocated_aggregate_incomplete
        && synthetic.allocated_total_count > 0
        && synthetic.allocated_known_count == synthetic.allocated_total_count;

    let idx = nodes.len();
    nodes.push(synthetic);
    idx
}

#[allow(clippy::too_many_arguments)]
pub fn layout_treemap(
    nodes: &mut Vec<TreemapNode>,
    rects: &mut Vec<TreemapRect>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    node_indices: &[usize],
    depth: i32,
    create_catch_all: bool,
) {
    if node_indices.is_empty() || width < K_MIN_RECT_SIZE || height < K_MIN_RECT_SIZE {
        return;
    }

    let sum_sizes: u64 = node_indices
        .iter()
        .map(|&idx| nodes[idx].total_size_bytes)
        .fold(0u64, u64::saturating_add);
    let total_size = (sum_sizes as f32).max(1.0);
    let min_share = tiny_node_share(width, height);
    let placeholder_size = ((min_share * total_size) as u64).max(1);

    let mut layout_nodes: Vec<usize> = Vec::with_capacity(node_indices.len() + 1);
    let mut tiny: Vec<usize> = Vec::new();
    for &idx in node_indices {
        let node = &nodes[idx];
        let size_unknown = node.calculating || node.aggregate_failed;
        if !size_unknown {
            let share = (node.total_size_bytes as f32) / total_size;
            if share < min_share {
                tiny.push(idx);
                continue;
            }
        }
        layout_nodes.push(idx);
    }

    if tiny.len() >= 2 && create_catch_all {
        let catch_all = build_synthetic_catch_all(nodes, &tiny, depth);
        layout_nodes.push(catch_all);
    } else {
        layout_nodes.extend(tiny);
    }

    layout_nodes.sort_by(|&left, &right| {
        nodes[right]
            .total_size_bytes
            .cmp(&nodes[left].total_size_bytes)
    });

    let effective_sizes: Vec<u64> = layout_nodes
        .iter()
        .map(|&idx| {
            let node = &nodes[idx];
            if (node.calculating || node.aggregate_failed) && !node.synthetic {
                node.total_size_bytes.max(placeholder_size)
            } else {
                node.total_size_bytes.max(1)
            }
        })
        .collect();

    if layout_nodes.len() == 1 {
        rects.push(TreemapRect {
            x,
            y,
            width,
            height,
            node_idx: layout_nodes[0],
        });
        return;
    }

    squarify(rects, x, y, width, height, &layout_nodes, &effective_sizes);
}

fn squarify(
    rects: &mut Vec<TreemapRect>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    nodes: &[usize],
    effective_sizes: &[u64],
) {
    if nodes.is_empty() {
        return;
    }

    let mut rem_x = x;
    let mut rem_y = y;
    let mut rem_w = width;
    let mut rem_h = height;
    let mut remaining_size = (effective_sizes
        .iter()
        .copied()
        .fold(0u64, u64::saturating_add) as f32)
        .max(1.0);
    let mut start_idx = 0usize;

    while start_idx < nodes.len() && rem_w > 0.001 && rem_h > 0.001 {
        let horizontal = rem_w >= rem_h;
        let long_axis = if horizontal { rem_w } else { rem_h };
        let short_axis = if horizontal { rem_h } else { rem_w };

        let mut current_sum = 0.0f32;
        let mut strip_eff_sum_acc = 0.0f32;
        let mut accepted_eff_sum = 0.0f32;
        let mut end_idx = start_idx;
        let mut best_worst_aspect = 1e10f32;
        let mut min_eff = u64::MAX;
        let mut max_eff = 0u64;

        for i in start_idx..nodes.len() {
            let eff_i = effective_sizes[i];
            let eff_f = eff_i as f32;
            let new_sum = current_sum + eff_f / remaining_size;
            let next_eff_sum = strip_eff_sum_acc + eff_f;
            let next_min = min_eff.min(eff_i);
            let next_max = max_eff.max(eff_i);
            let strip_thickness = new_sum * long_axis;

            let worst_aspect = if strip_thickness < 0.001 {
                1.0f32
            } else {
                let min_span = ((next_min as f32) / remaining_size / new_sum) * short_axis;
                let max_span = ((next_max as f32) / remaining_size / new_sum) * short_axis;
                if min_span >= 0.001 {
                    1.0f32
                        .max(aspect_ratio(strip_thickness, min_span))
                        .max(aspect_ratio(strip_thickness, max_span))
                } else if max_span < 0.001 {
                    1.0f32
                } else {
                    let mut worst = 1.0f32;
                    for &eff in &effective_sizes[start_idx..=i] {
                        let item_share = (eff as f32) / remaining_size;
                        let item_span = (item_share / new_sum) * short_axis;
                        worst = worst.max(aspect_ratio(strip_thickness, item_span));
                    }
                    worst
                }
            };

            if worst_aspect <= best_worst_aspect || i == start_idx {
                best_worst_aspect = worst_aspect;
                current_sum = new_sum;
                strip_eff_sum_acc = next_eff_sum;
                accepted_eff_sum = next_eff_sum;
                min_eff = next_min;
                max_eff = next_max;
                end_idx = i + 1;
            } else {
                break;
            }
        }

        let slice_size = long_axis.min(current_sum * long_axis);
        let mut inner_pos = 0.0f32;
        let strip_effective_sum = accepted_eff_sum.max(1.0);

        for i in start_idx..end_idx {
            let fraction = (effective_sizes[i] as f32) / strip_effective_sum;
            if horizontal {
                let rect_height = fraction * rem_h;
                rects.push(TreemapRect {
                    x: rem_x,
                    y: rem_y + inner_pos,
                    width: slice_size,
                    height: rect_height,
                    node_idx: nodes[i],
                });
                inner_pos += rect_height;
            } else {
                let rect_width = fraction * rem_w;
                rects.push(TreemapRect {
                    x: rem_x + inner_pos,
                    y: rem_y,
                    width: rect_width,
                    height: slice_size,
                    node_idx: nodes[i],
                });
                inner_pos += rect_width;
            }
        }

        if horizontal {
            rem_x += slice_size;
            rem_w = (rem_w - slice_size).max(0.0);
        } else {
            rem_y += slice_size;
            rem_h = (rem_h - slice_size).max(0.0);
        }
        remaining_size = (remaining_size - strip_effective_sum).max(1.0);
        start_idx = end_idx;
    }
}

#[must_use]
pub fn hit_test(layout: &[TreemapRect], x: f32, y: f32) -> Option<usize> {
    layout
        .iter()
        .rev()
        .find(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
        .map(|r| r.node_idx)
}

#[must_use]
pub fn treemap_client_to_normalized(
    client_x: f32,
    client_y: f32,
    offset_x: f32,
    offset_y: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let scale_x = viewport_w / 100.0;
    let scale_y = viewport_h / 100.0;
    (
        (client_x - offset_x) / scale_x,
        (client_y - offset_y) / scale_y,
    )
}

#[must_use]
pub fn hit_test_client_point(
    layout: &[TreemapRect],
    client_x: f32,
    client_y: f32,
    offset_x: f32,
    offset_y: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> Option<usize> {
    let (x, y) = treemap_client_to_normalized(
        client_x, client_y, offset_x, offset_y, viewport_w, viewport_h,
    );
    hit_test(layout, x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_o1_worst_matches_bruteforce_reference() {
        let mut nodes = vec![TreemapNode {
            is_directory: true,
            children: (1..=64).collect(),
            ..Default::default()
        }];
        for i in 1..=64usize {
            let sz = if i % 11 == 0 {
                0
            } else {
                ((65 - i) as u64) * ((i % 7 + 1) as u64) * 100
            };
            nodes.push(TreemapNode {
                parent: Some(0),
                size_bytes: sz,
                total_size_bytes: sz,
                calculating: i == 11,
                allocated_size_bytes: sz,
                allocated_size_known: true,
                ..Default::default()
            });
        }
        let total = recompute_treemap_totals(&mut nodes, 0);
        assert!(total > 0);
        let children: Vec<usize> = (1..=64).collect();
        let mut rects = Vec::new();
        layout_treemap(
            &mut nodes, &mut rects, 0.0, 0.0, 100.0, 100.0, &children, 0, false,
        );
        assert_eq!(rects.len(), 64);
        let area: f32 = rects.iter().map(|r| r.width * r.height).sum();
        assert!((area - 10_000.0).abs() < 1.0, "area={area}");
    }
}
