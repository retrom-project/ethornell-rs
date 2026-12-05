//! Sprite property11 ->428940/42AF80, sixteen ordered419CF0 color filters.
use super::*;
#[derive(Debug, Clone)]
pub(crate) struct FilteredSpriteDraw {
    key: String,
    x: f32,
    y: f32,
    width: u32,
    height: u32,
    input: RuntimeGraphDrawItem,
    revision: u64,
    filters: Vec<(i32, i32)>,
}
/// Mode2 stores rotation separately; mode5 supplies its native local quad.
pub(super) fn item_quad(item: &RuntimeGraphDrawItem) -> Option<[[f32; 2]; 4]> {
    if let Some(quad) = item.destination_quad {
        return Some(quad);
    }
    if item.rotation_degrees == 0. {
        return None;
    }
    let (sin, cos) = item.rotation_degrees.to_radians().sin_cos();
    let cx = item.x + item.width * 0.5;
    let cy = item.y + item.height * 0.5;
    Some(
        [[-0.5, -0.5], [-0.5, 0.5], [0.5, 0.5], [0.5, -0.5]].map(|[x, y]| {
            [
                cx + x * item.width * cos - y * item.height * sin,
                cy + x * item.width * sin + y * item.height * cos,
            ]
        }),
    )
}
impl RuntimeTraceApi {
    pub(super) fn refresh_native_sprite_filters(&mut self) {
        let any_sprite_filter = self.graph_object_properties.iter().any(|(&object, properties)| {
            !properties.properties.is_empty()
                && self.display_tree.kind(object) == Some(NativeDisplayKind::Sprite)
                && properties
                    .properties
                    .range(0x1100..=0x110f)
                    .any(|(_, &(packed, _))| ((packed as u32 >> 8) & 255) != 0)
        });
        if !any_sprite_filter {
            self.native_sprite_filtered_draws.clear();
            return;
        }
        // Build raw draw items without applying last frame's filtered pixels.
        let mut previous = std::mem::take(&mut self.native_sprite_filtered_draws);
        let candidates = self
            .graph_draw_items()
            .into_iter()
            .filter_map(|item| {
                let object = item.owner_object?;
                if self.display_tree.kind(object) != Some(NativeDisplayKind::Sprite) {
                    return None;
                }
                let properties = self.graph_object_properties.get(&object)?;
                let filters = (0..16u32)
                    .filter_map(|i| properties.properties.get(&(0x1100 | i)).copied())
                    .filter(|(packed, _)| (*packed as u32 >> 8) & 255 != 0)
                    .collect::<Vec<_>>();
                (!filters.is_empty()).then_some((object, item, filters))
            })
            .collect::<Vec<_>>();
        for (object, item, filters) in candidates {
            let revision = self.graph_image_revision(&item.key);
            if let Some(old) = previous.remove(&object)
                && old.input == item && old.revision == revision && old.filters == filters
                && self.graph_images.contains_key(&old.key)
            {
                self.native_sprite_filtered_draws.insert(object, old);
                continue;
            }
            self.ensure_graph_image_materialized(&item.key);
            let Some(source) = self.graph_images.get(&item.key) else {
                continue;
            };
            let Some((mut image, x, y)) = rasterize_source(source, &item) else {
                continue;
            };
            for &(packed, color) in &filters {
                apply_color_filter(
                    &mut image,
                    ((packed as u32 >> 8) & 255) as u8,
                    color,
                    (packed as u32 >> 16) as u16,
                );
            }
            let width = image.width;
            let height = image.height;
            let key = format!("runtime:sprite-filter:{object}");
            self.store_graph_image(key.clone(), image);
            self.native_sprite_filtered_draws.insert(
                object,
                FilteredSpriteDraw {
                    key,
                    x,
                    y,
                    width,
                    height,
                    input: item,
                    revision,
                    filters,
                },
            );
        }
    }
    pub(super) fn apply_filtered_sprite_draw(&self, item: &mut RuntimeGraphDrawItem) {
        let Some(draw) = item
            .owner_object
            .and_then(|o| self.native_sprite_filtered_draws.get(&o))
        else {
            return;
        };
        item.key = draw.key.clone();
        item.x = draw.x;
        item.y = draw.y;
        item.width = draw.width as f32;
        item.height = draw.height as f32;
        item.src_x = 0.;
        item.src_y = 0.;
        item.src_width = item.width;
        item.src_height = item.height;
        item.ignore_source_alpha = false;
        item.rotation_degrees = 0.;
        item.destination_quad = None;
        item.linear_sampling = false;
    }
}
pub(super) fn rasterize_source(
    source: &DecodedImage,
    item: &RuntimeGraphDrawItem,
) -> Option<(DecodedImage, f32, f32)> {
    let quad = item_quad(item);
    let (left, top, right, bottom) = if let Some(q) = quad {
        (
            q.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min).floor(),
            q.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min).floor(),
            q.iter()
                .map(|p| p[0])
                .fold(f32::NEG_INFINITY, f32::max)
                .ceil(),
            q.iter()
                .map(|p| p[1])
                .fold(f32::NEG_INFINITY, f32::max)
                .ceil(),
        )
    } else {
        (
            item.x.floor(),
            item.y.floor(),
            (item.x + item.width).ceil(),
            (item.y + item.height).ceil(),
        )
    };
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16 * 1024 * 1024 {
        return None;
    }
    let mut out = crate::native_map_filter::blank(width, height);
    let sw = source.width as i32;
    let sh = source.height as i32;
    let sw_u = source.width as usize;
    let w_u = width as usize;
    if let Some([a, b, _, d]) = quad {
        let (ux, uy, vx, vy) = (d[0] - a[0], d[1] - a[1], b[0] - a[0], b[1] - a[1]);
        let determinant = ux * vy - uy * vx;
        if determinant.abs() <= f32::EPSILON {
            return Some((out, left, top));
        }
        let inv_det = 1.0 / determinant;
        let du_dx = vy * inv_det;
        let dv_dx = -uy * inv_det;
        let linear = item.linear_sampling;
        for y in 0..height {
            let dy = top + y as f32 + 0.5 - a[1];
            let dx0 = left + 0.5 - a[0];
            let mut u = (dx0 * vy - dy * vx) * inv_det;
            let mut v = (ux * dy - uy * dx0) * inv_det;
            let dst_row = &mut out.rgba[y as usize * w_u * 4..(y as usize + 1) * w_u * 4];
            for x in 0..w_u {
                if (0. ..1.).contains(&u) && (0. ..1.).contains(&v) {
                    let sx = item.src_x + u * item.src_width - 0.5;
                    let sy = item.src_y + v * item.src_height - 0.5;
                    let sx_floor = sx.floor();
                    let sy_floor = sy.floor();
                    let ix = sx_floor as i32;
                    let iy = sy_floor as i32;
                    let mut pixel = if linear {
                        crate::native_background_effect::sample_background_pixel(
                            source,
                            ix,
                            iy,
                            ((sx - sx_floor) * 16.).floor() as i32,
                            ((sy - sy_floor) * 16.).floor() as i32,
                            16,
                        )
                    } else if ix >= 0 && iy >= 0 && ix < sw && iy < sh {
                        let s = (iy as usize * sw_u + ix as usize) * 4;
                        [
                            source.rgba[s],
                            source.rgba[s + 1],
                            source.rgba[s + 2],
                            source.rgba[s + 3],
                        ]
                    } else {
                        [0; 4]
                    };
                    if item.ignore_source_alpha && ix >= 0 && iy >= 0 && ix < sw && iy < sh {
                        pixel[3] = 255;
                    }
                    let di = x * 4;
                    dst_row[di..di + 4].copy_from_slice(&pixel);
                }
                u += du_dx;
                v += dv_dx;
            }
        }
    } else if item.width > 0.0
        && item.height > 0.0
        && item.x == left
        && item.y == top
        && item.width == width as f32
        && item.height == height as f32
        && item.src_width == item.width
        && item.src_height == item.height
        && item.src_x.fract() == 0.0
        && item.src_y.fract() == 0.0
    {
        // Fast path: axis-aligned unscaled sprite (1:1 pixel copy).
        let src_x0 = item.src_x as i32;
        let src_y0 = item.src_y as i32;
        let x_start = (-src_x0).clamp(0, width as i32) as usize;
        let x_end = (sw - src_x0).clamp(0, width as i32) as usize;
        if x_start < x_end {
            let copy_px = x_end - x_start;
            let copy_bytes = copy_px * 4;
            for y in 0..height {
                let iy = src_y0 + y as i32;
                if iy < 0 || iy >= sh {
                    continue;
                }
                let sx = (src_x0 + x_start as i32) as usize;
                let src_off = (iy as usize * sw_u + sx) * 4;
                let dst_off = (y as usize * w_u + x_start) * 4;
                let dst_slice = &mut out.rgba[dst_off..dst_off + copy_bytes];
                dst_slice.copy_from_slice(&source.rgba[src_off..src_off + copy_bytes]);
                if item.ignore_source_alpha {
                    for px in dst_slice.as_chunks_mut::<4>().0 {
                        px[3] = 255;
                    }
                }
            }
        }
    } else if item.width != 0.0 && item.height != 0.0 {
        let inv_w = 1.0 / item.width;
        let inv_h = 1.0 / item.height;
        for y in 0..height {
            let v = (top + y as f32 + 0.5 - item.y) * inv_h;
            if !(0. ..1.).contains(&v) {
                continue;
            }
            let iy = (item.src_y + v * item.src_height).floor() as i32;
            if iy < 0 || iy >= sh {
                continue;
            }
            let src_row_off = iy as usize * sw_u * 4;
            let dst_row = &mut out.rgba[y as usize * w_u * 4..(y as usize + 1) * w_u * 4];
            for x in 0..w_u {
                let u = (left + x as f32 + 0.5 - item.x) * inv_w;
                if !(0. ..1.).contains(&u) {
                    continue;
                }
                let ix = (item.src_x + u * item.src_width).floor() as i32;
                if ix < 0 || ix >= sw {
                    continue;
                }
                let s = src_row_off + ix as usize * 4;
                let di = x * 4;
                dst_row[di] = source.rgba[s];
                dst_row[di + 1] = source.rgba[s + 1];
                dst_row[di + 2] = source.rgba[s + 2];
                dst_row[di + 3] = if item.ignore_source_alpha {
                    255
                } else {
                    source.rgba[s + 3]
                };
            }
        }
    }
    Some((out, left, top))
}
/// SSE2 integer channel equations from410D80/F80,4111E0/3B0,4116F0,
/// 4118E0 and411A00. Preserve signed16 multiplication and quantization.
fn apply_color_filter(image: &mut DecodedImage, kind: u8, color: i32, strength: u16) {
    let color = [
        (color as u32 >> 16) as u8,
        (color as u32 >> 8) as u8,
        color as u8,
    ];
    match kind {
        1 | 3 | 4 | 5 => {
            let luts: [[u8; 256]; 3] = std::array::from_fn(|lane| {
                let c = u16::from(color[lane]);
                std::array::from_fn(|v| {
                    let d = v as i16;
                    let value = match kind {
                        1 => {
                            let target = d ^ c as i16;
                            let weight = (strength as i16) >> 1;
                            d.wrapping_add(target.wrapping_sub(d).wrapping_mul(weight) >> 7) as i32
                        }
                        3 => {
                            let base = (d as u16).wrapping_mul(256u16.wrapping_sub(strength));
                            i32::from(base.saturating_add(c.wrapping_mul(strength)) >> 8)
                        }
                        4 => i32::from(d) + i32::from(c.wrapping_mul(strength) >> 8),
                        5 => i32::from(d) - i32::from(c.wrapping_mul(strength) >> 8),
                        _ => i32::from(d),
                    };
                    value.clamp(0, 255) as u8
                })
            });
            for pixel in image.rgba.as_chunks_mut::<4>().0 {
                pixel[0] = luts[0][usize::from(pixel[0])];
                pixel[1] = luts[1][usize::from(pixel[1])];
                pixel[2] = luts[2][usize::from(pixel[2])];
            }
        }
        2 => {
            let weight = (strength >> 1) as i16;
            let c0 = u32::from(color[0]);
            let c1 = u32::from(color[1]);
            let c2 = u32::from(color[2]);
            for pixel in image.rgba.as_chunks_mut::<4>().0 {
                let luma = 77 * u32::from(pixel[0])
                    + 150 * u32::from(pixel[1])
                    + 29 * u32::from(pixel[2]);
                let d0 = i16::from(pixel[0]);
                let t0 = ((luma * c0) >> 16) as i16;
                pixel[0] = (d0.wrapping_add(t0.wrapping_sub(d0).wrapping_mul(weight) >> 7) as i32)
                    .clamp(0, 255) as u8;
                let d1 = i16::from(pixel[1]);
                let t1 = ((luma * c1) >> 16) as i16;
                pixel[1] = (d1.wrapping_add(t1.wrapping_sub(d1).wrapping_mul(weight) >> 7) as i32)
                    .clamp(0, 255) as u8;
                let d2 = i16::from(pixel[2]);
                let t2 = ((luma * c2) >> 16) as i16;
                pixel[2] = (d2.wrapping_add(t2.wrapping_sub(d2).wrapping_mul(weight) >> 7) as i32)
                    .clamp(0, 255) as u8;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethornell_vm::{GraphApi, NativeCallFrame, NativeOpcode, Value};
    #[test]
    fn property11_decodes_three_fields_and_runs_ordered_post_raster_filters() {
        let manager = ResourceManager::open_game(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut api = RuntimeTraceApi::new(manager);
        api.screen_width = 2;
        api.screen_height = 1;
        api.store_runtime_bitmap(
            100,
            DecodedImage {
                width: 2,
                height: 1,
                rgba: vec![10, 20, 30, 255, 10, 20, 30, 255],
            },
            2,
        );
        let call = |api: &mut RuntimeTraceApi, id, args: &[i32]| {
            GraphApi::call_graph(
                api,
                &mut NativeCallFrame::new(
                    NativeOpcode { group: 0x90, id },
                    args.iter().copied().map(Value::Int).collect(),
                ),
            )
            .unwrap()
        };
        let object = call(&mut api, 0x50, &[]).as_i32();
        call(&mut api, 0x56, &[object, 0, 0, 100, 0, 0, 0]);
        call(&mut api,0x54,&[object,1]);
        call(
            &mut api,
            0x38,
            &[object, 0x11, (256 << 16) | (1 << 8), 0xff0000],
        );
        assert_eq!(
            &snapshot::compose_runtime_frame(&api, false).rgba[..4],
            &[245, 20, 30, 255]
        );
        call(
            &mut api,
            0x38,
            &[object, 0x11, (128 << 16) | (4 << 8) | 1, 100],
        );
        assert_eq!(
            &snapshot::compose_runtime_frame(&api, false).rgba[..4],
            &[245, 20, 80, 255]
        );
        call(
            &mut api,
            0x38,
            &[object, 0x11, (256 << 16) | (3 << 8) | 2, 0xff0000],
        );
        assert_eq!(
            &snapshot::compose_runtime_frame(&api, false).rgba[..4],
            &[255, 0, 0, 255]
        );
        let key = format!("runtime:sprite-filter:{object}");
        let revision = api.graph_image_revision(&key);
        api.refresh_native_sprite_filters();
        assert_eq!(api.graph_image_revision(&key), revision);
        // Changing the source while keeping its bitmap identity invalidates
        // the cached sprite pixels.
        let source_key = api.graph_resources[&100].key.clone();
        let original = api.graph_images[&source_key].clone();
        let mut changed = original.clone();
        changed.rgba[0] = 77;
        api.store_graph_image(source_key.clone(), changed);
        api.refresh_native_sprite_filters();
        assert_ne!(api.graph_image_revision(&key), revision);
        api.store_graph_image(source_key, original);
        api.refresh_native_sprite_filters();
        call(&mut api, 0x38, &[object, 0x11, 2, 0]);
        assert_eq!(
            &snapshot::compose_runtime_frame(&api, false).rgba[..4],
            &[245, 20, 80, 255]
        );
    }
}
