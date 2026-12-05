//! Five CDspObjEffector modes. Native 4201B0 consumes the already-drawn
//! destination, using a private scratch/feedback bitmap at +0x168.
use super::*;
use ethornell_vm::GraphApi;
#[derive(Debug, Clone)]
pub(crate) struct EffectorRaster {
    pub(super) bindings: Vec<(i32, u64)>,
    pub(super) transform: [i32; 5],
    pub(super) waves: Vec<i16>,
    feedback: DecodedImage,
}
impl RuntimeTraceApi {
    pub(super) fn configure_native_effector(
        &mut self,
        id: u16,
        a: &[i32],
    ) -> ethornell_vm::VmResult<()> {
        // sub_4830B0..sub_483790: priority and transparency checks first,
        // then the configure helper's codes (255 unknown effector, 1/2 map
        // missing, 3/4 not a vector map, 5 gradation type, 6 distance,
        // 7 ripple slot, 9 scale).
        let err = |message: String| ethornell_vm::VmError::Runtime(message);
        let object = a[0];
        let (w, h) = snapshot::runtime_frame_size(self);
        let priority = *a.last().unwrap();
        let alpha = a[a.len() - 2];
        target_checks::priority(priority)?;
        target_checks::effect_level(alpha)?;
        if !self.graph91_effectors.contains_key(&object) {
            return Err(err("無効なエフェクターハンドルが指定されました".into()));
        }
        let mode = i32::from(id - 0x65);
        let maps = match id {
            0x65 => [a[1], a[2]],
            0x67 => [a[1], -1],
            _ => [-1, -1],
        };
        // FD sub_426220 accepts six modes; older 420xxx code accepts two.
        let gradient_max = if self.modern_gradient_blur { 5 } else { 1 };
        if id == 0x66 && a[1] as u32 > gradient_max {
            return Err(err(format!("指定されたグラデーションタイプ [ {} ] は無効です", a[1])));
        }
        if id == 0x68 && (a[4] == 0 || a[5] == 0) {
            return Err(err(format!("無効な伸縮倍率 [ {} , {} ] が指定されました", a[4], a[5])));
        }
        let mut bindings = Vec::new();
        for (index, bitmap) in maps.into_iter().enumerate() {
            if bitmap == -1 && index == 1 {
                continue;
            }
            if bitmap == -1 && !matches!(id, 0x65 | 0x67) {
                continue;
            }
            let missing = || {
                err(match (id, index) {
                    (0x67, _) => format!(
                        "ベクトル＆ディスタンスマップとして指定されたビットマップ [ {bitmap} ] は無効です"
                    ),
                    (_, 0) => format!("第一ベクトルマップとして指定されたビットマップ [ {bitmap} ] は無効です"),
                    _ => format!("第二ベクトルマップとして指定されたビットマップ [ {bitmap} ] は無効です"),
                })
            };
            let info = self.query_bitmap_info(bitmap).ok_or_else(missing)?;
            let format = if id == 0x67 { 6 } else { 4 };
            if info.format != format
                || info.width < w
                || info.height < h
                || (id == 0x67 && (info.width != w || info.height != h))
            {
                return Err(err(match (id, index) {
                    (0x67, _) => format!(
                        "指定されたビットマップ [ {bitmap} ] はベクトル＆ディスタンスマップではない、\n\n或いはスクリーンサイズと一致していません"
                    ),
                    (_, 0) => format!(
                        "第一ベクトルマップとして指定されたビットマップ [ {bitmap} ] はベクトルマップではない、\n\n若しくはスクリーンサイズとピクセル数が一致していません"
                    ),
                    _ => format!(
                        "第二ベクトルマップとして指定されたビットマップ [ {bitmap} ] はベクトルマップではない、\n\n若しくはスクリーンサイズとピクセル数が一致していません"
                    ),
                }));
            }
            bindings.push((bitmap, self.graph_resources.get(&bitmap).ok_or_else(missing)?.generation));
        }
        let waves = if id == 0x67 {
            if a[2] == 0 {
                return Err(err(format!("無効なディスタンスの最大値 [ {} ] が指定されました", a[2])));
            }
            self.effects
                .vm_wave_samples(a[3], a[2], 0, alpha)
                .ok_or_else(|| err(format!("指定された波紋 [ {} ] は登録されていません", a[3])))?
        } else {
            Vec::new()
        };
        let parameters = match id {
            0x65 => [a[3], a[4], 0, 0, 0, 0, 0, 0, 0],
            0x66 => [a[1], a[2], 0, 0, 0, 0, 0, 0, 0],
            0x67 => [a[2], a[3], a[4], 0, 0, 0, 0, 0, 0],
            0x68 => [a[1], a[2], a[3], a[4], a[5], a[6], a[7], 0, 0],
            _ => [alpha, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        let state = self.graph91_effectors.get_mut(&object).unwrap();
        state.mode = mode;
        state.vector_maps = maps;
        state.parameters = parameters;
        state.priority = priority;
        self.native_effector_rasters.insert(
            object,
            EffectorRaster {
                bindings,
                transform: [0, 0, 0, 65536, 65536],
                waves,
                feedback: crate::native_map_filter::blank(w, h),
            },
        );
        let properties = self.graph_object_properties.entry(object).or_default();
        if id == 0x68 {
            for key in [0x80, 0x81, 0x82, 0x8f] {
                properties.properties.remove(&key);
            }
            properties.native.fixed_parameter_16_16 = 0;
        }
        self.graph90_set_common_state(object, None, None, Some(alpha), Some(priority));
        self.sync_native_effector_parameters(object);
        let key = format!("runtime:effector:{object}");
        self.store_graph_image(key.clone(), crate::native_map_filter::blank(w, h));
        self.install_native_map_filter_layer(object, key, w, h);
        // Configuring never touches vtable+4; keep a 91:64 hide in place.
        let shown = self.graph_object_draw_enabled.get(&object).copied().unwrap_or(true);
        self.set_graph_object_draw_enabled_raw(object, shown);
        self.refresh_native_filters();
        Ok(())
    }
    /// Native +72 alpha and +80 fixed-parameter virtuals rebuild derived
    /// state. Merely assigning a coefficient does not rebuild it (4208D0).
    pub(super) fn sync_native_effector_parameters(&mut self, object: i32) {
        let Some(state) = self.graph91_effectors.get(&object) else {
            return;
        };
        let Some(raster) = self.native_effector_rasters.get_mut(&object) else {
            return;
        };
        let Some(properties) = self.graph_object_properties.get(&object) else {
            return;
        };
        let p = state.parameters;
        if state.mode == 2 {
            let offset = properties.properties.get(&0x100).map_or(0, |v| v.1);
            if let Some(waves) =
                self.effects
                    .vm_wave_samples(p[1], p[0], offset, properties.alpha_parameter())
            {
                raster.waves = waves;
            }
        }
        if state.mode != 3 {
            return;
        }
        let progress = properties.native.fixed_parameter_16_16;
        let pair = |id| properties.properties.get(&id).copied().unwrap_or_default();
        let delta = |value: i32| ((i64::from(value) * i64::from(progress as u32)) >> 24) as i32;
        let curve = crate::animation::target_curve_fixed_16(pair(0x8f).0, progress);
        let alpha = properties.alpha_parameter() as u32;
        let scale = |base: i32, coefficient: i32| {
            let change = (i128::from(coefficient) * i128::from(progress as u32)) >> 24;
            ((((i128::from(base as u32) + change - 65536) * i128::from(alpha)) >> 8) as i32)
                .wrapping_add(65536)
        };
        let angle = ((i128::from(p[2]) + ((i128::from(pair(0x81).0) * i128::from(curve)) >> 16))
            * i128::from(alpha)
            >> 8) as i32;
        raster.transform = [
            p[0].wrapping_add(delta(pair(0x80).0)),
            p[1].wrapping_add(delta(pair(0x80).1)),
            angle,
            scale(p[3], pair(0x82).0),
            scale(p[4], pair(0x82).1),
        ];
    }
    pub(super) fn set_native_effector_property(
        &mut self,
        object: i32,
        property: u32,
        value: i32,
        extra: i32,
    ) -> Option<std::result::Result<(), i32>> {
        let state = self.graph91_effectors.get(&object)?;
        match property {
            0x80 | 0x81 | 0x82 if state.mode != 3 => Some(Ok(())),
            0x80 | 0x81 | 0x82 | 0x8f | 0xff => {
                self.graph_object_properties
                    .entry(object)
                    .or_default()
                    .properties
                    .insert(property, (value, extra));
                Some(Ok(()))
            }
            0x100 => {
                if state.mode != 2 {
                    return Some(Ok(()));
                }
                let alpha = if value as u32 > 256 {
                    self.graph_object_properties[&object].alpha_parameter()
                } else {
                    value
                };
                if self
                    .effects
                    .vm_wave_samples(state.parameters[1], state.parameters[0], extra, alpha)
                    .is_none()
                {
                    return Some(Err(254));
                }
                self.graph_object_properties
                    .entry(object)
                    .or_default()
                    .properties
                    .insert(property, (alpha, extra));
                self.set_graph_object_alpha_recursive_raw(object, alpha);
                self.sync_native_effector_parameters(object);
                Some(Ok(()))
            }
            _ => None,
        }
    }
    pub(super) fn render_native_effector(
        &mut self,
        object: i32,
        source: &DecodedImage,
    ) -> Option<DecodedImage> {
        let state = self.graph91_effectors.get(&object)?.clone();
        let raster = self.native_effector_rasters.get(&object)?;
        if raster.bindings.iter().any(|(bitmap, generation)| {
            self.graph_resources
                .get(bitmap)
                .is_none_or(|r| r.generation != *generation)
        }) {
            return Some(source.clone());
        }
        let properties = self.graph_object_properties.get(&object)?;
        let alpha = properties.transparency_parameter();
        let p = state.parameters;
        let filter = properties.properties.get(&255).map(|v| v.0);
        let mut result = match state.mode {
            0 => self.effects.warp_displacement_into(
                source,
                [source.width, source.height],
                state.vector_maps[0],
                (state.vector_maps[1] != -1).then_some(state.vector_maps[1]),
                alpha,
                filter.unwrap_or(p[1]) != 0,
            )?,
            1 if self.modern_gradient_blur => modern_gradient_blur(source, alpha, p[0]),
            1 => crate::native_background_effect::native_horizontal_blur(source, alpha, p[0] != 0),
            2 => self.effects.warp_vector_map(
                state.vector_maps[0],
                source,
                &raster.waves,
                [0, 0],
                [source.width, source.height],
                false,
                filter.unwrap_or(0) != 0,
            )?,
            3 => effector_affine(source, raster.transform, filter.unwrap_or(p[5]) != 0),
            4 => {
                let df = self
                    .bitmap_formats
                    .get(&NATIVE_SCREEN_BITMAP)
                    .copied()
                    .unwrap_or(1);
                let param = 256 - alpha;
                if df == 1 {
                    let fb = &mut self.native_effector_rasters.get_mut(&object)?.feedback;
                    if fb.width == source.width && fb.height == source.height {
                        if (1..=255).contains(&param) {
                            let weight = param >> 1;
                            for (fpx, spx) in fb
                                .rgba
                                .as_chunks_mut::<4>()
                                .0
                                .iter_mut()
                                .zip(source.rgba.as_chunks::<4>().0)
                            {
                                for lane in 0..3 {
                                    let delta = (i32::from(spx[lane]) - i32::from(fpx[lane])) * weight;
                                    let delta = i32::from(delta as i16) >> 7;
                                    fpx[lane] = (i32::from(fpx[lane]) + delta).clamp(0, 255) as u8;
                                }
                                fpx[3] = 255;
                            }
                        } else if param != 0 {
                            fb.rgba.copy_from_slice(&source.rgba);
                            for fpx in fb.rgba.as_chunks_mut::<4>().0 {
                                fpx[3] = 255;
                            }
                        } else {
                            for fpx in fb.rgba.as_chunks_mut::<4>().0 {
                                fpx[3] = 255;
                            }
                        }
                        return Some(fb.clone());
                    }
                }
                let mut image = source.clone();
                crate::bitmap_blend::blit_mode(
                    &mut image,
                    df,
                    &self.native_effector_rasters.get(&object)?.feedback,
                    df,
                    0,
                    0,
                    1,
                    param,
                );
                self.native_effector_rasters.get_mut(&object)?.feedback = image.clone();
                image
            }
            _ => source.clone(),
        };
        if self
            .bitmap_formats
            .get(&NATIVE_SCREEN_BITMAP)
            .copied()
            .unwrap_or(1)
            == 1
        {
            for pixel in result.rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        Some(result)
    }
}
/// FD 4149A0 selects horizontal (0/1), vertical (2/3), or horizontal then
/// vertical (4/5); odd modes clamp edges, even modes pad with zero. FD SSE2
/// kernels halve each byte before accumulating and use unsigned mulhi with
/// floor((131072 + 2*count)/count), rather than the legacy blur's rounding.
fn modern_gradient_blur(source: &DecodedImage, alpha: i32, mode: i32) -> DecodedImage {
    if alpha == 0 || source.width == 0 || source.height == 0 { return source.clone(); }
    let clamp = mode & 1 != 0;
    match mode / 2 {
        0 => modern_blur_pass(source, alpha, false, clamp),
        1 => modern_blur_pass(source, alpha, true, clamp),
        2 => modern_blur_pass(&modern_blur_pass(source, alpha, false, clamp), alpha, true, clamp),
        _ => unreachable!("gradient mode validated before configuring the effector"),
    }
}

fn modern_blur_pass(source: &DecodedImage, alpha: i32, vertical: bool, clamp: bool) -> DecodedImage {
    let radius = (alpha as u32).min(255) as i32;
    let count = 2 * radius + 1;
    let reciprocal = ((0x20000 + 2 * count) / count) as u32;
    let w = source.width as usize;
    let h = source.height as usize;
    let mut output = DecodedImage {
        width: source.width,
        height: source.height,
        rgba: vec![0; source.rgba.len()],
    };
    if w == 0 || h == 0 {
        return output;
    }
    if !vertical {
        let width_i = source.width as i32;
        let row_bytes = w * 4;
        let mid_start = radius.min(width_i);
        let mid_end = (width_i - radius - 1).max(mid_start);
        let r_u = radius as usize;
        for y in 0..h {
            let src_row = &source.rgba[y * row_bytes..(y + 1) * row_bytes];
            let dst_row = &mut output.rgba[y * row_bytes..(y + 1) * row_bytes];
            let sample_px = |x: i32| -> [u32; 4] {
                let x = if clamp {
                    x.clamp(0, width_i - 1)
                } else if x < 0 || x >= width_i {
                    return [0; 4];
                } else {
                    x
                };
                let b = x as usize * 4;
                [
                    u32::from(src_row[b] >> 1),
                    u32::from(src_row[b + 1] >> 1),
                    u32::from(src_row[b + 2] >> 1),
                    u32::from(src_row[b + 3] >> 1),
                ]
            };
            let mut sums = [0u32; 4];
            for dx in -radius..=radius {
                let p = sample_px(dx);
                sums[0] += p[0];
                sums[1] += p[1];
                sums[2] += p[2];
                sums[3] += p[3];
            }
            for x in 0..mid_start {
                let d = x as usize * 4;
                let rem = sample_px(x - radius);
                let add = sample_px(x + radius + 1);
                for c in 0..4 {
                    dst_row[d + c] = ((sums[c] * reciprocal) >> 16).min(255) as u8;
                    sums[c] = sums[c] - rem[c] + add[c];
                }
            }
            for x in mid_start as usize..mid_end as usize {
                let d = x * 4;
                let rem_b = (x - r_u) * 4;
                let add_b = (x + r_u + 1) * 4;
                for c in 0..4 {
                    dst_row[d + c] = ((sums[c] * reciprocal) >> 16).min(255) as u8;
                    sums[c] = sums[c] - u32::from(src_row[rem_b + c] >> 1)
                        + u32::from(src_row[add_b + c] >> 1);
                }
            }
            for x in mid_end..width_i {
                let d = x as usize * 4;
                let rem = sample_px(x - radius);
                let add = sample_px(x + radius + 1);
                for c in 0..4 {
                    dst_row[d + c] = ((sums[c] * reciprocal) >> 16).min(255) as u8;
                    sums[c] = sums[c] - rem[c] + add[c];
                }
            }
        }
        return output;
    }

    // Row-major vertical sliding window for sequential cache-friendly reads/writes.
    let height_i = source.height as i32;
    let row_bytes = w * 4;
    let mut sums = vec![0u32; row_bytes];
    let row_slice = |y: i32| -> Option<&[u8]> {
        let y = if clamp {
            y.clamp(0, height_i - 1)
        } else if y < 0 || y >= height_i {
            return None;
        } else {
            y
        };
        let off = y as usize * row_bytes;
        Some(&source.rgba[off..off + row_bytes])
    };
    for dy in -radius..=radius {
        if let Some(row) = row_slice(dy) {
            for (sum, &byte) in sums.iter_mut().zip(row.iter()) {
                *sum += u32::from(byte >> 1);
            }
        }
    }
    for y in 0..height_i {
        let dst_off = y as usize * row_bytes;
        let dst_row = &mut output.rgba[dst_off..dst_off + row_bytes];
        for (dst, &sum) in dst_row.iter_mut().zip(sums.iter()) {
            *dst = ((sum * reciprocal) >> 16).min(255) as u8;
        }
        if y + 1 < height_i {
            let rem = row_slice(y - radius);
            let add = row_slice(y + radius + 1);
            match (rem, add) {
                (Some(r), Some(a)) => {
                    for ((sum, &rb), &ab) in sums.iter_mut().zip(r.iter()).zip(a.iter()) {
                        *sum = *sum - u32::from(rb >> 1) + u32::from(ab >> 1);
                    }
                }
                (Some(r), None) => {
                    for (sum, &rb) in sums.iter_mut().zip(r.iter()) {
                        *sum -= u32::from(rb >> 1);
                    }
                }
                (None, Some(a)) => {
                    for (sum, &ab) in sums.iter_mut().zip(a.iter()) {
                        *sum += u32::from(ab >> 1);
                    }
                }
                (None, None) => {}
            }
        }
    }
    output
}

/// 4169D0 prepares start/dx/dy as independently truncated signed 16.16.
/// 418500 samples nearest; 417ED0 uses four fractional bits and black borders.
fn effector_affine(source: &DecodedImage, t: [i32; 5], bilinear: bool) -> DecodedImage {
    native_inverse_affine(
        source,
        [source.width, source.height],
        [
            ((source.width & !1) << 15) as i32,
            ((source.height & !1) << 15) as i32,
        ],
        t,
        bilinear,
    )
}
pub(super) fn native_inverse_affine(
    source: &DecodedImage,
    size: [u32; 2],
    destination: [i32; 2],
    t: [i32; 5],
    bilinear: bool,
) -> DecodedImage {
    let [anchor_x, anchor_y, angle, scale_x, scale_y] = t;
    let mut out = crate::native_map_filter::blank(size[0], size[1]);
    if scale_x == 0 || scale_y == 0 {
        return out;
    }
    let theta = -(angle as f64) * std::f64::consts::PI / 11796480.;
    let (sin, cos) = theta.sin_cos();
    let (sx, sy) = (
        65536. / (scale_x as u32 as f64),
        65536. / (scale_y as u32 as f64),
    );
    let cx = destination[0] as f64 / 65536.;
    let cy = destination[1] as f64 / 65536.;
    let start = [
        (((-cx * cos - cy * sin) * sx + anchor_x as f64 / 65536.) * 65536.) as i64 as i32,
        ((anchor_y as f64 / 65536. - (cy * cos - cx * sin) * sy) * 65536.) as i64 as i32,
    ];
    let dx = [
        (cos * sx * 65536.) as i64 as i32,
        (-sin * sy * 65536.) as i64 as i32,
    ];
    let reverse = std::f64::consts::FRAC_PI_2 - angle as f64 * std::f64::consts::PI / 11796480.;
    let dy = [
        (-reverse.cos() * sx * 65536.) as i64 as i32,
        (reverse.sin() * sy * 65536.) as i64 as i32,
    ];
    let sw = source.width as i32;
    let sh = source.height as i32;
    let ow = out.width as usize;
    let oh = out.height as usize;
    let sw_u = source.width as usize;

    // Fast path for pure 2D translation (pan/scroll without rotation or zoom).
    if dx == [65536, 0] && dy == [0, 65536] {
        let base_px = start[0] >> 16;
        let base_py = start[1] >> 16;
        let fx_frac = if bilinear { (start[0] as u32 >> 12 & 15) as i32 } else { 0 };
        let fy_frac = if bilinear { (start[1] as u32 >> 12 & 15) as i32 } else { 0 };
        let in_clamp_range = base_px >= -32768
            && i64::from(base_px) + ow as i64 <= 32767
            && base_py >= -32768
            && i64::from(base_py) + oh as i64 <= 32767;
        if in_clamp_range && fx_frac == 0 && fy_frac == 0 {
            let x_start = (-base_px).clamp(0, out.width as i32) as usize;
            let x_end = (sw - base_px).clamp(0, out.width as i32) as usize;
            let y_start = (-base_py).clamp(0, out.height as i32) as usize;
            let y_end = (sh - base_py).clamp(0, out.height as i32) as usize;
            if x_start < x_end && y_start < y_end {
                let copy_bytes = (x_end - x_start) * 4;
                let src_x0 = (base_px + x_start as i32) as usize;
                for y in y_start..y_end {
                    let sy_idx = (base_py + y as i32) as usize;
                    let src_off = (sy_idx * sw_u + src_x0) * 4;
                    let dst_off = (y * ow + x_start) * 4;
                    out.rgba[dst_off..dst_off + copy_bytes]
                        .copy_from_slice(&source.rgba[src_off..src_off + copy_bytes]);
                }
            }
            return out;
        }
        if in_clamp_range && bilinear {
            let wx = 16 - fx_frac;
            let wy = 16 - fy_frac;
            let interior_x0 = (-base_px).clamp(0, out.width as i32) as usize;
            let interior_x1 = (sw - 1 - base_px).clamp(0, out.width as i32) as usize;
            let active_x0 = (-1 - base_px).clamp(0, out.width as i32) as usize;
            let active_x1 = (sw - base_px).clamp(0, out.width as i32) as usize;
            for y in 0..oh {
                let py = base_py + y as i32;
                if py < -1 || py >= sh {
                    continue;
                }
                let dst_row = &mut out.rgba[y * ow * 4..(y + 1) * ow * 4];
                if fy_frac == 0 && py >= 0 && py < sh && interior_x0 < interior_x1 {
                    for x in active_x0..interior_x0 {
                        let c = crate::native_background_effect::sample_background_pixel(
                            source,
                            base_px + x as i32,
                            py,
                            fx_frac,
                            0,
                            16,
                        );
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&c);
                    }
                    let row0 = &source.rgba[py as usize * sw_u * 4..(py as usize + 1) * sw_u * 4];
                    let mut sx_idx = (base_px + interior_x0 as i32) as usize;
                    for x in interior_x0..interior_x1 {
                        let s0 = sx_idx * 4;
                        let s1 = s0 + 4;
                        let d = x * 4;
                        for c in 0..4 {
                            let a = i32::from(row0[s0 + c]);
                            let b = i32::from(row0[s1 + c]);
                            dst_row[d + c] = (b + (((a - b) * wx) >> 4)).clamp(0, 255) as u8;
                        }
                        sx_idx += 1;
                    }
                    for x in interior_x1..active_x1 {
                        let c = crate::native_background_effect::sample_background_pixel(
                            source,
                            base_px + x as i32,
                            py,
                            fx_frac,
                            0,
                            16,
                        );
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&c);
                    }
                } else if py >= 0 && py + 1 < sh && interior_x0 < interior_x1 {
                    for x in active_x0..interior_x0 {
                        let c = crate::native_background_effect::sample_background_pixel(
                            source,
                            base_px + x as i32,
                            py,
                            fx_frac,
                            fy_frac,
                            16,
                        );
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&c);
                    }
                    let row0 = &source.rgba[py as usize * sw_u * 4..(py as usize + 1) * sw_u * 4];
                    let row1 =
                        &source.rgba[(py as usize + 1) * sw_u * 4..(py as usize + 2) * sw_u * 4];
                    let mut sx_idx = (base_px + interior_x0 as i32) as usize;
                    for x in interior_x0..interior_x1 {
                        let s0 = sx_idx * 4;
                        let s1 = s0 + 4;
                        let d = x * 4;
                        for c in 0..4 {
                            let a = i32::from(row0[s0 + c]);
                            let b = i32::from(row0[s1 + c]);
                            let cc = i32::from(row1[s0 + c]);
                            let dd = i32::from(row1[s1 + c]);
                            let top = b + (((a - b) * wx) >> 4);
                            let bottom = dd + (((cc - dd) * wx) >> 4);
                            dst_row[d + c] =
                                (bottom + (((top - bottom) * wy) >> 4)).clamp(0, 255) as u8;
                        }
                        sx_idx += 1;
                    }
                    for x in interior_x1..active_x1 {
                        let c = crate::native_background_effect::sample_background_pixel(
                            source,
                            base_px + x as i32,
                            py,
                            fx_frac,
                            fy_frac,
                            16,
                        );
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&c);
                    }
                } else {
                    for x in active_x0..active_x1 {
                        let c = crate::native_background_effect::sample_background_pixel(
                            source,
                            base_px + x as i32,
                            py,
                            fx_frac,
                            fy_frac,
                            16,
                        );
                        dst_row[x * 4..x * 4 + 4].copy_from_slice(&c);
                    }
                }
            }
            return out;
        }
    }

    if !bilinear {
        for y in 0..oh {
            let mut fx = start[0].wrapping_add(dy[0].wrapping_mul(y as i32));
            let mut fy = start[1].wrapping_add(dy[1].wrapping_mul(y as i32));
            let dst_row = &mut out.rgba[y * ow * 4..(y + 1) * ow * 4];
            for x in 0..ow {
                let px = (fx >> 16).clamp(-32768, 32767);
                let py = (fy >> 16).clamp(-32768, 32767);
                if px >= 0 && py >= 0 && px < sw && py < sh {
                    let s = (py as usize * sw_u + px as usize) * 4;
                    let d = x * 4;
                    dst_row[d..d + 4].copy_from_slice(&source.rgba[s..s + 4]);
                }
                fx = fx.wrapping_add(dx[0]);
                fy = fy.wrapping_add(dx[1]);
            }
        }
        return out;
    }

    for y in 0..oh {
        let mut fx = start[0].wrapping_add(dy[0].wrapping_mul(y as i32));
        let mut fy = start[1].wrapping_add(dy[1].wrapping_mul(y as i32));
        let dst_row = &mut out.rgba[y * ow * 4..(y + 1) * ow * 4];
        for x in 0..ow {
            let px = (fx >> 16).clamp(-32768, 32767);
            let py = (fy >> 16).clamp(-32768, 32767);
            let fx_frac = (fx as u32 >> 12 & 15) as i32;
            let fy_frac = (fy as u32 >> 12 & 15) as i32;
            let d = x * 4;
            if px >= 0 && py >= 0 && px + 1 < sw && py + 1 < sh {
                let wx = 16 - fx_frac;
                let wy = 16 - fy_frac;
                let s00 = (py as usize * sw_u + px as usize) * 4;
                let s01 = s00 + 4;
                let s10 = s00 + sw_u * 4;
                let s11 = s10 + 4;
                for c in 0..4 {
                    let a = i32::from(source.rgba[s00 + c]);
                    let b = i32::from(source.rgba[s01 + c]);
                    let cc = i32::from(source.rgba[s10 + c]);
                    let dd = i32::from(source.rgba[s11 + c]);
                    let top = b + (((a - b) * wx) >> 4);
                    let bottom = dd + (((cc - dd) * wx) >> 4);
                    dst_row[d + c] =
                        (bottom + (((top - bottom) * wy) >> 4)).clamp(0, 255) as u8;
                }
            } else {
                let color = crate::native_background_effect::sample_background_pixel(
                    source, px, py, fx_frac, fy_frac, 16,
                );
                dst_row[d..d + 4].copy_from_slice(&color);
            }
            fx = fx.wrapping_add(dx[0]);
            fy = fy.wrapping_add(dx[1]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethornell_vm::{NativeCallFrame, NativeOpcode, Value};
    #[test]
    fn modern_gradient_modes_follow_axis_edge_and_sse_rounding() {
        let mut source = DecodedImage { width: 3, height: 3, rgba: vec![0; 36] };
        source.rgba[..4].fill(255);
        let channel = |image: &DecodedImage| image.rgba.chunks_exact(4).map(|p| p[0]).collect::<Vec<_>>();
        for (mode, expected) in [
            (0, vec![84,84,0,0,0,0,0,0,0]),
            (1, vec![169,84,0,0,0,0,0,0,0]),
            (2, vec![84,0,0,84,0,0,0,0,0]),
            (3, vec![169,0,0,84,0,0,0,0,0]),
            (4, vec![28,28,0,28,28,0,0,0,0]),
            (5, vec![112,56,0,56,28,0,0,0,0]),
        ] { assert_eq!(channel(&modern_gradient_blur(&source, 1, mode)), expected, "mode {mode}"); }
        assert_eq!(modern_gradient_blur(&source, 0, 5), source);
        assert_eq!(modern_gradient_blur(&source, 256, 5), modern_gradient_blur(&source, 255, 5));
    }

    #[test]
    fn all_effector_modes_draw_and_transform_coefficients_wait_for_setter() {
        let manager = ResourceManager::open_game(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut api = RuntimeTraceApi::new(manager);
        api.screen_width = 4;
        api.screen_height = 2;
        let call = |api: &mut RuntimeTraceApi, group, id, args: &[i32]| {
            GraphApi::call_graph(
                api,
                &mut NativeCallFrame::new(
                    NativeOpcode { group, id },
                    args.iter().copied().map(Value::Int).collect(),
                ),
            )
            .unwrap()
        };
        api.store_runtime_bitmap(
            10,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: [0, 0, 0, 0].repeat(8),
            },
            4,
        );
        api.effects.create_displacement_map(10, 4, 2);
        api.store_runtime_bitmap(
            11,
            DecodedImage {
                width: 4,
                height: 2,
                rgba: [0, 0, 0, 0].repeat(8),
            },
            6,
        );
        api.effects.create_vector_map(11, 4, 2);
        api.effects
            .configure_compact_wave_table(&[2, 1, 0, 1, 0].map(Value::Int));
        let effector = call(&mut api, 0x91, 0x60, &[]).as_i32();
        let source = DecodedImage {
            width: 4,
            height: 2,
            rgba: [80, 40, 20, 255].repeat(8),
        };
        for (id, args) in [
            (0x65, vec![effector, 10, -1, 0, 0, 1]),
            (0x66, vec![effector, 1, 0, 1]),
            (0x67, vec![effector, 11, 1, 0, 0, 1]),
            (
                0x68,
                vec![effector, 2 << 16, 1 << 16, 0, 65536, 65536, 0, 256, 1],
            ),
        ] {
            call(&mut api, 0x91, id, &args);
            assert_eq!(
                api.render_native_effector(effector, &source).unwrap(),
                source,
                "mode {id:02X}"
            );
        }
        // 4208D0 stores coefficients; the native +80 setter rebuilds them.
        let before = api.native_effector_rasters[&effector].transform;
        call(&mut api, 0x90, 0x38, &[effector, 0x82, -32768, 0]);
        assert_eq!(api.native_effector_rasters[&effector].transform, before);
        call(&mut api, 0x90, 0x35, &[effector, 256]);
        assert_eq!(api.native_effector_rasters[&effector].transform[3], 32768);
        call(&mut api, 0x91, 0x69, &[effector, 128, 1]);
        let first = api.render_native_effector(effector, &source).unwrap();
        let second = api.render_native_effector(effector, &source).unwrap();
        assert_eq!(&first.rgba[..3], &[40, 20, 10]);
        assert_eq!(&second.rgba[..3], &[60, 30, 15]);
    }
}
