//! CDspObjBackML::Draw41E4B0, eight private layers composed as one Back.
use super::*;

#[derive(PartialEq)]
pub(crate) struct BackMlCacheSignature {
    object: i32,
    size: (u32, u32),
    df: i32,
    progress: i32,
    additive_coverage: bool,
    state: native_graph_sys91::Graph91MultiLayerBackgroundState,
    layers: [(u64, Option<RuntimeClipRect>, i32); 8],
}

fn backml_layer_transform(
    record: &native_graph_sys91::Graph91MultiLayerRecord,
    progress: i32,
) -> Option<(i32, i32, i32, i32, i32)> {
    // Houkago FD sub_423EB1: 0x8E selects a separate source-motion
    // curve. Older records multiply unsigned 8.24 progress directly.
    let advance = |delta: i32| match record.source_curve {
        Some(curve) => {
            // sub_420463's default is signed truncating division,
            // including curve zero and unknown curve selectors.
            let weight = if (1..=15).contains(&curve) {
                crate::animation::target_curve_fixed_16(curve, progress)
            } else {
                progress / 256
            };
            ((i64::from(delta) * i64::from(weight)) >> 16) as i32
        }
        None => ((i64::from(delta) * i64::from(progress as u32)) >> 24) as i32,
    };
    let source_x = record.source_x.wrapping_add(advance(record.source_delta_x));
    let source_y = record.source_y.wrapping_add(advance(record.source_delta_y));
    let angle_curve = crate::animation::target_curve_fixed_16(record.auxiliary_a, progress);
    let angle = record
        .rotation
        .wrapping_add(((i64::from(record.rotation_delta) * i64::from(angle_curve)) >> 16) as i32);
    let scale_curve =
        crate::animation::target_curve_fixed_16(record.auxiliary_b, progress) as f64 / 65536.;
    // Reciprocal interpolation, not linear interpolation of scale.
    let scale = |base: i32, delta: i32| {
        let start = 65536. / base as f64;
        let end = 65536. / base.wrapping_add(delta) as f64;
        (65536. / (start + (end - start) * scale_curve)) as i64 as i32
    };
    let sx = scale(record.scale_x, record.scale_delta_x);
    let sy = scale(record.scale_y, record.scale_delta_y);
    if sx == 0 || sy == 0 {
        return None;
    }
    Some((source_x, source_y, angle, sx, sy))
}

impl RuntimeTraceApi {
    fn backml_gpu_eligible(&self, w: u32, h: u32, df: i32, progress: i32) -> bool {
        if df != 1 {
            return false;
        }
        for (index, record) in self
            .graph91_multilayer_background
            .layers
            .iter()
            .enumerate()
        {
            if !record.configured || !record.enabled {
                continue;
            }
            let Some(resource) = self
                .graph_resources
                .get(&record.bitmap)
                .filter(|r| r.generation == record.bitmap_generation)
            else {
                continue;
            };
            let Some(img) = self.graph_images.get(&resource.key) else {
                continue;
            };
            let sf = self
                .bitmap_formats
                .get(&record.bitmap)
                .copied()
                .unwrap_or(2);
            if !matches!(sf, 1 | 2) {
                continue;
            }
            let Some((source_x, source_y, angle, sx, sy)) =
                backml_layer_transform(record, progress)
            else {
                continue;
            };
            let (src_w, src_h) = resource.source_rect.map_or((img.width, img.height), |r| {
                (
                    r.width.round().max(0.0) as u32,
                    r.height.round().max(0.0) as u32,
                )
            });
            if index == 0 {
                if sf == 1 {
                    continue;
                }
                let tx = i64::from(record.x_16_16) - i64::from(source_x);
                let ty = i64::from(record.y_16_16) - i64::from(source_y);
                let native_fast = src_w >= w
                    && src_h >= h
                    && tx & 65535 == 0
                    && ty & 65535 == 0
                    && tx <= 0
                    && ty <= 0
                    && tx / 65536 + i64::from(src_w) >= i64::from(w)
                    && ty / 65536 + i64::from(src_h) >= i64::from(h)
                    && angle == 0
                    && sx == 65536
                    && sy == 65536;
                if !native_fast {
                    return false;
                }
            } else if matches!(record.blend_mode, 0 | 1 | 32) {
                if sf == 1 && record.blend_parameter > 0 && record.blend_parameter < 256 {
                    let pure_int_translation = angle == 0
                        && sx == 65536
                        && sy == 65536
                        && (record.x_16_16 | record.y_16_16 | source_x | source_y) & 65535 == 0;
                    if !pure_int_translation {
                        return false;
                    }
                }
            } else if record.blend_mode == 2 {
                if sf == 2 && self.native_additive_coverage {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    pub(super) fn push_backml_gpu_draw_items(
        &self,
        object: i32,
        z: i32,
        order_serial: u64,
        hit_id: i32,
        items: &mut Vec<RuntimeGraphDrawItem>,
    ) {
        let (w, h) = snapshot::runtime_frame_size(self);
        let progress = self
            .graph_object_properties
            .get(&object)
            .map_or(0, |p| p.native.fixed_parameter_16_16);
        let screen_clip = Some(RuntimeClipRect {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
        });
        items.push(RuntimeGraphDrawItem {
            owner_object: Some(object),
            key: native_background::BACK_INACTIVE_FILL_KEY.to_string(),
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
            src_x: 0.0,
            src_y: 0.0,
            src_width: 1.0,
            src_height: 1.0,
            opacity: 1.0,
            ignore_source_alpha: true,
            rotation_degrees: 0.0,
            destination_quad: None,
            linear_sampling: false,
            clip: screen_clip,
            z,
            blend_mode: 0x80,
            order_serial,
            hit_id,
        });
        for (index, record) in self
            .graph91_multilayer_background
            .layers
            .iter()
            .enumerate()
        {
            if !record.configured || !record.enabled {
                continue;
            }
            let Some(resource) = self
                .graph_resources
                .get(&record.bitmap)
                .filter(|r| r.generation == record.bitmap_generation)
            else {
                continue;
            };
            let Some(img) = self.graph_images.get(&resource.key) else {
                continue;
            };
            let sf = self
                .bitmap_formats
                .get(&record.bitmap)
                .copied()
                .unwrap_or(2);
            if !matches!(sf, 1 | 2) {
                continue;
            }
            let Some((source_x, source_y, angle, sx, sy)) =
                backml_layer_transform(record, progress)
            else {
                continue;
            };
            let p = record.blend_parameter;
            if p as u32 >= 256 {
                continue;
            }
            let (blend_mode, opacity, ignore_source_alpha) = if index == 0 {
                (0x80, (256 - p) as f32 / 256.0, true)
            } else if matches!(record.blend_mode, 0 | 1 | 32) {
                if sf == 1 {
                    (0x80, (128 - (p >> 1)) as f32 / 128.0, true)
                } else {
                    (0x80, (256 - p) as f32 / 256.0, false)
                }
            } else {
                (2, (256 - p) as f32 / 256.0, sf == 1)
            };
            if opacity <= 0.001 {
                continue;
            }
            let (src_x, src_y, src_w, src_h) = match resource.source_rect {
                Some(r) => (
                    r.x.clamp(0.0, img.width.saturating_sub(1) as f32),
                    r.y.clamp(0.0, img.height.saturating_sub(1) as f32),
                    r.width.min(img.width as f32 - r.x.max(0.0)).max(0.0),
                    r.height.min(img.height as f32 - r.y.max(0.0)).max(0.0),
                ),
                None => (0.0, 0.0, img.width as f32, img.height as f32),
            };
            if src_w <= 0.0 || src_h <= 0.0 {
                continue;
            }
            let theta = -(angle as f64) * std::f64::consts::PI / 11796480.;
            let (sin, cos) = theta.sin_cos();
            let scale_x_f = (sx as u32) as f64 / 65536.0;
            let scale_y_f = (sy as u32) as f64 / 65536.0;
            let cx = record.x_16_16 as f64 / 65536.0;
            let cy = record.y_16_16 as f64 / 65536.0;
            let ax = source_x as f64 / 65536.0;
            let ay = source_y as f64 / 65536.0;
            let map_corner = |u: f64, v: f64| -> [f32; 2] {
                let du = (u - ax) * scale_x_f;
                let dv = (v - ay) * scale_y_f;
                [
                    (cx + du * cos - dv * sin + 0.5) as f32,
                    (cy + du * sin + dv * cos + 0.5) as f32,
                ]
            };
            let quad = [
                map_corner(-0.5, -0.5),
                map_corner(-0.5, src_h as f64 - 0.5),
                map_corner(src_w as f64 - 0.5, src_h as f64 - 0.5),
                map_corner(src_w as f64 - 0.5, -0.5),
            ];
            let min_x = quad.iter().map(|pt| pt[0]).fold(f32::INFINITY, f32::min);
            let min_y = quad.iter().map(|pt| pt[1]).fold(f32::INFINITY, f32::min);
            let max_x = quad.iter().map(|pt| pt[0]).fold(f32::NEG_INFINITY, f32::max);
            let max_y = quad.iter().map(|pt| pt[1]).fold(f32::NEG_INFINITY, f32::max);
            items.push(RuntimeGraphDrawItem {
                owner_object: Some(object),
                key: resource.key.clone(),
                x: min_x,
                y: min_y,
                width: (max_x - min_x).max(1.0),
                height: (max_y - min_y).max(1.0),
                src_x,
                src_y,
                src_width: src_w,
                src_height: src_h,
                opacity,
                ignore_source_alpha,
                rotation_degrees: 0.0,
                destination_quad: Some(quad),
                linear_sampling: record.transparency != 0,
                clip: screen_clip,
                z,
                blend_mode,
                order_serial,
                hit_id,
            });
        }
    }

    pub(super) fn validate_native_backml_call(
        &self,
        id: u16,
        a: &[i32],
    ) -> ethornell_vm::VmResult<()> {
        let fail = |why: &str| ethornell_vm::VmError::Runtime(format!("91:{id:02X}: {why}"));
        if id != 0x40
            && self.graph90_background_class(self.current_graph_object.unwrap_or(0))
                != Some(NativeBackgroundClass::BackMl)
        {
            return Err(fail("current background is not BackML"));
        }
        if id != 0x40 && a[0] as u32 >= 8 {
            return Err(fail("layer index exceeds seven"));
        }
        if (id == 0x40 && (a[6] == 0 || a[7] == 0)) || (id == 0x47 && (a[2] == 0 || a[3] == 0)) {
            return Err(fail("scale is zero"));
        }
        if id == 0x45 && a[1] as u32 > 256 {
            return Err(fail("blend parameter exceeds256"));
        }
        if id == 0x44 && !matches!(a[1],0..=9|0x20..=0x27|0x40|0x41|0x80|0xc0|0xc1|0xf0|0xff) {
            return Err(fail("invalid blend selector"));
        }
        if matches!(id, 0x40 | 0x46) {
            let bitmap = a[if id == 0x40 { 2 } else { 1 }];
            if bitmap as u32 >= 0x4000 || !self.graph_resources.contains_key(&bitmap) {
                return Err(fail("bitmap is missing or outside registry"));
            }
        }
        Ok(())
    }

    /// Mark the BackML composite stale. Native CDspObjBackML only stores its
    /// layer fields when a script or motion changes them and composites the
    /// layers when the frame (or a capture) draws it. Rebuilding the
    /// full-screen composite on every setter cost several full resamples per
    /// frame while a pan animated position, alpha and progress together.
    pub(super) fn refresh_native_backml(&mut self) {
        self.native_backml_dirty = true;
    }

    /// Composite BackML once if a setter changed it since the last draw.
    pub(super) fn flush_native_backml(&mut self) {
        if std::mem::take(&mut self.native_backml_dirty) {
            self.rebuild_native_backml();
        }
    }

    fn rebuild_native_backml(&mut self) {
        let object = self.current_graph_object.unwrap_or(0);
        if self.graph90_background_class(object) != Some(NativeBackgroundClass::BackMl)
            || !self.graph91_multilayer_background.active
        {
            return;
        }
        let (w, h) = snapshot::runtime_frame_size(self);
        let df = self
            .bitmap_formats
            .get(&NATIVE_SCREEN_BITMAP)
            .copied()
            .unwrap_or(1);
        let progress = self
            .graph_object_properties
            .get(&object)
            .map_or(0, |p| p.native.fixed_parameter_16_16);
        if self.backml_gpu_eligible(w, h, df, progress) {
            self.native_backml_gpu_active = Some(object);
            self.native_backml_cache = None;
            let key = native_background::BACK_INACTIVE_FILL_KEY.to_string();
            let needs_layer = self
                .graph_layers
                .get(&object)
                .is_none_or(|layer| layer.key != key || layer.width != w as f32 || layer.height != h as f32);
            if needs_layer {
                self.install_native_map_filter_layer(object, key, w, h);
                if let Some(layer) = self.graph_layers.get_mut(&object) {
                    layer.x = 0.;
                    layer.y = 0.;
                }
            }
            return;
        }
        self.native_backml_gpu_active = None;
        let key = format!("runtime:backml:{object}");
        let mut layer_sig = [(0u64, None, 0i32); 8];
        for (i, record) in self.graph91_multilayer_background.layers.iter().enumerate() {
            if record.configured && record.enabled {
                if let Some(res) = self
                    .graph_resources
                    .get(&record.bitmap)
                    .filter(|r| r.generation == record.bitmap_generation)
                {
                    let rev = self.graph_image_revision(&res.key);
                    let sf = self.bitmap_formats.get(&record.bitmap).copied().unwrap_or(2);
                    layer_sig[i] = (rev, res.source_rect, sf);
                }
            }
        }
        let signature = BackMlCacheSignature {
            object,
            size: (w, h),
            df,
            progress,
            additive_coverage: self.native_additive_coverage,
            state: self.graph91_multilayer_background.clone(),
            layers: layer_sig,
        };
        if self.native_backml_cache.as_ref() == Some(&signature)
            && self.graph_images.contains_key(&key)
            && self.graph_layers.contains_key(&object)
        {
            return;
        }
        let mut out: Option<DecodedImage> = None;
        let mut backml_pixel_work = 0u64;
        for (index, record) in self
            .graph91_multilayer_background
            .layers
            .into_iter()
            .enumerate()
        {
            if !record.configured || !record.enabled {
                continue;
            }
            let Some(_resource) = self
                .graph_resources
                .get(&record.bitmap)
                .filter(|r| r.generation == record.bitmap_generation)
            else {
                continue;
            };
            let Some(source) = self.graph_bitmap_image_cow(record.bitmap) else {
                continue;
            };
            let sf = self
                .bitmap_formats
                .get(&record.bitmap)
                .copied()
                .unwrap_or(2);
            if !matches!(sf, 1 | 2) {
                continue;
            }
            let Some((source_x, source_y, angle, sx, sy)) =
                backml_layer_transform(&record, progress)
            else {
                continue;
            };
            let pure_int_translation = angle == 0
                && sx == 65536
                && sy == 65536
                && (record.x_16_16 | record.y_16_16 | source_x | source_y) & 65535 == 0;
            if index > 0 && pure_int_translation && matches!(record.blend_mode, 0 | 1 | 32) {
                let dx_px = (i64::from(record.x_16_16) - i64::from(source_x)) >> 16;
                let dy_px = (i64::from(record.y_16_16) - i64::from(source_y)) >> 16;
                if dx_px >= -32768
                    && dx_px <= 32767
                    && dy_px >= -32768
                    && dy_px <= 32767
                {
                    if df != 1 {
                        continue;
                    }
                    let dst_x = dx_px as i32;
                    let dst_y = dy_px as i32;
                    let dst = out.get_or_insert_with(|| crate::native_map_filter::blank(w, h));
                    if sf == 1 {
                        let p = record.blend_parameter;
                        if p as u32 >= 256 {
                            continue;
                        }
                        let p_half = p >> 1;
                        let x0 = dst_x.max(0) as usize;
                        let y0 = dst_y.max(0) as usize;
                        let x1 = (dst_x as i64 + source.width as i64).min(w as i64).max(0) as usize;
                        let y1 =
                            (dst_y as i64 + source.height as i64).min(h as i64).max(0) as usize;
                        let sw_u = source.width as usize;
                        let ow = w as usize;
                        for y in y0..y1 {
                            let sy_idx = (y as i32 - dst_y) as usize;
                            for x in x0..x1 {
                                let sx_idx = (x as i32 - dst_x) as usize;
                                let so = (sy_idx * sw_u + sx_idx) * 4;
                                let doff = (y * ow + x) * 4;
                                for c in 0..4 {
                                    let sc = i32::from(source.rgba[so + c]);
                                    let dc = i32::from(dst.rgba[doff + c]);
                                    dst.rgba[doff + c] =
                                        (sc + (((dc - sc) * p_half) >> 7)).clamp(0, 255) as u8;
                                }
                            }
                        }
                    } else {
                        crate::bitmap_blend::blit_mode_with_options(
                            dst,
                            df,
                            &source,
                            sf,
                            dst_x,
                            dst_y,
                            1,
                            record.blend_parameter,
                            self.native_additive_coverage,
                        );
                    }
                    continue;
                }
            }
            let image = crate::native_effector::native_inverse_affine(
                &source,
                [w, h],
                [record.x_16_16, record.y_16_16],
                [source_x, source_y, angle, sx, sy],
                record.transparency != 0,
            );
            backml_pixel_work = backml_pixel_work.saturating_add(u64::from(w) * u64::from(h));
            if index == 0 {
                // 4179B0 is a replacing transform. RGB lanes fade toward
                // black; the fourth source lane remains native payload.
                let tx = i64::from(record.x_16_16) - i64::from(source_x);
                let ty = i64::from(record.y_16_16) - i64::from(source_y);
                let native_fast = source.width >= w
                    && source.height >= h
                    && tx & 65535 == 0
                    && ty & 65535 == 0
                    && tx <= 0
                    && ty <= 0
                    && tx / 65536 + i64::from(source.width) >= i64::from(w)
                    && ty / 65536 + i64::from(source.height) >= i64::from(h)
                    && angle == 0
                    && sx == 65536
                    && sy == 65536;
                if native_fast && sf == df && record.blend_parameter == 0 {
                    out = Some(image);
                } else if native_fast {
                    let dst = out.get_or_insert_with(|| crate::native_map_filter::blank(w, h));
                    crate::bitmap_blend::blit_mode_with_options(
                        dst,
                        df,
                        &image,
                        sf,
                        0,
                        0,
                        5,
                        record.blend_parameter,
                        self.native_additive_coverage,
                    );
                } else if sf == df {
                    if record.blend_parameter as u32 >= 256 {
                        out = Some(crate::native_map_filter::blank(w, h));
                    } else if record.blend_parameter == 0 {
                        out = Some(image);
                    } else {
                        let mut faded = image;
                        let factor = 256 - record.blend_parameter;
                        let lut: [u8; 256] =
                            std::array::from_fn(|v| ((v as i32 * factor) >> 8) as u8);
                        for pixel in faded.rgba.as_chunks_mut::<4>().0 {
                            pixel[0] = lut[usize::from(pixel[0])];
                            pixel[1] = lut[usize::from(pixel[1])];
                            pixel[2] = lut[usize::from(pixel[2])];
                        }
                        out = Some(faded);
                    }
                } else if sf == 1 && df == 2 {
                    let mut opaque = image;
                    for p in opaque.rgba.as_chunks_mut::<4>().0 {
                        p[3] = 255;
                    }
                    out = Some(opaque);
                }
            } else if matches!(record.blend_mode, 0 | 1 | 32) {
                if df != 1 {
                    continue;
                }
                let dst = out.get_or_insert_with(|| crate::native_map_filter::blank(w, h));
                if sf == 1 {
                    let p = record.blend_parameter;
                    if p as u32 >= 256 {
                        continue;
                    }
                    let fast = angle % 23592960 == 0
                        && sx == 65536
                        && sy == 65536
                        && (record.x_16_16 | record.y_16_16 | source_x | source_y) & 65535 == 0;
                    for y in 0..h {
                        for x in 0..w {
                            if fast {
                                let xx =
                                    x as i64 + (source_x as i64 - record.x_16_16 as i64) / 65536;
                                let yy =
                                    y as i64 + (source_y as i64 - record.y_16_16 as i64) / 65536;
                                if xx < 0
                                    || yy < 0
                                    || xx >= source.width as i64
                                    || yy >= source.height as i64
                                {
                                    continue;
                                }
                            }
                            let offset = ((y * w + x) * 4) as usize;
                            for c in 0..4 {
                                dst.rgba[offset + c] = (i32::from(image.rgba[offset + c])
                                    + ((i32::from(dst.rgba[offset + c])
                                        - i32::from(image.rgba[offset + c]))
                                        * (p >> 1)
                                        >> 7))
                                    .clamp(0, 255)
                                    as u8;
                            }
                        }
                    }
                } else {
                    crate::bitmap_blend::blit_mode_with_options(
                        dst,
                        df,
                        &image,
                        sf,
                        0,
                        0,
                        1,
                        record.blend_parameter,
                        self.native_additive_coverage,
                    );
                }
            } else {
                let dst = out.get_or_insert_with(|| crate::native_map_filter::blank(w, h));
                crate::bitmap_blend::blit_mode_with_options(
                    dst,
                    df,
                    &image,
                    sf,
                    0,
                    0,
                    record.blend_mode,
                    record.blend_parameter,
                    self.native_additive_coverage,
                );
            }
        }
        self.frame_pixel_work = self.frame_pixel_work.saturating_add(backml_pixel_work);
        let mut out = out.unwrap_or_else(|| crate::native_map_filter::blank(w, h));
        if df == 1 {
            for pixel in out.rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        self.store_graph_image(key.clone(), out);
        self.install_native_map_filter_layer(object, key, w, h);
        // Layer destinations are private transform anchors. The Back itself
        // stays at its full-screen manager location, not the selected anchor.
        if let Some(layer) = self.graph_layers.get_mut(&object) {
            layer.x = 0.;
            layer.y = 0.;
        }
        self.native_backml_cache = Some(signature);
    }
    pub(super) fn set_native_backml_property(
        &mut self,
        object: i32,
        property: u32,
        value: i32,
        extra: i32,
    ) -> Option<std::result::Result<(), i32>> {
        if self.graph90_background_class(object) != Some(NativeBackgroundClass::BackMl) {
            return None;
        }
        let index = self.graph91_multilayer_background.selected_layer;
        let record = &mut self.graph91_multilayer_background.layers[index];
        match property {
            0x41 => {
                if record.scale_x == 0 || record.scale_y == 0 {
                    return Some(Err(254));
                }
                record.rotation = value;
                record.rotation_delta = 0;
                record.scale_delta_x = 0;
                record.scale_delta_y = 0;
            }
            0x80 => {
                record.source_delta_x = value;
                record.source_delta_y = extra;
            }
            0x81 => record.rotation_delta = value,
            0x82 => {
                record.scale_delta_x = value;
                record.scale_delta_y = extra;
            }
            // sub_423C60 -> sub_423A80: one field of the selected layer;
            // the extra operand is ignored; other transform fields are kept.
            0x8e => record.source_curve = Some(value),
            0x8f => {
                record.auxiliary_a = value;
                record.auxiliary_b = extra;
            }
            _ => return None,
        }
        self.refresh_native_backml();
        Some(Ok(()))
    }
    pub(super) fn set_native_backml_alpha(&mut self, object: i32, value: i32) -> bool {
        if self.graph90_background_class(object) != Some(NativeBackgroundClass::BackMl) {
            return false;
        }
        let index = self.graph91_multilayer_background.selected_layer;
        self.graph91_multilayer_background.layers[index].blend_parameter = value;
        self.refresh_native_backml();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethornell_vm::{GraphApi, NativeCallFrame, NativeOpcode, Value};
    #[test]
    fn backml_control_captures_selected_anchor_instead_of_base_zero() {
        let manager = ResourceManager::open_game(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut api = RuntimeTraceApi::new(manager);
        api.screen_width = 4;
        api.screen_height = 2;
        api.store_runtime_bitmap(
            100,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: [100, 0, 0, 255].repeat(8),
            },
            1,
        );
        GraphApi::call_graph(
            &mut api,
            &mut NativeCallFrame::new(
                NativeOpcode {
                    group: 0x90,
                    id: 0x4c,
                },
                [1, 1].into_iter().map(Value::Int).collect(),
            ),
        )
        .unwrap();
        GraphApi::call_graph(
            &mut api,
            &mut NativeCallFrame::new(
                NativeOpcode {
                    group: 0x91,
                    id: 0x40,
                },
                [2 << 16, 1 << 16, 100, 2 << 16, 1 << 16, 0, 65536, 65536, 0]
                    .into_iter()
                    .map(Value::Int)
                    .collect(),
            ),
        )
        .unwrap();
        assert_eq!(api.graph_control_origin(0), ((2 << 16, 1 << 16), 0));
        api.schedule_native_cdspobj_control(
            0,
            Some((2 << 16, 1 << 16)),
            0,
            0,
            0,
            Some(256),
            1000,
            1000,
            0,
            false,
            0,
            "test",
        )
        .unwrap();
        let events = api.layer_animations.tick_native_object_controls(500);
        api.apply_native_control_events(events);
        let layer = api.graph91_multilayer_background.layers[0];
        assert_eq!((layer.x_16_16, layer.y_16_16), (2 << 16, 1 << 16));
        api.flush_native_backml();
        let frame = crate::snapshot::compose_runtime_frame_with_diagnostics(&api, true);
        assert_eq!(frame.framebuffer.rgba[0], 100);
    }

    #[test]
    fn backml_source_curve_changes_pixels_and_only_updates_the_selected_layer() {
        let manager = ResourceManager::open_game(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut api = RuntimeTraceApi::new(manager);
        api.screen_width = 2;
        api.screen_height = 2;
        let call = |api: &mut RuntimeTraceApi, g, id, args: &[i32]| {
            GraphApi::call_graph(
                api,
                &mut NativeCallFrame::new(
                    NativeOpcode { group: g, id },
                    args.iter().copied().map(Value::Int).collect(),
                ),
            )
            .unwrap()
        };
        api.store_runtime_bitmap(
            100,
            DecodedImage {
                width: 8,
                height: 8,
                rgba: (0..64).flat_map(|i| [i * 3, 0, 0, 0]).collect(),
            },
            1,
        );
        call(&mut api, 0x90, 0x4c, &[1, 1]);
        call(&mut api, 0x91, 0x40, &[0, 0, 100, 0, 0, 0, 65536, 65536, 0]);
        call(&mut api, 0x91, 0x49, &[0, 4 * 65536, 4 * 65536]);
        call(&mut api, 0x90, 0x35, &[0, 128]);
        let first_pixel = |api: &mut RuntimeTraceApi| {
            api.flush_native_backml();
            crate::snapshot::compose_runtime_frame_with_diagnostics(api, true).framebuffer.rgba[0]
        };
        assert_eq!(
            first_pixel(&mut api),
            54,
            "legacy half-progress samples source (2,2)"
        );
        call(&mut api, 0x90, 0x38, &[0, 0x8e, 4, 123]);
        assert_eq!(
            first_pixel(&mut api),
            27,
            "quadratic half-progress samples source (1,1)"
        );
        call(&mut api, 0x90, 0x38, &[0, 0x8e, 0, -1]);
        assert_eq!(
            first_pixel(&mut api),
            54,
            "curve zero is linear; extra is ignored"
        );
        call(&mut api, 0x90, 0x38, &[0, 0x8e, 999, 0]);
        assert_eq!(
            first_pixel(&mut api),
            54,
            "unknown selectors use the same linear fallback"
        );
        call(&mut api, 0x91, 0x46, &[1, 100, 0, 0]);
        call(&mut api, 0x91, 0x47, &[1, 90 * 65536, 65536, 65536, 0]);
        call(&mut api, 0x91, 0x41, &[1]);
        call(&mut api, 0x90, 0x38, &[0, 0x8f, 2, 3]);
        let mut expected = api.graph91_multilayer_background.layers[1];
        expected.source_curve = Some(5);
        call(&mut api, 0x90, 0x38, &[0, 0x8e, 5, 999]);
        assert_eq!(api.graph91_multilayer_background.layers[1], expected);
        assert_eq!(
            api.graph91_multilayer_background.layers[0].source_curve,
            Some(999)
        );
    }

    #[test]
    fn backml_fixed_source_motion_selected_alpha_and_private_blend_execute() {
        let manager = ResourceManager::open_game(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut api = RuntimeTraceApi::new(manager);
        api.screen_width = 4;
        api.screen_height = 2;
        let call = |api: &mut RuntimeTraceApi, g, id, args: &[i32]| {
            GraphApi::call_graph(
                api,
                &mut NativeCallFrame::new(
                    NativeOpcode { group: g, id },
                    args.iter().copied().map(Value::Int).collect(),
                ),
            )
            .unwrap()
        };
        api.store_runtime_bitmap(
            100,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: vec![10, 0, 0, 0, 20, 0, 0, 0, 30, 0, 0, 0, 40, 0, 0, 0].repeat(2),
            },
            1,
        );
        api.store_runtime_bitmap(
            101,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: [0, 0, 100, 0].repeat(8),
            },
            1,
        );
        call(&mut api, 0x90, 0x4c, &[1, 1]);
        call(&mut api, 0x91, 0x40, &[0, 0, 100, 0, 0, 0, 65536, 65536, 0]);
        let image = |api: &mut RuntimeTraceApi| {
            api.flush_native_backml();
            crate::snapshot::compose_runtime_frame_with_diagnostics(api, true).framebuffer
        };
        assert_eq!(image(&mut api).rgba[0], 10);
        call(&mut api, 0x91, 0x49, &[0, 65536, 0]);
        call(&mut api, 0x90, 0x35, &[0, 256]);
        assert_eq!(image(&mut api).rgba[0], 20);
        call(&mut api, 0x90, 0x32, &[0, 128]);
        assert_eq!(image(&mut api).rgba[0], 10);
        assert_eq!(api.graph91_object_get_property(0, 2, 0).unwrap(), vec![128]);
        call(&mut api, 0x91, 0x46, &[1, 101, 0, 0]);
        call(&mut api, 0x91, 0x47, &[1, 0, 65536, 65536, 0]);
        call(&mut api, 0x91, 0x44, &[1, 2]);
        call(&mut api, 0x91, 0x45, &[1, 128]);
        call(&mut api, 0x91, 0x42, &[1, 1]);
        assert_eq!(&image(&mut api).rgba[..4], &[10, 0, 50, 255]);
        // Source binding is a generation, not a reusable public slot.
        api.store_runtime_bitmap(
            101,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: [0, 255, 0, 0].repeat(8),
            },
            1,
        );
        api.refresh_native_backml();
        assert_eq!(&image(&mut api).rgba[..4], &[10, 0, 0, 255]);
        let backml_items = api
            .graph_output_draw_items()
            .into_iter()
            .filter(|i| i.owner_object == Some(api.current_graph_object.unwrap_or(0)))
            .collect::<Vec<_>>();
        assert!(!backml_items.is_empty());
        assert!(!api.graph_images.contains_key("runtime:backml:0"));
    }
}
